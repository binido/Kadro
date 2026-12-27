//! MCP tool definitions, JSON schemas, and `ServerHandler` implementation for `kadro-mcp`.

use std::time::Duration;

use kadro_ipc::json::JsonValue;
use kadro_ipc::protocol::{
    DEFAULT_MAX_IMAGE_DIMENSION, DEFAULT_SEARCH_RESULTS, IpcError, MAX_ANNOTATIONS_PER_CALL, MAX_EDIT_DIMENSION,
    MAX_SEARCH_RESULTS, MAX_TRANSPORT_IMAGE_DIMENSION, error_code,
};
use kadro_ipc::security;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock, Implementation, InitializeRequestParams, InitializeResult, ServerCapabilities,
    ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::ipc_client::{IpcClient, ipc_to_serde, serde_to_ipc};

const DEFAULT_OPERATION_TIMEOUT_SECS: u64 = 60;
const DEFAULT_INTERACTIVE_TIMEOUT_SECS: u64 = 120;
const MIN_TIMEOUT_SECS: u64 = 5;
const MAX_TIMEOUT_SECS: u64 = 300;

/// MCP server exposing Kadro's local screenshot, OCR, library, and image-processing tools.
#[derive(Clone)]
pub struct KadroMcpServer {
    ipc: IpcClient,
    tool_router: ToolRouter<Self>,
}

impl Default for KadroMcpServer {
    fn default() -> Self {
        Self::new()
    }
}

impl KadroMcpServer {
    /// Creates an MCP server backed by Kadro's default private Unix socket.
    pub fn new() -> Self {
        Self::with_ipc(IpcClient::default_socket())
    }

    /// Creates an MCP server using an explicit `IpcClient` (useful for integration tests).
    pub fn with_ipc(ipc: IpcClient) -> Self {
        KadroMcpServer { ipc, tool_router: Self::tool_router() }
    }

    /// Lists all registered MCP tools and their generated JSON schemas.
    pub fn list_registered_tools(&self) -> Vec<Tool> {
        self.tool_router.list_all()
    }

    async fn call_ipc(
        &self,
        method: &str,
        params: JsonValue,
        timeout: Duration,
        context: &RequestContext<RoleServer>,
    ) -> Result<JsonValue, IpcError> {
        self.ipc.call(method, params, timeout, context.ct.clone()).await
    }
}

/// Optional parameters for interactive region capture.
#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct CaptureRegionParams {
    /// Whether to return the captured image inline as MCP image content (default: true).
    #[serde(default)]
    pub include_image: Option<bool>,
    /// Whether to also save the screenshot into Kadro's configured screenshots folder (default: false).
    #[serde(default)]
    pub save: Option<bool>,
    /// Maximum longest edge in pixels for the inline MCP image copy (64..=4096, default: 2048).
    #[serde(default)]
    pub max_dimension: Option<u32>,
    /// Timeout in seconds while waiting for the user to finish selecting (5..=300, default: 120).
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
}

/// Optional parameters for non-interactive full-screen capture (always asks user confirmation).
#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct CaptureScreenParams {
    /// Zero-based display index to capture. Omit to capture the display currently under the pointer.
    #[serde(default)]
    pub display_index: Option<usize>,
    /// Whether to return the captured image inline as MCP image content (default: true).
    #[serde(default)]
    pub include_image: Option<bool>,
    /// Whether to also save the screenshot into Kadro's configured screenshots folder (default: false).
    #[serde(default)]
    pub save: Option<bool>,
    /// Maximum longest edge in pixels for the inline MCP image copy (64..=4096, default: 2048).
    #[serde(default)]
    pub max_dimension: Option<u32>,
    /// Timeout in seconds while waiting for confirmation and capture (5..=300, default: 60).
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
}

/// Window selection mode for `capture_window`.
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WindowCaptureMode {
    /// Let the user click a window interactively in Kadro's window picker overlay.
    #[default]
    Interactive,
    /// Capture the currently active frontmost window after explicit user confirmation.
    Active,
}

/// Parameters for window capture.
#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct CaptureWindowParams {
    /// Whether to let the user pick a window interactively or capture the active window (default: "interactive").
    #[serde(default)]
    pub mode: WindowCaptureMode,
    /// Whether to return the captured image inline as MCP image content (default: true).
    #[serde(default)]
    pub include_image: Option<bool>,
    /// Whether to also save the screenshot into Kadro's configured screenshots folder (default: false).
    #[serde(default)]
    pub save: Option<bool>,
    /// Maximum longest edge in pixels for the inline MCP image copy (64..=4096, default: 2048).
    #[serde(default)]
    pub max_dimension: Option<u32>,
    /// Timeout in seconds while waiting for window selection or confirmation (5..=300, default: 120).
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
}

