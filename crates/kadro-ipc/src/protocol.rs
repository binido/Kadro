//! Length-prefixed JSON IPC protocol, shared limits and MCP client config snippets.

use std::io::{self, Read, Write};

use crate::json::{self, JsonValue};

/// Protocol version spoken by Kadro and `kadro-mcp`.
pub const PROTOCOL_VERSION: u64 = 1;

/// Hard upper bound on one framed IPC message (16 MiB).
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Maximum raw encoded image payload returned inline as MCP Image Content (4 MiB).
pub const MAX_TRANSPORT_IMAGE_BYTES: usize = 4 * 1024 * 1024;

/// Default longest edge in pixels for images returned over MCP transport.
pub const DEFAULT_MAX_IMAGE_DIMENSION: u32 = 2048;

/// Hard upper bound on `max_dimension` for transport images.
pub const MAX_TRANSPORT_IMAGE_DIMENSION: u32 = 4096;

/// Hard upper bound on resize/crop output dimensions to prevent OOM.
pub const MAX_EDIT_DIMENSION: u32 = 16_384;

/// Maximum number of results returned by `search_library`.
pub const MAX_SEARCH_RESULTS: usize = 50;

/// Default number of results returned by `search_library`.
pub const DEFAULT_SEARCH_RESULTS: usize = 20;

/// Maximum number of annotations or redaction regions per tool call.
pub const MAX_ANNOTATIONS_PER_CALL: usize = 200;

/// Maximum text excerpt length per library search result.
pub const MAX_TEXT_EXCERPT_CHARS: usize = 240;

/// Maximum allowed input image file size (matches Kadro editor's 256 MiB limit).
pub const MAX_IMAGE_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// Standard IPC error codes shared between Kadro and `kadro-mcp`.
pub mod error_code {
    pub const MCP_DISABLED: &str = "mcp_disabled";
    pub const UNAUTHORIZED: &str = "unauthorized";
    pub const USER_CANCELLED: &str = "user_cancelled";
    pub const PERMISSION_DENIED: &str = "permission_denied";
    pub const CAPTURE_IN_PROGRESS: &str = "capture_in_progress";
    pub const NOT_FOUND: &str = "not_found";
    pub const INVALID_PARAMS: &str = "invalid_params";
    pub const TIMEOUT: &str = "timeout";
    pub const CONFLICT: &str = "conflict";
    pub const INTERNAL_ERROR: &str = "internal_error";
}

/// Request sent from `kadro-mcp` to Kadro over the local Unix socket.
#[derive(Clone, PartialEq, Debug)]
pub struct Request {
    pub id: u64,
    pub method: String,
    pub params: JsonValue,
}

impl Request {
    pub fn to_json(&self) -> JsonValue {
        JsonValue::object(vec![
            ("id", JsonValue::from(self.id)),
            ("method", JsonValue::from(self.method.as_str())),
            ("params", self.params.clone()),
        ])
    }

    pub fn from_json(value: &JsonValue) -> Result<Self, String> {
        let id = value.get_u64("id").ok_or_else(|| "missing numeric request id".to_string())?;
        let method = value.get_str("method").ok_or_else(|| "missing request method".to_string())?.to_string();
        let params = value.get("params").cloned().unwrap_or_else(|| JsonValue::Object(Vec::new()));
        Ok(Request { id, method, params })
    }
}

/// Structured error returned by Kadro over IPC.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct IpcError {
    pub code: String,
    pub message: String,
}

impl IpcError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        IpcError { code: code.into(), message: message.into() }
    }
}

/// Response returned from Kadro to `kadro-mcp`.
#[derive(Clone, PartialEq, Debug)]
pub struct Response {
    pub id: u64,
    pub result: Result<JsonValue, IpcError>,
}

impl Response {
    pub fn ok(id: u64, value: JsonValue) -> Self {
        Response { id, result: Ok(value) }
    }

    pub fn err(id: u64, code: impl Into<String>, message: impl Into<String>) -> Self {
        Response { id, result: Err(IpcError::new(code, message)) }
    }

    pub fn to_json(&self) -> JsonValue {
        match &self.result {
            Ok(value) => JsonValue::object(vec![
                ("id", JsonValue::from(self.id)),
                ("ok", JsonValue::Bool(true)),
                ("result", value.clone()),
            ]),
            Err(err) => JsonValue::object(vec![
                ("id", JsonValue::from(self.id)),
                ("ok", JsonValue::Bool(false)),
                (
                    "error",
                    JsonValue::object(vec![
                        ("code", JsonValue::from(err.code.as_str())),
                        ("message", JsonValue::from(err.message.as_str())),
                    ]),
                ),
            ]),
        }
    }

    pub fn from_json(value: &JsonValue) -> Result<Self, String> {
        let id = value.get_u64("id").ok_or_else(|| "missing numeric response id".to_string())?;
        let ok = value.get_bool("ok").ok_or_else(|| "missing boolean ok flag".to_string())?;
        if ok {
            let result = value.get("result").cloned().unwrap_or(JsonValue::Null);
            Ok(Response { id, result: Ok(result) })
        } else {
            let err = value.get("error").ok_or_else(|| "missing error object".to_string())?;
            let code = err.get_str("code").unwrap_or(error_code::INTERNAL_ERROR).to_string();
            let message = err.get_str("message").unwrap_or("unknown IPC error").to_string();
            Ok(Response { id, result: Err(IpcError { code, message }) })
        }
    }
}

