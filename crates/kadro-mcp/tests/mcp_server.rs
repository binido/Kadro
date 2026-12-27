//! Integration tests for `kadro-mcp` schemas, input validation, IPC cancellation/timeouts,
//! disconnection handling, and stdio JSON-RPC framing cleanliness.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use kadro_ipc::json::JsonValue;
use kadro_ipc::protocol::{PROTOCOL_VERSION, Request, Response, error_code};
use kadro_ipc::security;
use kadro_mcp::ipc_client::IpcClient;
use kadro_mcp::server::{KadroMcpServer, image_or_metadata_result};
use rmcp::model::ContentBlock;
use serde_json::{Value, json};
use tokio::net::UnixListener;
use tokio_util::sync::CancellationToken;

fn temp_socket(label: &str) -> (PathBuf, PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "kmcp-cli-{label}-{}-{}",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos() % 1_000_000_000
    ));
    let dir = root.join("m");
    security::ensure_private_dir(&dir).unwrap();
    (root, dir.join("k.sock"))
}

#[test]
fn all_seventeen_tools_have_valid_schemas_and_english_descriptions() {
    let server = KadroMcpServer::with_ipc(IpcClient::new(PathBuf::from("/nonexistent/kadro.sock"), false));
    let tools = server.list_registered_tools();
    let expected: HashSet<&str> = [
        "get_status",
        "capture_region",
        "capture_screen",
        "capture_window",
        "capture_scrolling",
        "capture_repeat",
        "recognize_text",
        "recognize_codes",
        "get_image_info",
        "search_library",
        "get_screenshot",
        "crop_image",
        "resize_image",
        "annotate_image",
        "redact_image",
        "save_image",
        "upload_image",
    ]
    .into_iter()
    .collect();

    let actual: HashSet<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
    assert_eq!(actual, expected);

    for tool in &tools {
        let desc = tool.description.as_deref().unwrap_or("");
        assert!(desc.len() >= 20, "tool {} description is too short", tool.name);
        let schema = Value::Object((*tool.input_schema).clone());
        assert_eq!(schema.get("type").and_then(Value::as_str), Some("object"), "tool {}", tool.name);
    }

    let crop = tools.iter().find(|t| t.name == "crop_image").unwrap();
    let required: HashSet<&str> =
        crop.input_schema.get("required").and_then(Value::as_array).unwrap().iter().filter_map(Value::as_str).collect();
    assert_eq!(required, HashSet::from(["image_id", "x", "y", "width", "height"]));
}

#[test]
fn image_result_builder_separates_mcp_image_content_from_metadata() {
    let payload = JsonValue::object(vec![
        ("image_id", JsonValue::from("img_abc123")),
        ("width", JsonValue::from(320u64)),
        ("height", JsonValue::from(200u64)),
        ("image_base64", JsonValue::from("Zm9v")),
        ("image_mime_type", JsonValue::from("image/png")),
    ]);
    let result = image_or_metadata_result(&payload);
    assert_eq!(result.is_error, Some(false));
    assert_eq!(result.content.len(), 2);
    match &result.content[0] {
        ContentBlock::Text(text) => {
            assert!(text.text.contains("img_abc123"));
            assert!(!text.text.contains("image_base64"));
        }
        other => panic!("expected text metadata first, got {other:?}"),
    }
    match &result.content[1] {
        ContentBlock::Image(image) => {
            assert_eq!(image.data, "Zm9v");
            assert_eq!(image.mime_type, "image/png");
        }
        other => panic!("expected MCP ImageContent second, got {other:?}"),
    }
}