/// Parameters for interactive scrolling capture.
#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct CaptureScrollingParams {
    /// Whether to return the stitched image inline as MCP image content (default: true).
    #[serde(default)]
    pub include_image: Option<bool>,
    /// Whether to also save the stitched screenshot into Kadro's configured screenshots folder (default: false).
    #[serde(default)]
    pub save: Option<bool>,
    /// Maximum longest edge in pixels for the inline MCP image copy (64..=4096, default: 2048).
    #[serde(default)]
    pub max_dimension: Option<u32>,
    /// Timeout in seconds while waiting for the scrolling capture to complete (5..=300, default: 120).
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
}

/// Parameters for repeating the last selected screen region (always asks user confirmation).
#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct CaptureRepeatParams {
    /// Whether to return the captured image inline as MCP image content (default: true).
    #[serde(default)]
    pub include_image: Option<bool>,
    /// Whether to also save the screenshot into Kadro's configured screenshots folder (default: false).
    #[serde(default)]
    pub save: Option<bool>,
    /// Maximum longest edge in pixels for the inline MCP image copy (64..=4096, default: 2048).
    #[serde(default)]
    pub max_dimension: Option<u32>,
    /// Timeout in seconds while waiting for confirmation and capture (5..=300, default: 60).
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
}

/// Parameters for offline OCR via Apple Vision.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct RecognizeTextParams {
    /// Opaque image identifier returned by a capture, edit, or library search tool (`img_...` or `lib_...`).
    pub image_id: String,
    /// Optional Apple Vision language tag (for example `en-US` or `ru-RU`). Omit for macOS system languages.
    #[serde(default)]
    pub language: Option<String>,
    /// Join recognized lines into a single line with hyphenation repair (defaults to Kadro's setting).
    #[serde(default)]
    pub single_line: Option<bool>,
}

/// Parameters for QR and barcode detection via Apple Vision.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct RecognizeCodesParams {
    /// Opaque image identifier returned by a capture, edit, or library search tool (`img_...` or `lib_...`).
    pub image_id: String,
}

/// Parameters for inspecting image dimensions and metadata.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct GetImageInfoParams {
    /// Opaque image identifier returned by a capture, edit, or library search tool (`img_...` or `lib_...`).
    pub image_id: String,
}

/// Parameters for searching Kadro's local screenshot library.
#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct SearchLibraryParams {
    /// Space-separated search words matched against screenshot name, date, and offline OCR text.
    #[serde(default)]
    pub query: Option<String>,
    /// Optional inclusive start date filter in `YYYY-MM-DD` format.
    #[serde(default)]
    pub date_from: Option<String>,
    /// Optional inclusive end date filter in `YYYY-MM-DD` format.
    #[serde(default)]
    pub date_to: Option<String>,
    /// Maximum number of results to return (1..=50, default: 20).
    #[serde(default)]
    pub limit: Option<usize>,
    /// Zero-based pagination offset (default: 0).
    #[serde(default)]
    pub offset: Option<usize>,
}

/// Parameters for fetching a specific screenshot from Kadro's library.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct GetScreenshotParams {
    /// Library screenshot identifier (`lib_...`) returned by `search_library`.
    pub id: String,
    /// Whether to include the screenshot inline as MCP image content (default: true).
    #[serde(default)]
    pub include_image: Option<bool>,
    /// Maximum longest edge in pixels for the inline MCP image copy (64..=4096, default: 2048).
    #[serde(default)]
    pub max_dimension: Option<u32>,
}

/// Empty input schema for `get_status`.
#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct GetStatusParams {}

/// Parameters for cropping an image.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct CropImageParams {
    /// Opaque image identifier (`img_...` or `lib_...`).
    pub image_id: String,
    /// Left offset of the crop rectangle in source pixels (origin at top-left, >= 0).
    pub x: f64,
    /// Top offset of the crop rectangle in source pixels (origin at top-left, >= 0).
    pub y: f64,
    /// Width of the crop rectangle in source pixels (>= 1).
    pub width: f64,
    /// Height of the crop rectangle in source pixels (>= 1).
    pub height: f64,
    /// Whether to return the cropped image inline as MCP image content (default: true).
    #[serde(default)]
    pub include_image: Option<bool>,
    /// Maximum longest edge in pixels for the inline MCP image copy (64..=4096, default: 2048).
    #[serde(default)]
    pub max_dimension: Option<u32>,
}

