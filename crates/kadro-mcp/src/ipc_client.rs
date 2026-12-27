//! Asynchronous Unix Domain Socket client for talking to Kadro.app.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use kadro_ipc::json::{self, JsonValue};
use kadro_ipc::protocol::{IpcError, MAX_FRAME_BYTES, PROTOCOL_VERSION, Request, Response, error_code};
use kadro_ipc::security;
use serde_json::{Map as SerdeMap, Number as SerdeNumber, Value as SerdeValue};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{Mutex, oneshot};
use tokio_util::sync::CancellationToken;

/// Client identity sent to Kadro during the IPC `hello` handshake.
#[derive(Clone, Debug, Default)]
pub struct ClientIdentity {
    pub name: String,
    pub version: String,
}

type PendingSender = oneshot::Sender<Result<JsonValue, IpcError>>;
type PendingMap = Arc<Mutex<HashMap<u64, PendingSender>>>;

struct ActiveConnection {
    writer: Arc<Mutex<OwnedWriteHalf>>,
    pending: PendingMap,
    closed: Arc<AtomicBool>,
}

/// Manages a lazy, auto-reconnecting local Unix socket connection to Kadro.app.
#[derive(Clone)]
pub struct IpcClient {
    socket_path: PathBuf,
    verify_socket_permissions: bool,
    identity: Arc<Mutex<ClientIdentity>>,
    connection: Arc<Mutex<Option<Arc<ActiveConnection>>>>,
    next_id: Arc<AtomicU64>,
}

impl IpcClient {
    /// Creates a client targeting Kadro's default private Unix socket.
    pub fn default_socket() -> Self {
        Self::new(security::default_socket_path(), true)
    }

    /// Creates a client targeting an explicit socket path (used in tests and custom layouts).
    pub fn new(socket_path: PathBuf, verify_socket_permissions: bool) -> Self {
        IpcClient {
            socket_path,
            verify_socket_permissions,
            identity: Arc::new(Mutex::new(ClientIdentity { name: "mcp-client".into(), version: String::new() })),
            connection: Arc::new(Mutex::new(None)),
            next_id: Arc::new(AtomicU64::new(1)),
        }
    }

    pub fn socket_path(&self) -> &PathBuf {
        &self.socket_path
    }

    /// Records the MCP client's name and version from the `initialize` handshake.
    pub async fn set_client_identity(&self, name: String, version: String) {
        let mut id = self.identity.lock().await;
        if !name.trim().is_empty() {
            id.name = name;
        }
        id.version = version;
    }