#[tokio::test]
async fn ipc_client_handles_cancel_timeout_concurrency_and_server_disconnect() {
    let (root, sock) = temp_socket("async");
    let listener = UnixListener::bind(&sock).unwrap();
    security::harden_socket_permissions(&sock).unwrap();

    let saw_cancel = Arc::new(AtomicBool::new(false));
    let saw_cancel_srv = Arc::clone(&saw_cancel);
    let drop_on_call = Arc::new(AtomicBool::new(false));
    let drop_on_call_srv = Arc::clone(&drop_on_call);

    let server_task = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn read_one(r: &mut tokio::net::unix::OwnedReadHalf) -> Option<Request> {
            let mut hdr = [0u8; 4];
            r.read_exact(&mut hdr).await.ok()?;
            let len = u32::from_be_bytes(hdr) as usize;
            let mut buf = vec![0u8; len];
            r.read_exact(&mut buf).await.ok()?;
            let val = kadro_ipc::json::parse(&String::from_utf8(buf).ok()?).ok()?;
            Request::from_json(&val).ok()
        }

        async fn write_one(w: &Arc<tokio::sync::Mutex<tokio::net::unix::OwnedWriteHalf>>, resp: &Response) {
            let payload = resp.to_json().to_json_string();
            let hdr = (payload.len() as u32).to_be_bytes();
            let mut g = w.lock().await;
            let _ = g.write_all(&hdr).await;
            let _ = g.write_all(payload.as_bytes()).await;
            let _ = g.flush().await;
        }

        while let Ok((stream, _)) = listener.accept().await {
            let (mut r, w) = stream.into_split();
            let w = Arc::new(tokio::sync::Mutex::new(w));
            while let Some(req) = read_one(&mut r).await {
                match req.method.as_str() {
                    "hello" => {
                        assert_eq!(req.params.get_u64("protocol_version"), Some(PROTOCOL_VERSION));
                        assert_eq!(req.params.get_str("client_name"), Some("test-suite"));
                        write_one(
                            &w,
                            &Response::ok(req.id, JsonValue::object(vec![("authorized", JsonValue::Bool(true))])),
                        )
                        .await;
                    }
                    "echo" => {
                        let w2 = Arc::clone(&w);
                        tokio::spawn(async move {
                            let delay = req.params.get_u64("delay_ms").unwrap_or(0);
                            if delay > 0 {
                                tokio::time::sleep(Duration::from_millis(delay)).await;
                            }
                            write_one(&w2, &Response::ok(req.id, req.params)).await;
                        });
                    }
                    "hang" => {
                        if drop_on_call_srv.load(Ordering::SeqCst) {
                            break;
                        }
                    }
                    "cancel" => {
                        saw_cancel_srv.store(true, Ordering::SeqCst);
                        write_one(
                            &w,
                            &Response::ok(req.id, JsonValue::object(vec![("cancelled", JsonValue::Bool(true))])),
                        )
                        .await;
                    }
                    _ => {
                        write_one(&w, &Response::err(req.id, error_code::INVALID_PARAMS, "unknown")).await;
                    }
                }
            }
        }
    });

    let client = IpcClient::new(sock.clone(), true);
    client.set_client_identity("test-suite".into(), "0.1.0".into()).await;

    // 1. Concurrent out-of-order responses resolve to the right callers.
    let slow = client.call(
        "echo",
        JsonValue::object(vec![("tag", JsonValue::from("slow")), ("delay_ms", JsonValue::from(120u64))]),
        Duration::from_secs(5),
        CancellationToken::new(),
    );
    let fast = client.call(
        "echo",
        JsonValue::object(vec![("tag", JsonValue::from("fast")), ("delay_ms", JsonValue::from(10u64))]),
        Duration::from_secs(5),
        CancellationToken::new(),
    );
    let (slow_res, fast_res) = tokio::join!(slow, fast);
    assert_eq!(slow_res.unwrap().get_str("tag"), Some("slow"));
    assert_eq!(fast_res.unwrap().get_str("tag"), Some("fast"));

    // 2. CancellationToken aborts in-flight call and sends IPC cancel frame.
    let ct = CancellationToken::new();
    let ct_trigger = ct.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        ct_trigger.cancel();
    });
    let cancelled = client.call("hang", JsonValue::Object(Vec::new()), Duration::from_secs(5), ct).await.unwrap_err();
    assert_eq!(cancelled.code, error_code::USER_CANCELLED);
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(saw_cancel.load(Ordering::SeqCst));

    // 3. Timeout aborts in-flight call and returns timeout error.
    let timed_out = client
        .call("hang", JsonValue::Object(Vec::new()), Duration::from_millis(60), CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(timed_out.code, error_code::TIMEOUT);

    // 4. Server closing connection mid-call reports mcp_disabled cleanly.
    drop_on_call.store(true, Ordering::SeqCst);
    let disconnected = client
        .call("hang", JsonValue::Object(Vec::new()), Duration::from_secs(5), CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(disconnected.code, error_code::MCP_DISABLED);

    server_task.abort();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn stdio_binary_speaks_clean_mcp_jsonrpc_and_never_pollutes_stdout() {
    let bin = env!("CARGO_BIN_EXE_kadro-mcp");
    let fake_home = std::env::temp_dir().join(format!(
        "kmcp-stdio-{}-{}",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos() % 1_000_000_000
    ));
    std::fs::create_dir_all(&fake_home).unwrap();

    let mut child = Command::new(bin)
        .env("HOME", &fake_home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn kadro-mcp");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let send = |stdin: &mut std::process::ChildStdin, msg: Value| {
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
    };
    let recv = |stdout: &mut BufReader<std::process::ChildStdout>| -> Value {
        let mut line = String::new();
        let n = stdout.read_line(&mut line).unwrap();
        assert!(n > 0, "unexpected EOF from kadro-mcp stdout");
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("non-JSON output on stdout: {line:?} ({e})"))
    };

    // 1. MCP initialize handshake.
    send(
        &mut stdin,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "stdio-test", "version": "1.0.0" }
            }
        }),
    );
    let init_resp = recv(&mut stdout);
    assert_eq!(init_resp["id"], 1);
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "kadro-mcp");

    // 2. Initialized notification.
    send(&mut stdin, json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));

    // 3. List all 17 tools.
    send(&mut stdin, json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }));
    let list_resp = recv(&mut stdout);
    assert_eq!(list_resp["id"], 2);
    let tools = list_resp["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 17);

    // 4. Call get_status when Kadro is not running (isolated fake HOME) -> clean structured status.
    send(
        &mut stdin,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "get_status", "arguments": {} }
        }),
    );
    let status_resp = recv(&mut stdout);
    assert_eq!(status_resp["id"], 3);
    assert_eq!(status_resp["result"]["isError"], false);
    assert_eq!(status_resp["result"]["structuredContent"]["mcp_enabled"], false);

    // 5. Invalid image_id (/etc/passwd) is rejected cleanly with invalid_params (-32602).
    send(
        &mut stdin,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "get_image_info", "arguments": { "image_id": "/etc/passwd" } }
        }),
    );
    let bad_resp = recv(&mut stdout);
    assert_eq!(bad_resp["id"], 4);
    assert_eq!(bad_resp["error"]["code"], -32602);

    // 6. Save path traversal filename is rejected cleanly before IPC.
    send(
        &mut stdin,
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": "save_image", "arguments": { "image_id": "img_1234", "filename": "../../.zshrc" } }
        }),
    );
    let bad_save = recv(&mut stdout);
    assert_eq!(bad_save["id"], 5);
    assert_eq!(bad_save["error"]["code"], -32602);

    drop(stdin);
    let exit = child.wait().unwrap();
    assert!(exit.success());
    let _ = std::fs::remove_dir_all(&fake_home);
}