/// Parameters for resizing an image.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ResizeImageParams {
    /// Opaque image identifier (`img_...` or `lib_...`).
    pub image_id: String,
    /// Target output width in pixels (1..=16384). Provide width, height, or both.
    #[serde(default)]
    pub width: Option<u32>,
    /// Target output height in pixels (1..=16384). Provide width, height, or both.
    #[serde(default)]
    pub height: Option<u32>,
    /// Preserve aspect ratio (default: true). When false, both width and height are required.
    #[serde(default)]
    pub keep_aspect_ratio: Option<bool>,
    /// Whether to return the resized image inline as MCP image content (default: true).
    #[serde(default)]
    pub include_image: Option<bool>,
    /// Maximum longest edge in pixels for the inline MCP image copy (64..=4096, default: 2048).
    #[serde(default)]
    pub max_dimension: Option<u32>,
}

/// Supported visual annotation tools matching Kadro's native editor.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AnnotationTool {
    Arrow,
    Line,
    Rect,
    Oval,
    Pen,
    Highlighter,
    Text,
    Counter,
    Spotlight,
    Magnifier,
}

/// Annotation stroke/text size preset.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AnnotationSize {
    S,
    M,
    L,
    Xl,
}

/// Pixel coordinate point (origin at top-left).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
pub struct PointParam {
    pub x: f64,
    pub y: f64,
}

/// Single annotation to draw on top of an image.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct AnnotationSpec {
    /// Annotation tool to draw.
    pub tool: AnnotationTool,
    /// Start or anchor X coordinate in pixels (required for all tools except `pen` and `highlighter`).
    #[serde(default)]
    pub x: Option<f64>,
    /// Start or anchor Y coordinate in pixels (required for all tools except `pen` and `highlighter`).
    #[serde(default)]
    pub y: Option<f64>,
    /// End or opposite-corner X coordinate in pixels (required for two-point shapes: arrow, line, rect, oval, spotlight, magnifier).
    #[serde(default)]
    pub x2: Option<f64>,
    /// End or opposite-corner Y coordinate in pixels (required for two-point shapes: arrow, line, rect, oval, spotlight, magnifier).
    #[serde(default)]
    pub y2: Option<f64>,
    /// Polyline points for `pen` and `highlighter` tools (minimum 2 points).
    #[serde(default)]
    pub points: Option<Vec<PointParam>>,
    /// Text string for the `text` tool.
    #[serde(default)]
    pub text: Option<String>,
    /// Stroke or fill color in `#RRGGBB` hex format (default: `#FF3B30`).
    #[serde(default)]
    pub color: Option<String>,
    /// Size preset (`s`, `m`, `l`, `xl`; default: `m`).
    #[serde(default)]
    pub size: Option<AnnotationSize>,
    /// Optional tool-specific style index (for example arrow: 0=filled, 1=open, 2=both; rect: 0=outline, 1=rounded, 2=filled).
    #[serde(default)]
    pub style: Option<usize>,
}

/// Parameters for drawing annotations on an image.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct AnnotateImageParams {
    /// Opaque image identifier (`img_...` or `lib_...`).
    pub image_id: String,
    /// Ordered list of annotations to render onto the image (1..=200 items).
    pub annotations: Vec<AnnotationSpec>,
    /// Whether to return the annotated image inline as MCP image content (default: true).
    #[serde(default)]
    pub include_image: Option<bool>,
    /// Maximum longest edge in pixels for the inline MCP image copy (64..=4096, default: 2048).
    #[serde(default)]
    pub max_dimension: Option<u32>,
}

/// Rectangular pixel region to redact.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
pub struct RedactRegion {
    /// Left offset in source pixels.
    pub x: f64,
    /// Top offset in source pixels.
    pub y: f64,
    /// Width of the region in pixels (>= 1).
    pub width: f64,
    /// Height of the region in pixels (>= 1).
    pub height: f64,
}

/// Redaction visual style.
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RedactMode {
    /// Irreversible solid fill using the region's average color (recommended for secrets).
    #[default]
    Solid,
    /// Pixelation blocks (less secure than solid for short text).
    Pixelate,
    /// Gaussian blur (less secure than solid for short text).
    Blur,
}

/// Strength preset for pixelate and blur redaction modes.
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RedactStrength {
    Light,
    Medium,
    #[default]
    Strong,
}

/// Parameters for redacting sensitive regions of an image.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct RedactImageParams {
    /// Opaque image identifier (`img_...` or `lib_...`).
    pub image_id: String,
    /// Rectangular regions to obscure (1..=200 items).
    pub regions: Vec<RedactRegion>,
    /// Redaction style (`solid`, `pixelate`, `blur`; default: `solid`).
    #[serde(default)]
    pub mode: RedactMode,
    /// Strength preset for `pixelate` and `blur` modes (default: `strong`).
    #[serde(default)]
    pub strength: RedactStrength,
    /// Whether to return the redacted image inline as MCP image content (default: true).
    #[serde(default)]
    pub include_image: Option<bool>,
    /// Maximum longest edge in pixels for the inline MCP image copy (64..=4096, default: 2048).
    #[serde(default)]
    pub max_dimension: Option<u32>,
}