    /// Calls an IPC method on Kadro with explicit timeout and MCP cancellation propagation.
    pub async fn call(
        &self,
        method: &str,
        params: JsonValue,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<JsonValue, IpcError> {
        let conn = self.ensure_connected(timeout, cancel.clone()).await?;
        let req_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let request = Request { id: req_id, method: method.to_string(), params };
        match self.send_and_wait(&conn, request, timeout, cancel).await {
            Ok(value) => Ok(value),
            Err(err) => {
                if conn.closed.load(Ordering::SeqCst) {
                    self.drop_connection(&conn).await;
                }
                Err(err)
            }
        }
    }

    /// Checks whether the socket file currently exists before trying to connect.
    pub fn socket_exists(&self) -> bool {
        self.socket_path.exists()
    }

    async fn ensure_connected(
        &self,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<Arc<ActiveConnection>, IpcError> {
        let mut slot = self.connection.lock().await;
        if let Some(existing) = slot.as_ref()
            && !existing.closed.load(Ordering::SeqCst)
        {
            return Ok(Arc::clone(existing));
        }
        *slot = None;

        if self.verify_socket_permissions
            && let Err(err) = security::verify_client_socket(&self.socket_path)
        {
            if err.kind() == std::io::ErrorKind::NotFound {
                return Err(IpcError::new(
                    error_code::MCP_DISABLED,
                    "Kadro is not running or MCP integration is turned off in Kadro Settings -> General -> Advanced.",
                ));
            }
            return Err(IpcError::new(
                error_code::PERMISSION_DENIED,
                format!("Refusing to connect to unsafe IPC socket: {err}"),
            ));
        }

        let stream = UnixStream::connect(&self.socket_path).await.map_err(|err| {
            let code = match err.kind() {
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => error_code::MCP_DISABLED,
                std::io::ErrorKind::PermissionDenied => error_code::PERMISSION_DENIED,
                _ => error_code::INTERNAL_ERROR,
            };
            let message = if code == error_code::MCP_DISABLED {
                "Kadro is not running or MCP integration is turned off in Kadro Settings -> General -> Advanced."
                    .to_string()
            } else {
                format!("Failed to connect to Kadro IPC socket: {err}")
            };
            IpcError::new(code, message)
        })?;

        let (reader, writer) = stream.into_split();
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let conn = Arc::new(ActiveConnection {
            writer: Arc::new(Mutex::new(writer)),
            pending: Arc::clone(&pending),
            closed: Arc::clone(&closed),
        });

        tokio::spawn(reader_loop(reader, pending, closed));

        let identity = self.identity.lock().await.clone();
        let hello_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let hello = Request {
            id: hello_id,
            method: "hello".into(),
            params: JsonValue::object(vec![
                ("protocol_version", JsonValue::from(PROTOCOL_VERSION)),
                ("client_name", JsonValue::from(identity.name.as_str())),
                ("client_version", JsonValue::from(identity.version.as_str())),
            ]),
        };
        let hello_timeout = timeout.max(Duration::from_secs(60));
        match self.send_and_wait(&conn, hello, hello_timeout, cancel).await {
            Ok(_) => {
                *slot = Some(Arc::clone(&conn));
                Ok(conn)
            }
            Err(err) => {
                conn.closed.store(true, Ordering::SeqCst);
                Err(err)
            }
        }
    }

    async fn drop_connection(&self, target: &Arc<ActiveConnection>) {
        let mut slot = self.connection.lock().await;
        if slot.as_ref().is_some_and(|existing| Arc::ptr_eq(existing, target)) {
            *slot = None;
        }
    }

    async fn send_and_wait(
        &self,
        conn: &Arc<ActiveConnection>,
        request: Request,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<JsonValue, IpcError> {
        let req_id = request.id;
        let (tx, rx) = oneshot::channel();
        conn.pending.lock().await.insert(req_id, tx);

        if let Err(err) = write_frame_async(&conn.writer, &request.to_json()).await {
            conn.pending.lock().await.remove(&req_id);
            conn.closed.store(true, Ordering::SeqCst);
            return Err(IpcError::new(
                error_code::MCP_DISABLED,
                format!("Lost connection to Kadro while sending request: {err}"),
            ));
        }

        tokio::select! {
            biased;
            res = rx => {
                match res {
                    Ok(inner) => inner,
                    Err(_) => Err(IpcError::new(
                        error_code::MCP_DISABLED,
                        "Connection to Kadro closed (MCP disabled or authorization revoked).",
                    )),
                }
            }
            () = cancel.cancelled() => {
                conn.pending.lock().await.remove(&req_id);
                self.send_cancel(conn, req_id).await;
                Err(IpcError::new(error_code::USER_CANCELLED, "Operation was cancelled by the MCP client."))
            }
            () = tokio::time::sleep(timeout) => {
                conn.pending.lock().await.remove(&req_id);
                self.send_cancel(conn, req_id).await;
                Err(IpcError::new(
                    error_code::TIMEOUT,
                    format!("Operation timed out after {} seconds.", timeout.as_secs()),
                ))
            }
        }
    }

    async fn send_cancel(&self, conn: &Arc<ActiveConnection>, target_id: u64) {
        if conn.closed.load(Ordering::SeqCst) {
            return;
        }
        let cancel_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let cancel_req = Request {
            id: cancel_id,
            method: "cancel".into(),
            params: JsonValue::object(vec![("target_id", JsonValue::from(target_id))]),
        };
        let _ = write_frame_async(&conn.writer, &cancel_req.to_json()).await;
    }
}

async fn reader_loop(mut reader: OwnedReadHalf, pending: PendingMap, closed: Arc<AtomicBool>) {
    while let Ok(Some(value)) = read_frame_async(&mut reader).await {
        match Response::from_json(&value) {
            Ok(response) => {
                if let Some(sender) = pending.lock().await.remove(&response.id) {
                    let _ = sender.send(response.result);
                }
            }
            Err(err) => {
                eprintln!("[kadro-mcp] malformed IPC response: {err}");
                break;
            }
        }
    }
    closed.store(true, Ordering::SeqCst);
    let mut map = pending.lock().await;
    for (_, sender) in map.drain() {
        let _ = sender.send(Err(IpcError::new(
            error_code::MCP_DISABLED,
            "Disconnected from Kadro (MCP integration was disabled or permissions were revoked).",
        )));
    }
}

async fn write_frame_async(writer: &Arc<Mutex<OwnedWriteHalf>>, value: &JsonValue) -> std::io::Result<()> {
    let payload = value.to_json_string();
    let len = payload.len();
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "IPC frame size out of bounds"));
    }
    let header = (len as u32).to_be_bytes();
    let mut guard = writer.lock().await;
    guard.write_all(&header).await?;
    guard.write_all(payload.as_bytes()).await?;
    guard.flush().await
}

async fn read_frame_async(reader: &mut OwnedReadHalf) -> std::io::Result<Option<JsonValue>> {
    let mut header = [0u8; 4];
    match reader.read_exact(&mut header).await {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(err),
    }
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "IPC frame size out of bounds"));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    let text = String::from_utf8(buf).map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    json::parse(&text).map(Some).map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
}

/// Converts a `serde_json::Value` into Kadro's zero-dependency `JsonValue`.
pub fn serde_to_ipc(value: &SerdeValue) -> JsonValue {
    match value {
        SerdeValue::Null => JsonValue::Null,
        SerdeValue::Bool(b) => JsonValue::Bool(*b),
        SerdeValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                JsonValue::Int(i)
            } else if let Some(u) = n.as_u64() {
                JsonValue::from(u)
            } else {
                JsonValue::Float(n.as_f64().unwrap_or(0.0))
            }
        }
        SerdeValue::String(s) => JsonValue::Str(s.clone()),
        SerdeValue::Array(items) => JsonValue::Array(items.iter().map(serde_to_ipc).collect()),
        SerdeValue::Object(map) => JsonValue::Object(map.iter().map(|(k, v)| (k.clone(), serde_to_ipc(v))).collect()),
    }
}

/// Converts Kadro's `JsonValue` into a `serde_json::Value`.
pub fn ipc_to_serde(value: &JsonValue) -> SerdeValue {
    match value {
        JsonValue::Null => SerdeValue::Null,
        JsonValue::Bool(b) => SerdeValue::Bool(*b),
        JsonValue::Int(i) => SerdeValue::Number(SerdeNumber::from(*i)),
        JsonValue::Float(f) => SerdeNumber::from_f64(*f).map_or(SerdeValue::Null, SerdeValue::Number),
        JsonValue::Str(s) => SerdeValue::String(s.clone()),
        JsonValue::Array(items) => SerdeValue::Array(items.iter().map(ipc_to_serde).collect()),
        JsonValue::Object(entries) => {
            let mut map = SerdeMap::with_capacity(entries.len());
            for (k, v) in entries {
                map.insert(k.clone(), ipc_to_serde(v));
            }
            SerdeValue::Object(map)
        }
    }
}