/// Writes one length-prefixed UTF-8 JSON frame.
pub fn write_frame<W: Write>(writer: &mut W, value: &JsonValue) -> io::Result<()> {
    let payload = value.to_json_string();
    let len = payload.len();
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("IPC frame size {len} out of bounds")));
    }
    let header = (len as u32).to_be_bytes();
    writer.write_all(&header)?;
    writer.write_all(payload.as_bytes())?;
    writer.flush()
}

/// Reads one length-prefixed UTF-8 JSON frame. Returns `Ok(None)` on clean EOF before a frame starts.
pub fn read_frame<R: Read>(reader: &mut R) -> io::Result<Option<JsonValue>> {
    let mut header = [0u8; 4];
    match reader.read_exact(&mut header) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(err),
    }
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("IPC frame size {len} out of bounds")));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    let text = String::from_utf8(buf).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    json::parse(&text).map(Some).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

/// MCP client configuration format for the Settings copy button and documentation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ClientConfigFormat {
    ClaudeCode,
    Codex,
    OpenCode,
    GenericJson,
}

/// Renders a ready-to-paste client configuration snippet for `binary_path`.
pub fn client_config_snippet(format: ClientConfigFormat, binary_path: &str) -> String {
    let escaped_json = JsonValue::from(binary_path).to_json_string();
    let escaped_shell = shell_single_quote(binary_path);
    match format {
        ClientConfigFormat::ClaudeCode => {
            format!("claude mcp add --transport stdio kadro -- {escaped_shell}")
        }
        ClientConfigFormat::Codex => {
            format!("[mcp_servers.kadro]\ncommand = {escaped_json}\n")
        }
        ClientConfigFormat::OpenCode => {
            format!(
                "{{\n  \"$schema\": \"https://opencode.ai/config.json\",\n  \"mcp\": {{\n    \"servers\": {{\n      \"kadro\": {{\n        \"type\": \"local\",\n        \"command\": [{escaped_json}]\n      }}\n    }}\n  }}\n}}\n"
            )
        }
        ClientConfigFormat::GenericJson => {
            format!(
                "{{\n  \"mcpServers\": {{\n    \"kadro\": {{\n      \"command\": {escaped_json}\n    }}\n  }}\n}}\n"
            )
        }
    }
}

fn shell_single_quote(text: &str) -> String {
    if !text.is_empty() && text.bytes().all(|b| b.is_ascii_alphanumeric() || b"/-_.~".contains(&b)) {
        return text.to_string();
    }
    format!("'{}'", text.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_and_response_frames_round_trip() {
        let req = Request {
            id: 7,
            method: "recognize_text".into(),
            params: JsonValue::object(vec![("image_id", JsonValue::from("img_123"))]),
        };
        let mut wire = Vec::new();
        write_frame(&mut wire, &req.to_json()).unwrap();
        let parsed = read_frame(&mut wire.as_slice()).unwrap().unwrap();
        assert_eq!(Request::from_json(&parsed).unwrap(), req);

        let resp = Response::err(7, error_code::UNAUTHORIZED, "Client denied");
        wire.clear();
        write_frame(&mut wire, &resp.to_json()).unwrap();
        let parsed = read_frame(&mut wire.as_slice()).unwrap().unwrap();
        assert_eq!(Response::from_json(&parsed).unwrap(), resp);
    }

    #[test]
    fn oversized_and_empty_frames_are_rejected() {
        let zero = 0u32.to_be_bytes();
        assert!(read_frame(&mut zero.as_slice()).is_err());
        let huge = ((MAX_FRAME_BYTES as u32) + 1).to_be_bytes();
        assert!(read_frame(&mut huge.as_slice()).is_err());
        let empty: [u8; 0] = [];
        assert_eq!(read_frame(&mut empty.as_slice()).unwrap(), None);
    }

    #[test]
    fn config_snippets_escape_paths_and_match_client_schemas() {
        let path = "/usr/local/bin/kadro-mcp";
        assert_eq!(
            client_config_snippet(ClientConfigFormat::ClaudeCode, path),
            "claude mcp add --transport stdio kadro -- /usr/local/bin/kadro-mcp"
        );
        assert!(client_config_snippet(ClientConfigFormat::Codex, path).contains("[mcp_servers.kadro]"));
        let opencode = client_config_snippet(ClientConfigFormat::OpenCode, path);
        let parsed = json::parse(&opencode).unwrap();
        assert_eq!(
            parsed
                .get("mcp")
                .and_then(|m| m.get("servers"))
                .and_then(|s| s.get("kadro"))
                .and_then(|k| k.get_str("type")),
            Some("local")
        );
        let spaced = "/Applications/My Kadro/kadro-mcp";
        assert!(
            client_config_snippet(ClientConfigFormat::ClaudeCode, spaced)
                .contains("'/Applications/My Kadro/kadro-mcp'")
        );
    }
}