/// Export image format supported by Kadro.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ExportFormat {
    Png,
    Jpeg,
    Heic,
    Auto,
}

/// Parameters for exporting an image into Kadro's configured screenshots folder.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct SaveImageParams {
    /// Opaque image identifier (`img_...` or `lib_...`).
    pub image_id: String,
    /// Target format (`png`, `jpeg`, `heic`, or `auto`). Defaults to Kadro's configured save format.
    #[serde(default)]
    pub format: Option<ExportFormat>,
    /// Optional plain file name without extension or directory separators. Files are always written inside Kadro's configured screenshots folder without overwriting existing files.
    #[serde(default)]
    pub filename: Option<String>,
    /// Downscale Retina screenshots to 1x when saving (defaults to Kadro's setting).
    #[serde(default)]
    pub downscale_retina: Option<bool>,
    /// Add the saved screenshot to Kadro's local library index (defaults to true when the library is enabled).
    #[serde(default)]
    pub add_to_library: Option<bool>,
}

/// Parameters for uploading an image to Kadro's configured S3-compatible storage (always asks explicit user confirmation).
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct UploadImageParams {
    /// Opaque image identifier (`img_...` or `lib_...`).
    pub image_id: String,
    /// Optional image format override (`png`, `jpeg`, `heic`, or `auto`).
    #[serde(default)]
    pub format: Option<ExportFormat>,
    /// Downscale Retina screenshots to 1x before uploading (defaults to Kadro's setting).
    #[serde(default)]
    pub downscale_retina: Option<bool>,
    /// Timeout in seconds while waiting for user confirmation and S3 upload (5..=300, default: 60).
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
}

#[tool_router]
impl KadroMcpServer {
    #[tool(
        name = "get_status",
        description = "Check whether Kadro is running, whether MCP integration is enabled, and the status of macOS Screen Recording, Accessibility, library, and upload capabilities without exposing secrets.",
        annotations(read_only_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    pub async fn get_status(
        &self,
        Parameters(_params): Parameters<GetStatusParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        if !self.ipc.socket_exists() {
            return Ok(CallToolResult::structured(json!({
                "kadro_running": false,
                "mcp_enabled": false,
                "authorized": false,
                "socket_path": self.ipc.socket_path().to_string_lossy(),
                "message": "Kadro is not running or MCP integration is disabled in Kadro Settings -> General -> Advanced."
            })));
        }
        match self
            .call_ipc(
                "get_status",
                JsonValue::Object(Vec::new()),
                Duration::from_secs(DEFAULT_OPERATION_TIMEOUT_SECS),
                &context,
            )
            .await
        {
            Ok(val) => Ok(CallToolResult::structured(ipc_to_serde(&val))),
            Err(err) if err.code == error_code::MCP_DISABLED => Ok(CallToolResult::structured(json!({
                "kadro_running": false,
                "mcp_enabled": false,
                "authorized": false,
                "message": err.message
            }))),
            Err(err) => Ok(ipc_error_result(&err)),
        }
    }

    #[tool(
        name = "capture_region",
        description = "Open Kadro's interactive region selection overlay so the user can drag a screen area to capture. Returns an opaque image_id, metadata, and optional MCP image content. Press Esc to cancel.",
        annotations(read_only_hint = false, destructive_hint = false, open_world_hint = false)
    )]
    pub async fn capture_region(
        &self,
        Parameters(params): Parameters<CaptureRegionParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        validate_max_dimension(params.max_dimension)?;
        let timeout = resolve_timeout(params.timeout_seconds, DEFAULT_INTERACTIVE_TIMEOUT_SECS)?;
        let ipc_params = serde_to_ipc(&serde_json::to_value(&params).unwrap_or_else(|_| json!({})));
        match self.call_ipc("capture_region", ipc_params, timeout, &context).await {
            Ok(val) => Ok(image_or_metadata_result(&val)),
            Err(err) => Ok(ipc_error_result(&err)),
        }
    }

    #[tool(
        name = "capture_screen",
        description = "Capture an entire display after explicit user confirmation in Kadro. Returns an opaque image_id, metadata, and optional MCP image content.",
        annotations(read_only_hint = false, destructive_hint = false, open_world_hint = false)
    )]
    pub async fn capture_screen(
        &self,
        Parameters(params): Parameters<CaptureScreenParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        validate_max_dimension(params.max_dimension)?;
        let timeout = resolve_timeout(params.timeout_seconds, DEFAULT_OPERATION_TIMEOUT_SECS)?;
        let ipc_params = serde_to_ipc(&serde_json::to_value(&params).unwrap_or_else(|_| json!({})));
        match self.call_ipc("capture_screen", ipc_params, timeout, &context).await {
            Ok(val) => Ok(image_or_metadata_result(&val)),
            Err(err) => Ok(ipc_error_result(&err)),
        }
    }

    #[tool(
        name = "capture_window",
        description = "Capture a window interactively via Kadro's window picker (default) or capture the currently active window after explicit user confirmation. Returns an opaque image_id, metadata, and optional MCP image content.",
        annotations(read_only_hint = false, destructive_hint = false, open_world_hint = false)
    )]
    pub async fn capture_window(
        &self,
        Parameters(params): Parameters<CaptureWindowParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        validate_max_dimension(params.max_dimension)?;
        let default_timeout = match params.mode {
            WindowCaptureMode::Interactive => DEFAULT_INTERACTIVE_TIMEOUT_SECS,
            WindowCaptureMode::Active => DEFAULT_OPERATION_TIMEOUT_SECS,
        };
        let timeout = resolve_timeout(params.timeout_seconds, default_timeout)?;
        let ipc_params = serde_to_ipc(&serde_json::to_value(&params).unwrap_or_else(|_| json!({})));
        match self.call_ipc("capture_window", ipc_params, timeout, &context).await {
            Ok(val) => Ok(image_or_metadata_result(&val)),
            Err(err) => Ok(ipc_error_result(&err)),
        }
    }

    #[tool(
        name = "capture_scrolling",
        description = "Start Kadro's interactive scrolling capture so the user can select a region and stitch a long scrolling screenshot (automatically with Accessibility permission or manually). Returns an opaque image_id, metadata, and optional MCP image content.",
        annotations(read_only_hint = false, destructive_hint = false, open_world_hint = false)
    )]
    pub async fn capture_scrolling(
        &self,
        Parameters(params): Parameters<CaptureScrollingParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        validate_max_dimension(params.max_dimension)?;
        let timeout = resolve_timeout(params.timeout_seconds, DEFAULT_INTERACTIVE_TIMEOUT_SECS)?;
        let ipc_params = serde_to_ipc(&serde_json::to_value(&params).unwrap_or_else(|_| json!({})));
        match self.call_ipc("capture_scrolling", ipc_params, timeout, &context).await {
            Ok(val) => Ok(image_or_metadata_result(&val)),
            Err(err) => Ok(ipc_error_result(&err)),
        }
    }

    #[tool(
        name = "capture_repeat",
        description = "Repeat the last selected region capture after explicit user confirmation in Kadro. Fails cleanly if no previous region exists or its display was disconnected.",
        annotations(read_only_hint = false, destructive_hint = false, open_world_hint = false)
    )]
    pub async fn capture_repeat(
        &self,
        Parameters(params): Parameters<CaptureRepeatParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        validate_max_dimension(params.max_dimension)?;
        let timeout = resolve_timeout(params.timeout_seconds, DEFAULT_OPERATION_TIMEOUT_SECS)?;
        let ipc_params = serde_to_ipc(&serde_json::to_value(&params).unwrap_or_else(|_| json!({})));
        match self.call_ipc("capture_repeat", ipc_params, timeout, &context).await {
            Ok(val) => Ok(image_or_metadata_result(&val)),
            Err(err) => Ok(ipc_error_result(&err)),
        }
    }

    #[tool(
        name = "recognize_text",
        description = "Run offline Apple Vision OCR on a captured, edited, or library image identified by image_id. Returns joined text and individual text lines.",
        annotations(read_only_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    pub async fn recognize_text(
        &self,
        Parameters(params): Parameters<RecognizeTextParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        validate_image_id(&params.image_id)?;
        let ipc_params = serde_to_ipc(&serde_json::to_value(&params).unwrap_or_else(|_| json!({})));
        match self
            .call_ipc("recognize_text", ipc_params, Duration::from_secs(DEFAULT_OPERATION_TIMEOUT_SECS), &context)
            .await
        {
            Ok(val) => Ok(CallToolResult::structured(ipc_to_serde(&val))),
            Err(err) => Ok(ipc_error_result(&err)),
        }
    }

    #[tool(
        name = "recognize_codes",
        description = "Detect QR codes and barcodes offline using Apple Vision on an image identified by image_id.",
        annotations(read_only_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    pub async fn recognize_codes(
        &self,
        Parameters(params): Parameters<RecognizeCodesParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        validate_image_id(&params.image_id)?;
        let ipc_params = serde_to_ipc(&serde_json::to_value(&params).unwrap_or_else(|_| json!({})));
        match self
            .call_ipc("recognize_codes", ipc_params, Duration::from_secs(DEFAULT_OPERATION_TIMEOUT_SECS), &context)
            .await
        {
            Ok(val) => Ok(CallToolResult::structured(ipc_to_serde(&val))),
            Err(err) => Ok(ipc_error_result(&err)),
        }
    }

    #[tool(
        name = "get_image_info",
        description = "Return dimensions, Retina scale, DPI, file format, color model, alpha flag, and byte size for an image identified by image_id.",
        annotations(read_only_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    pub async fn get_image_info(
        &self,
        Parameters(params): Parameters<GetImageInfoParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        validate_image_id(&params.image_id)?;
        let ipc_params = serde_to_ipc(&serde_json::to_value(&params).unwrap_or_else(|_| json!({})));
        match self
            .call_ipc("get_image_info", ipc_params, Duration::from_secs(DEFAULT_OPERATION_TIMEOUT_SECS), &context)
            .await
        {
            Ok(val) => Ok(CallToolResult::structured(ipc_to_serde(&val))),
            Err(err) => Ok(ipc_error_result(&err)),
        }
    }

    #[tool(
        name = "search_library",
        description = "Search Kadro's local screenshot library by file name, date range, and offline recognized text. Requires explicit user approval before exposing library entries. Results are capped at 50 items per call.",
        annotations(read_only_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    pub async fn search_library(
        &self,
        Parameters(params): Parameters<SearchLibraryParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        if let Some(limit) = params.limit
            && (limit == 0 || limit > MAX_SEARCH_RESULTS)
        {
            return Err(McpError::invalid_params(
                format!("limit must be between 1 and {MAX_SEARCH_RESULTS} (default {DEFAULT_SEARCH_RESULTS})"),
                None,
            ));
        }
        let ipc_params = serde_to_ipc(&serde_json::to_value(&params).unwrap_or_else(|_| json!({})));
        match self
            .call_ipc("search_library", ipc_params, Duration::from_secs(DEFAULT_OPERATION_TIMEOUT_SECS), &context)
            .await
        {
            Ok(val) => Ok(CallToolResult::structured(ipc_to_serde(&val))),
            Err(err) => Ok(ipc_error_result(&err)),
        }
    }

    #[tool(
        name = "get_screenshot",
        description = "Retrieve a specific screenshot from Kadro's library by its opaque id returned from search_library. Requires explicit user approval before reading library files.",
        annotations(read_only_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    pub async fn get_screenshot(
        &self,
        Parameters(params): Parameters<GetScreenshotParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        if !params.id.trim().starts_with("lib_") {
            return Err(McpError::invalid_params(
                "id must be a library screenshot identifier ('lib_...') returned by search_library",
                None,
            ));
        }
        validate_max_dimension(params.max_dimension)?;
        let ipc_params = serde_to_ipc(&serde_json::to_value(&params).unwrap_or_else(|_| json!({})));
        match self
            .call_ipc("get_screenshot", ipc_params, Duration::from_secs(DEFAULT_OPERATION_TIMEOUT_SECS), &context)
            .await
        {
            Ok(val) => Ok(image_or_metadata_result(&val)),
            Err(err) => Ok(ipc_error_result(&err)),
        }
    }

    #[tool(
        name = "crop_image",
        description = "Crop an image to a pixel rectangle using Kadro's document engine. Produces a new session image_id without modifying the source image.",
        annotations(read_only_hint = false, destructive_hint = false, open_world_hint = false)
    )]
    pub async fn crop_image(
        &self,
        Parameters(params): Parameters<CropImageParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        validate_image_id(&params.image_id)?;
        if !params.x.is_finite()
            || !params.y.is_finite()
            || !params.width.is_finite()
            || !params.height.is_finite()
            || params.x < 0.0
            || params.y < 0.0
            || params.width < 1.0
            || params.height < 1.0
        {
            return Err(McpError::invalid_params(
                "x and y must be finite numbers >= 0, and width and height must be finite numbers >= 1",
                None,
            ));
        }
        validate_max_dimension(params.max_dimension)?;
        let ipc_params = serde_to_ipc(&serde_json::to_value(&params).unwrap_or_else(|_| json!({})));
        match self
            .call_ipc("crop_image", ipc_params, Duration::from_secs(DEFAULT_OPERATION_TIMEOUT_SECS), &context)
            .await
        {
            Ok(val) => Ok(image_or_metadata_result(&val)),
            Err(err) => Ok(ipc_error_result(&err)),
        }
    }

    #[tool(
        name = "resize_image",
        description = "Resize an image to target pixel dimensions using Kadro's high-quality Core Graphics renderer. Produces a new session image_id.",
        annotations(read_only_hint = false, destructive_hint = false, open_world_hint = false)
    )]
    pub async fn resize_image(
        &self,
        Parameters(params): Parameters<ResizeImageParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        validate_image_id(&params.image_id)?;
        let keep_aspect = params.keep_aspect_ratio.unwrap_or(true);
        if params.width.is_none() && params.height.is_none() {
            return Err(McpError::invalid_params("at least one of width or height must be provided", None));
        }
        if !keep_aspect && (params.width.is_none() || params.height.is_none()) {
            return Err(McpError::invalid_params(
                "both width and height are required when keep_aspect_ratio is false",
                None,
            ));
        }
        for (name, val) in [("width", params.width), ("height", params.height)] {
            if let Some(dim) = val
                && (dim == 0 || dim > MAX_EDIT_DIMENSION)
            {
                return Err(McpError::invalid_params(
                    format!("{name} must be between 1 and {MAX_EDIT_DIMENSION}"),
                    None,
                ));
            }
        }
        validate_max_dimension(params.max_dimension)?;
        let ipc_params = serde_to_ipc(&serde_json::to_value(&params).unwrap_or_else(|_| json!({})));
        match self
            .call_ipc("resize_image", ipc_params, Duration::from_secs(DEFAULT_OPERATION_TIMEOUT_SECS), &context)
            .await
        {
            Ok(val) => Ok(image_or_metadata_result(&val)),
            Err(err) => Ok(ipc_error_result(&err)),
        }
    }

    #[tool(
        name = "annotate_image",
        description = "Draw Kadro annotations (arrows, lines, rectangles, ovals, pen, highlighter, text, numbered counters, spotlight, magnifier) on an image. Produces a new session image_id.",
        annotations(read_only_hint = false, destructive_hint = false, open_world_hint = false)
    )]
    pub async fn annotate_image(
        &self,
        Parameters(params): Parameters<AnnotateImageParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        validate_image_id(&params.image_id)?;
        if params.annotations.is_empty() || params.annotations.len() > MAX_ANNOTATIONS_PER_CALL {
            return Err(McpError::invalid_params(
                format!("annotations must contain between 1 and {MAX_ANNOTATIONS_PER_CALL} items"),
                None,
            ));
        }
        validate_max_dimension(params.max_dimension)?;
        let ipc_params = serde_to_ipc(&serde_json::to_value(&params).unwrap_or_else(|_| json!({})));
        match self
            .call_ipc("annotate_image", ipc_params, Duration::from_secs(DEFAULT_OPERATION_TIMEOUT_SECS), &context)
            .await
        {
            Ok(val) => Ok(image_or_metadata_result(&val)),
            Err(err) => Ok(ipc_error_result(&err)),
        }
    }

    #[tool(
        name = "redact_image",
        description = "Redact one or more rectangular regions on an image using solid fill (default, irreversible), pixelation, or Gaussian blur. Produces a new session image_id.",
        annotations(read_only_hint = false, destructive_hint = false, open_world_hint = false)
    )]
    pub async fn redact_image(
        &self,
        Parameters(params): Parameters<RedactImageParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        validate_image_id(&params.image_id)?;
        if params.regions.is_empty() || params.regions.len() > MAX_ANNOTATIONS_PER_CALL {
            return Err(McpError::invalid_params(
                format!("regions must contain between 1 and {MAX_ANNOTATIONS_PER_CALL} items"),
                None,
            ));
        }
        for region in &params.regions {
            if !region.x.is_finite()
                || !region.y.is_finite()
                || !region.width.is_finite()
                || !region.height.is_finite()
                || region.width < 1.0
                || region.height < 1.0
            {
                return Err(McpError::invalid_params(
                    "every redaction region requires finite coordinates and width/height >= 1",
                    None,
                ));
            }
        }
        validate_max_dimension(params.max_dimension)?;
        let ipc_params = serde_to_ipc(&serde_json::to_value(&params).unwrap_or_else(|_| json!({})));
        match self
            .call_ipc("redact_image", ipc_params, Duration::from_secs(DEFAULT_OPERATION_TIMEOUT_SECS), &context)
            .await
        {
            Ok(val) => Ok(image_or_metadata_result(&val)),
            Err(err) => Ok(ipc_error_result(&err)),
        }
    }

    #[tool(
        name = "save_image",
        description = "Export an image identified by image_id to PNG, JPEG, HEIC, or Auto format inside Kadro's configured screenshots folder. Never writes outside the screenshots folder or through symlinks.",
        annotations(read_only_hint = false, destructive_hint = false, open_world_hint = false)
    )]
    pub async fn save_image(
        &self,
        Parameters(params): Parameters<SaveImageParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        validate_image_id(&params.image_id)?;
        if let Some(filename) = &params.filename {
            security::validate_plain_filename(filename).map_err(|msg| McpError::invalid_params(msg, None))?;
        }
        let ipc_params = serde_to_ipc(&serde_json::to_value(&params).unwrap_or_else(|_| json!({})));
        match self
            .call_ipc("save_image", ipc_params, Duration::from_secs(DEFAULT_OPERATION_TIMEOUT_SECS), &context)
            .await
        {
            Ok(val) => Ok(CallToolResult::structured(ipc_to_serde(&val))),
            Err(err) => Ok(ipc_error_result(&err)),
        }
    }

    #[tool(
        name = "upload_image",
        description = "Upload an image identified by image_id to Kadro's configured S3-compatible storage. Always prompts the user in Kadro for explicit confirmation before uploading and never exposes Keychain credentials.",
        annotations(read_only_hint = false, destructive_hint = false, open_world_hint = true)
    )]
    pub async fn upload_image(
        &self,
        Parameters(params): Parameters<UploadImageParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        validate_image_id(&params.image_id)?;
        let timeout = resolve_timeout(params.timeout_seconds, DEFAULT_OPERATION_TIMEOUT_SECS)?;
        let ipc_params = serde_to_ipc(&serde_json::to_value(&params).unwrap_or_else(|_| json!({})));
        match self.call_ipc("upload_image", ipc_params, timeout, &context).await {
            Ok(val) => Ok(CallToolResult::structured(ipc_to_serde(&val))),
            Err(err) => Ok(ipc_error_result(&err)),
        }
    }
}

#[tool_handler]
impl ServerHandler for KadroMcpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("kadro-mcp", env!("CARGO_PKG_VERSION")))
            .with_instructions(
                "Local MCP adapter for Kadro on macOS. Requires Kadro.app to be running with MCP integration enabled in Settings -> General -> Advanced. All image operations reference opaque image_id handles returned by capture, edit, or search_library tools rather than arbitrary filesystem paths.",
            )
    }

    async fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, McpError> {
        self.ipc.set_client_identity(request.client_info.name.clone(), request.client_info.version.clone()).await;
        context.peer.set_peer_info(request.clone());
        self.negotiate_initialize(&request)
    }
}

pub(crate) fn validate_image_id(image_id: &str) -> Result<(), McpError> {
    let trimmed = image_id.trim();
    if trimmed.starts_with("img_") || trimmed.starts_with("lib_") {
        Ok(())
    } else {
        Err(McpError::invalid_params(
            "image_id must be an opaque handle returned by Kadro ('img_...' or 'lib_...')",
            None,
        ))
    }
}

pub(crate) fn validate_max_dimension(max_dimension: Option<u32>) -> Result<(), McpError> {
    if let Some(dim) = max_dimension
        && !(64..=MAX_TRANSPORT_IMAGE_DIMENSION).contains(&dim)
    {
        return Err(McpError::invalid_params(
            format!(
                "max_dimension must be between 64 and {MAX_TRANSPORT_IMAGE_DIMENSION} (default {DEFAULT_MAX_IMAGE_DIMENSION})"
            ),
            None,
        ));
    }
    Ok(())
}

pub(crate) fn resolve_timeout(requested: Option<u64>, default_secs: u64) -> Result<Duration, McpError> {
    let secs = requested.unwrap_or(default_secs);
    if !(MIN_TIMEOUT_SECS..=MAX_TIMEOUT_SECS).contains(&secs) {
        return Err(McpError::invalid_params(
            format!("timeout_seconds must be between {MIN_TIMEOUT_SECS} and {MAX_TIMEOUT_SECS}"),
            None,
        ));
    }
    Ok(Duration::from_secs(secs))
}

/// Splits an IPC response carrying optional `image_base64` / `image_mime_type` into
/// standard MCP text metadata plus MCP Image Content without repeating raw base64 in the JSON block.
pub fn image_or_metadata_result(value: &JsonValue) -> CallToolResult {
    let serde_val = ipc_to_serde(value);
    let mut image_payload: Option<(String, String)> = None;
    let metadata = match serde_val {
        Value::Object(mut map) => {
            let b64 = map.remove("image_base64").and_then(|v| v.as_str().map(str::to_string));
            let mime = map.remove("image_mime_type").and_then(|v| v.as_str().map(str::to_string));
            if let (Some(data), Some(mime_type)) = (b64, mime) {
                image_payload = Some((data, mime_type));
            }
            Value::Object(map)
        }
        other => other,
    };

    let mut blocks = vec![ContentBlock::text(metadata.to_string())];
    if let Some((data, mime_type)) = image_payload {
        blocks.push(ContentBlock::image(data, mime_type));
    }
    let mut result = CallToolResult::success(blocks);
    if let Value::Object(map) = metadata {
        result.structured_content = Some(Value::Object(map));
    }
    result
}

pub(crate) fn ipc_error_result(err: &IpcError) -> CallToolResult {
    let mut map = Map::new();
    map.insert("error_code".into(), Value::String(err.code.clone()));
    map.insert("message".into(), Value::String(err.message.clone()));
    CallToolResult::structured_error(Value::Object(map))
}
