//! Implementation of MCP tool operations on top of Kadro's capture, OCR, library,
//! document rendering, export and upload modules.

use std::collections::HashMap;
use std::ffi::c_void;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use objc2_core_foundation::CFRetained;
use objc2_core_graphics::{CGImage, CGWindowID};
use objc2_foundation::{NSDate, NSDateFormatter, ns_string};

use kadro_ipc::base64;
use kadro_ipc::json::JsonValue;
use kadro_ipc::protocol::{
    DEFAULT_MAX_IMAGE_DIMENSION, DEFAULT_SEARCH_RESULTS, IpcError, MAX_ANNOTATIONS_PER_CALL, MAX_EDIT_DIMENSION,
    MAX_IMAGE_FILE_BYTES, MAX_SEARCH_RESULTS, MAX_TEXT_EXCERPT_CHARS, MAX_TRANSPORT_IMAGE_BYTES,
    MAX_TRANSPORT_IMAGE_DIMENSION, Request, Response, error_code,
};
use kadro_ipc::security;

use crate::annotation::{Annotation, Color, Point, SOLID_PIXELATE, Size, Tool};
use crate::capture;
use crate::document::{self, Doc, PixelRect, State};
use crate::library;
use crate::mcp::{ClientSession, LibraryAccessDecision, McpServer};
use crate::output;
use crate::recognize;
use crate::settings::{self, Choice, Format, LinkKind, Settings};
use crate::sigv4;

/// Maximum session images kept on disk per client session.
const MAX_SESSION_IMAGES: usize = 64;

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    fn SecRandomCopyBytes(rnd: *const c_void, count: usize, bytes: *mut u8) -> i32;
}

/// Capture request dispatched from MCP to Kadro's capture pipeline.
#[derive(Clone, Debug)]
pub enum CaptureRequest {
    Region,
    Screen { display_index: Option<usize> },
    WindowInteractive,
    WindowById { window_id: CGWindowID },
    Scrolling,
    Repeat,
}

impl CaptureRequest {
    pub fn timeout(&self) -> Duration {
        match self {
            CaptureRequest::Region | CaptureRequest::WindowInteractive | CaptureRequest::Scrolling => {
                Duration::from_secs(120)
            }
            CaptureRequest::Screen { .. } | CaptureRequest::WindowById { .. } | CaptureRequest::Repeat => {
                Duration::from_secs(60)
            }
        }
    }
}

/// Metadata for one image stored in a client's private session directory.
#[derive(Clone, Debug)]
pub struct StoredImage {
    pub id: String,
    pub path: PathBuf,
    pub width: usize,
    pub height: usize,
    pub scale: f64,
    pub order: u64,
}

/// Per-session private image store backed by a `0o700` temporary directory.
pub struct SessionStore {
    dir: PathBuf,
    entries: Mutex<HashMap<String, StoredImage>>,
    next_order: Mutex<u64>,
}

impl SessionStore {
    pub fn new(dir: PathBuf) -> std::io::Result<Self> {
        security::ensure_private_dir(&dir)?;
        Ok(SessionStore { dir, entries: Mutex::new(HashMap::new()), next_order: Mutex::new(1) })
    }

    /// Writes `image` into the session's private directory and returns its opaque handle.
    pub fn insert_image(&self, image: &CGImage, scale: f64) -> Result<StoredImage, IpcError> {
        let png = output::encode_png(image, scale)
            .ok_or_else(|| IpcError::new(error_code::INTERNAL_ERROR, "Failed to encode image as PNG"))?;
        let id = format!("img_{}", random_hex(8));
        let path = self.dir.join(format!("{id}.png"));
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&path).map_err(|err| {
            IpcError::new(error_code::INTERNAL_ERROR, format!("Failed to store session image: {err}"))
        })?;
        file.write_all(&png).map_err(|err| {
            IpcError::new(error_code::INTERNAL_ERROR, format!("Failed to write session image: {err}"))
        })?;
        let width = CGImage::width(Some(image));
        let height = CGImage::height(Some(image));
        let order = {
            let mut counter = self.next_order.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let value = *counter;
            *counter += 1;
            value
        };
        let stored = StoredImage { id: id.clone(), path, width, height, scale, order };
        let mut map = self.entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if map.len() >= MAX_SESSION_IMAGES
            && let Some((oldest_id, oldest_path)) =
                map.values().min_by_key(|e| e.order).map(|e| (e.id.clone(), e.path.clone()))
        {
            map.remove(&oldest_id);
            let _ = std::fs::remove_file(oldest_path);
        }
        map.insert(id, stored.clone());
        Ok(stored)
    }

    pub fn get(&self, id: &str) -> Option<StoredImage> {
        self.entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(id).cloned()
    }

    pub fn clear(&self) {
        let paths: Vec<PathBuf> = {
            let mut map = self.entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            map.drain().map(|(_, entry)| entry.path).collect()
        };
        for path in paths {
            let _ = std::fs::remove_file(path);
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Drop for SessionStore {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Resolved image source from either the current session store or the screenshot library.
pub struct ResolvedImage {
    pub id: String,
    pub path: PathBuf,
    pub bytes: Vec<u8>,
    pub from_library: bool,
    pub modified: Option<u64>,
}

/// Dispatches an authorized IPC request to the matching Kadro operation.
pub fn dispatch(server: &McpServer, session: &ClientSession, req: &Request, cancel: &AtomicBool) -> Response {
    let result = match req.method.as_str() {
        "get_status" => op_get_status(server, session),
        "capture_region" => op_capture(server, session, CaptureRequest::Region, &req.params, cancel),
        "capture_screen" => op_capture_screen(server, session, &req.params, cancel),
        "capture_window" => op_capture_window(server, session, &req.params, cancel),
        "capture_scrolling" => op_capture(server, session, CaptureRequest::Scrolling, &req.params, cancel),
        "capture_repeat" => op_capture_repeat(server, session, &req.params, cancel),
        "recognize_text" => op_recognize_text(server, session, &req.params, cancel),
        "recognize_codes" => op_recognize_codes(server, session, &req.params, cancel),
        "get_image_info" => op_get_image_info(server, session, &req.params, cancel),
        "search_library" => op_search_library(server, session, &req.params, cancel),
        "get_screenshot" => op_get_screenshot(server, session, &req.params, cancel),
        "crop_image" => op_crop_image(server, session, &req.params, cancel),
        "resize_image" => op_resize_image(server, session, &req.params, cancel),
        "annotate_image" => op_annotate_image(server, session, &req.params, cancel),
        "redact_image" => op_redact_image(server, session, &req.params, cancel),
        "save_image" => op_save_image(server, session, &req.params, cancel),
        "upload_image" => op_upload_image(server, session, &req.params, cancel),
        other => Err(IpcError::new(error_code::INVALID_PARAMS, format!("Unknown IPC method '{other}'"))),
    };
    match result {
        Ok(value) => Response::ok(req.id, value),
        Err(err) => Response::err(req.id, err.code, err.message),
    }
}

/// Stable opaque library identifier derived from the canonical file path.
pub fn library_id_for_path(path: &Path) -> String {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let digest = sigv4::hex(&sigv4::sha256(canonical.to_string_lossy().as_bytes()));
    format!("lib_{}", &digest[..16])
}

fn op_get_status(server: &McpServer, session: &ClientSession) -> Result<JsonValue, IpcError> {
    let delegate = server.delegate();
    let status = server.status();
    Ok(JsonValue::object(vec![
        ("kadro_running", JsonValue::Bool(true)),
        ("kadro_version", JsonValue::from(env!("CARGO_PKG_VERSION"))),
        ("mcp_enabled", JsonValue::Bool(status.running)),
        ("authorized", JsonValue::Bool(session.authorized.load(Ordering::SeqCst))),
        ("session_id", JsonValue::from(session.id)),
        ("connected_clients", JsonValue::from(status.connected_clients.len())),
        (
            "permissions",
            JsonValue::object(vec![
                ("screen_recording", JsonValue::Bool(delegate.screen_recording_granted())),
                ("accessibility", JsonValue::Bool(delegate.accessibility_granted())),
            ]),
        ),
        (
            "capabilities",
            JsonValue::object(vec![
                ("library_enabled", JsonValue::Bool(delegate.library_enabled())),
                ("upload_enabled", JsonValue::Bool(delegate.upload_enabled())),
                ("upload_configured", JsonValue::Bool(delegate.upload_storage().is_configured())),
                ("has_last_region", JsonValue::Bool(delegate.has_last_area())),
            ]),
        ),
    ]))
}

fn op_capture_screen(
    server: &McpServer,
    session: &ClientSession,
    params: &JsonValue,
    cancel: &AtomicBool,
) -> Result<JsonValue, IpcError> {
    let display_index = params.get_u64("display_index").map(|n| n as usize);
    let description = match display_index {
        Some(idx) => format!("Capture full screen on display #{idx}"),
        None => "Capture the full screen under the cursor".into(),
    };
    if !server.delegate().confirm_silent_capture(&session.client_name(), &description, cancel) {
        return Err(IpcError::new(error_code::USER_CANCELLED, "User denied full-screen capture"));
    }
    op_capture(server, session, CaptureRequest::Screen { display_index }, params, cancel)
}

fn op_capture_window(
    server: &McpServer,
    session: &ClientSession,
    params: &JsonValue,
    cancel: &AtomicBool,
) -> Result<JsonValue, IpcError> {
    let mode = params.get_str("mode").unwrap_or("interactive");
    match mode {
        "interactive" => op_capture(server, session, CaptureRequest::WindowInteractive, params, cancel),
        "active" => {
            // Capture the active target window BEFORE any modal alert brings Kadro to the front.
            let Some((window_id, app_name)) = capture::active_window_target() else {
                return Err(IpcError::new(error_code::NOT_FOUND, "No active window is available to capture"));
            };
            let description = if app_name.is_empty() {
                "Capture the currently active window".into()
            } else {
                format!("Capture the active window of \"{app_name}\"")
            };
            if !server.delegate().confirm_silent_capture(&session.client_name(), &description, cancel) {
                return Err(IpcError::new(error_code::USER_CANCELLED, "User denied active-window capture"));
            }
            op_capture(server, session, CaptureRequest::WindowById { window_id }, params, cancel)
        }
        other => Err(IpcError::new(
            error_code::INVALID_PARAMS,
            format!("mode must be 'interactive' or 'active', got '{other}'"),
        )),
    }
}

fn op_capture_repeat(
    server: &McpServer,
    session: &ClientSession,
    params: &JsonValue,
    cancel: &AtomicBool,
) -> Result<JsonValue, IpcError> {
    if !server.delegate().has_last_area() {
        return Err(IpcError::new(
            error_code::NOT_FOUND,
            "No previous region is available to repeat. Capture a region first.",
        ));
    }
    if !server.delegate().confirm_silent_capture(
        &session.client_name(),
        "Capture the last selected screen region again",
        cancel,
    ) {
        return Err(IpcError::new(error_code::USER_CANCELLED, "User denied repeat region capture"));
    }
    op_capture(server, session, CaptureRequest::Repeat, params, cancel)
}

fn op_capture(
    server: &McpServer,
    session: &ClientSession,
    request: CaptureRequest,
    params: &JsonValue,
    cancel: &AtomicBool,
) -> Result<JsonValue, IpcError> {
    let include_image = params.get_bool("include_image").unwrap_or(true);
    let save_to_library = params.get_bool("save").unwrap_or(false);
    let max_dimension = parse_max_dimension(params)?;

    let frame = server.delegate().run_capture(request, cancel)?;
    let saved_path = if save_to_library {
        let dir = server.delegate().screenshots_dir();
        output::save(&dir, &frame.image, frame.scale, Some(&frame.shot), None)
            .map_err(|err| IpcError::new(error_code::INTERNAL_ERROR, format!("Failed to save capture: {err}")))
            .map(Some)?
    } else {
        None
    };

    let stored = session.store.insert_image(&frame.image, frame.scale)?;
    let mut fields = vec![
        ("image_id", JsonValue::from(stored.id.as_str())),
        ("width", JsonValue::from(stored.width)),
        ("height", JsonValue::from(stored.height)),
        ("scale", JsonValue::from(stored.scale)),
        ("format", JsonValue::from("png")),
        ("capture_mode", JsonValue::from(frame.shot.kind.title().to_lowercase())),
    ];
    if !frame.shot.app.is_empty() {
        fields.push(("app", JsonValue::from(frame.shot.app.as_str())));
    }
    if let Some(path) = &saved_path {
        fields.push(("saved_path", JsonValue::from(path.to_string_lossy().as_ref())));
    }
    if include_image {
        let transport = encode_transport_image(&frame.image, frame.scale, max_dimension)?;
        append_transport_fields(&mut fields, transport);
    }
    Ok(JsonValue::object(fields))
}

fn op_recognize_text(
    server: &McpServer,
    session: &ClientSession,
    params: &JsonValue,
    cancel: &AtomicBool,
) -> Result<JsonValue, IpcError> {
    let image_id = require_image_id(params)?;
    let resolved = resolve_image(server, session, image_id, "read a library screenshot for OCR", cancel)?;
    let language = params.get_str("language").map(str::trim).filter(|s| !s.is_empty());
    let single_line = params.get_bool("single_line").unwrap_or_else(|| Settings::load().single_line);

    let found = recognize_resolved(&resolved, language)?;
    let text = recognize::join(&found.lines, single_line);
    Ok(JsonValue::object(vec![
        ("image_id", JsonValue::from(resolved.id.as_str())),
        ("text", JsonValue::from(text)),
        ("lines", JsonValue::Array(found.lines.into_iter().map(JsonValue::from).collect())),
        ("single_line", JsonValue::Bool(single_line)),
        ("language", language.map_or(JsonValue::Null, JsonValue::from)),
    ]))
}

fn op_recognize_codes(
    server: &McpServer,
    session: &ClientSession,
    params: &JsonValue,
    cancel: &AtomicBool,
) -> Result<JsonValue, IpcError> {
    let image_id = require_image_id(params)?;
    let resolved = resolve_image(server, session, image_id, "read a library screenshot for code recognition", cancel)?;
    let found = recognize_resolved(&resolved, None)?;
    let items: Vec<JsonValue> = found
        .codes
        .into_iter()
        .map(|payload| {
            let is_url = recognize::link(&payload).is_some();
            JsonValue::object(vec![("payload", JsonValue::from(payload)), ("is_url", JsonValue::Bool(is_url))])
        })
        .collect();
    Ok(JsonValue::object(vec![
        ("image_id", JsonValue::from(resolved.id.as_str())),
        ("count", JsonValue::from(items.len())),
        ("codes", JsonValue::Array(items)),
    ]))
}

fn op_get_image_info(
    server: &McpServer,
    session: &ClientSession,
    params: &JsonValue,
    cancel: &AtomicBool,
) -> Result<JsonValue, IpcError> {
    let image_id = require_image_id(params)?;
    let resolved = resolve_image(server, session, image_id, "inspect a library screenshot", cancel)?;
    let info = output::inspect_image(&resolved.bytes)
        .ok_or_else(|| IpcError::new(error_code::INVALID_PARAMS, "Failed to decode image metadata"))?;

    let mut fields = vec![
        ("image_id", JsonValue::from(resolved.id.as_str())),
        ("width", JsonValue::from(info.width)),
        ("height", JsonValue::from(info.height)),
        ("scale", JsonValue::from(info.scale)),
        ("has_alpha", JsonValue::Bool(info.has_alpha)),
        ("byte_size", JsonValue::from(info.byte_size)),
        ("source", JsonValue::from(if resolved.from_library { "library" } else { "session" })),
    ];
    if let Some(format) = info.format {
        fields.push(("format", JsonValue::from(format)));
    }
    if let Some(uti) = info.uti {
        fields.push(("uti", JsonValue::from(uti)));
    }
    if let Some(dpi_x) = info.dpi_x {
        fields.push(("dpi_x", JsonValue::from(dpi_x)));
    }
    if let Some(dpi_y) = info.dpi_y {
        fields.push(("dpi_y", JsonValue::from(dpi_y)));
    }
    if let Some(color_model) = info.color_model {
        fields.push(("color_model", JsonValue::from(color_model)));
    }
    if resolved.from_library {
        fields.push(("path", JsonValue::from(resolved.path.to_string_lossy().as_ref())));
    }
    if let Some(modified) = resolved.modified {
        fields.push(("modified_unix", JsonValue::from(modified)));
        fields.push(("modified_date", JsonValue::from(format_date(modified))));
    }
    Ok(JsonValue::object(fields))
}

fn op_search_library(
    server: &McpServer,
    session: &ClientSession,
    params: &JsonValue,
    cancel: &AtomicBool,
) -> Result<JsonValue, IpcError> {
    if !server.delegate().library_enabled() {
        return Err(IpcError::new(
            error_code::NOT_FOUND,
            "Screenshot library is disabled in Kadro Settings -> Saving.",
        ));
    }
    let query = params.get_str("query").unwrap_or("").trim();
    let date_from = params.get_str("date_from").map(str::trim).filter(|s| !s.is_empty());
    let date_to = params.get_str("date_to").map(str::trim).filter(|s| !s.is_empty());
    if let Some(d) = date_from
        && !is_iso_date(d)
    {
        return Err(IpcError::new(error_code::INVALID_PARAMS, "date_from must use YYYY-MM-DD format"));
    }
    if let Some(d) = date_to
        && !is_iso_date(d)
    {
        return Err(IpcError::new(error_code::INVALID_PARAMS, "date_to must use YYYY-MM-DD format"));
    }
    let limit =
        params.get_u64("limit").map(|n| n as usize).unwrap_or(DEFAULT_SEARCH_RESULTS).clamp(1, MAX_SEARCH_RESULTS);
    let offset = params.get_u64("offset").map_or(0, |n| n as usize);

    ensure_library_access(server, session, "search screenshots and recognized text in the library", cancel)?;

    let allowed_root = server.delegate().screenshots_dir();
    let canonical_root = allowed_root.canonicalize().ok();
    let entries = server.delegate().library_entries();
    let matched: Vec<(library::Entry, String)> = entries
        .into_iter()
        .filter(|entry| {
            // Skip any entry outside Kadro's configured screenshots directory.
            if let Some(root) = &canonical_root {
                let Ok(canonical) = entry.path.canonicalize() else { return false };
                if !canonical.starts_with(root) {
                    return false;
                }
            }
            true
        })
        .filter_map(|entry| {
            let date = format_date(entry.modified);
            if let Some(from) = date_from
                && date.as_str() < from
            {
                return None;
            }
            if let Some(to) = date_to
                && date.as_str() > to
            {
                return None;
            }
            entry.matches(query, &date).then_some((entry, date))
        })
        .collect();

    let total = matched.len();
    let results: Vec<JsonValue> = matched
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|(entry, date)| {
            let id = library_id_for_path(&entry.path);
            let excerpt = truncate_chars(&entry.text, MAX_TEXT_EXCERPT_CHARS);
            JsonValue::object(vec![
                ("id", JsonValue::from(id)),
                ("name", JsonValue::from(entry.name())),
                ("path", JsonValue::from(entry.path.to_string_lossy().as_ref())),
                ("modified_unix", JsonValue::from(entry.modified)),
                ("modified_date", JsonValue::from(date)),
                ("recognized", JsonValue::Bool(entry.recognized)),
                ("text_excerpt", JsonValue::from(excerpt)),
            ])
        })
        .collect();

    Ok(JsonValue::object(vec![
        ("total", JsonValue::from(total)),
        ("offset", JsonValue::from(offset)),
        ("limit", JsonValue::from(limit)),
        ("count", JsonValue::from(results.len())),
        ("items", JsonValue::Array(results)),
    ]))
}

fn op_get_screenshot(
    server: &McpServer,
    session: &ClientSession,
    params: &JsonValue,
    cancel: &AtomicBool,
) -> Result<JsonValue, IpcError> {
    let id = params
        .get_str("id")
        .or_else(|| params.get_str("image_id"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| IpcError::new(error_code::INVALID_PARAMS, "id is required"))?;
    if !id.starts_with("lib_") {
        return Err(IpcError::new(
            error_code::INVALID_PARAMS,
            "id must be a library screenshot identifier returned by search_library",
        ));
    }
    let include_image = params.get_bool("include_image").unwrap_or(true);
    let max_dimension = parse_max_dimension(params)?;

    let resolved = resolve_image(server, session, id, "retrieve a screenshot from the library", cancel)?;
    let (image, scale) = output::decode(&resolved.bytes)
        .ok_or_else(|| IpcError::new(error_code::INTERNAL_ERROR, "Failed to decode library screenshot"))?;
    let info = output::inspect_image(&resolved.bytes);
    let mut fields = vec![
        ("id", JsonValue::from(resolved.id.as_str())),
        ("image_id", JsonValue::from(resolved.id.as_str())),
        ("path", JsonValue::from(resolved.path.to_string_lossy().as_ref())),
        ("width", JsonValue::from(CGImage::width(Some(&image)))),
        ("height", JsonValue::from(CGImage::height(Some(&image)))),
        ("scale", JsonValue::from(scale)),
    ];
    if let Some(format) = info.as_ref().and_then(|i| i.format.as_deref()) {
        fields.push(("format", JsonValue::from(format)));
    }
    if let Some(modified) = resolved.modified {
        fields.push(("modified_unix", JsonValue::from(modified)));
        fields.push(("modified_date", JsonValue::from(format_date(modified))));
    }
    if include_image {
        let transport = encode_transport_image(&image, scale, max_dimension)?;
        append_transport_fields(&mut fields, transport);
    }
    Ok(JsonValue::object(fields))
}

fn op_crop_image(
    server: &McpServer,
    session: &ClientSession,
    params: &JsonValue,
    cancel: &AtomicBool,
) -> Result<JsonValue, IpcError> {
    let image_id = require_image_id(params)?;
    let x = require_finite_f64(params, "x")?;
    let y = require_finite_f64(params, "y")?;
    let width = require_finite_f64(params, "width")?;
    let height = require_finite_f64(params, "height")?;
    if x < 0.0 || y < 0.0 || width < 1.0 || height < 1.0 {
        return Err(IpcError::new(
            error_code::INVALID_PARAMS,
            "x and y must be >= 0 and width and height must be >= 1 pixel",
        ));
    }
    let include_image = params.get_bool("include_image").unwrap_or(true);
    let max_dimension = parse_max_dimension(params)?;

    let resolved = resolve_image(server, session, image_id, "crop a library screenshot", cancel)?;
    let (image, scale) = decode_resolved(&resolved)?;
    let (orig_w, orig_h) = (CGImage::width(Some(&image)) as f64, CGImage::height(Some(&image)) as f64);
    if x >= orig_w || y >= orig_h {
        return Err(IpcError::new(
            error_code::INVALID_PARAMS,
            format!("crop origin ({x}, {y}) is outside image bounds ({orig_w}x{orig_h})"),
        ));
    }
    let state = State::original(orig_w, orig_h).cropped(PixelRect::new(x, y, width, height));
    let doc = Doc { state, annotations: Vec::new(), base: 0, backdrop: None };
    let cropped = document::render(std::slice::from_ref(&image), &doc, None, scale)
        .ok_or_else(|| IpcError::new(error_code::INTERNAL_ERROR, "Failed to crop image"))?;
    store_and_format_edit(session, &cropped, scale, include_image, max_dimension)
}

fn op_resize_image(
    server: &McpServer,
    session: &ClientSession,
    params: &JsonValue,
    cancel: &AtomicBool,
) -> Result<JsonValue, IpcError> {
    let image_id = require_image_id(params)?;
    let req_width = parse_optional_edit_dim(params, "width")?;
    let req_height = parse_optional_edit_dim(params, "height")?;
    let keep_aspect = params.get_bool("keep_aspect_ratio").unwrap_or(true);
    if req_width.is_none() && req_height.is_none() {
        return Err(IpcError::new(error_code::INVALID_PARAMS, "at least one of width or height is required"));
    }
    if !keep_aspect && (req_width.is_none() || req_height.is_none()) {
        return Err(IpcError::new(
            error_code::INVALID_PARAMS,
            "both width and height are required when keep_aspect_ratio is false",
        ));
    }
    let include_image = params.get_bool("include_image").unwrap_or(true);
    let max_dimension = parse_max_dimension(params)?;

    let resolved = resolve_image(server, session, image_id, "resize a library screenshot", cancel)?;
    let (image, scale) = decode_resolved(&resolved)?;
    let (orig_w, orig_h) = (CGImage::width(Some(&image)) as f64, CGImage::height(Some(&image)) as f64);
    let state = compute_resize_state(orig_w, orig_h, req_width, req_height, keep_aspect)?;
    let doc = Doc { state, annotations: Vec::new(), base: 0, backdrop: None };
    let resized = document::render(std::slice::from_ref(&image), &doc, None, scale)
        .ok_or_else(|| IpcError::new(error_code::INTERNAL_ERROR, "Failed to resize image"))?;
    store_and_format_edit(session, &resized, scale, include_image, max_dimension)
}

fn op_annotate_image(
    server: &McpServer,
    session: &ClientSession,
    params: &JsonValue,
    cancel: &AtomicBool,
) -> Result<JsonValue, IpcError> {
    let image_id = require_image_id(params)?;
    let specs = params
        .get("annotations")
        .and_then(JsonValue::as_array)
        .filter(|items| !items.is_empty())
        .ok_or_else(|| IpcError::new(error_code::INVALID_PARAMS, "annotations must be a non-empty array"))?;
    if specs.len() > MAX_ANNOTATIONS_PER_CALL {
        return Err(IpcError::new(
            error_code::INVALID_PARAMS,
            format!("annotations supports at most {MAX_ANNOTATIONS_PER_CALL} items per call"),
        ));
    }
    let annotations: Vec<Annotation> = specs.iter().map(parse_annotation).collect::<Result<_, _>>()?;
    let include_image = params.get_bool("include_image").unwrap_or(true);
    let max_dimension = parse_max_dimension(params)?;

    let resolved = resolve_image(server, session, image_id, "annotate a library screenshot", cancel)?;
    let (image, scale) = decode_resolved(&resolved)?;
    let (orig_w, orig_h) = (CGImage::width(Some(&image)) as f64, CGImage::height(Some(&image)) as f64);
    let doc = Doc { state: State::original(orig_w, orig_h), annotations, base: 0, backdrop: None };
    let rendered = render_with_paint(server, image, doc, scale)?;
    store_and_format_edit(session, &rendered, scale, include_image, max_dimension)
}

fn op_redact_image(
    server: &McpServer,
    session: &ClientSession,
    params: &JsonValue,
    cancel: &AtomicBool,
) -> Result<JsonValue, IpcError> {
    let image_id = require_image_id(params)?;
    let regions = params
        .get("regions")
        .and_then(JsonValue::as_array)
        .filter(|items| !items.is_empty())
        .ok_or_else(|| IpcError::new(error_code::INVALID_PARAMS, "regions must be a non-empty array"))?;
    if regions.len() > MAX_ANNOTATIONS_PER_CALL {
        return Err(IpcError::new(
            error_code::INVALID_PARAMS,
            format!("regions supports at most {MAX_ANNOTATIONS_PER_CALL} items per call"),
        ));
    }
    let mode = params.get_str("mode").unwrap_or("solid");
    let strength = params.get_str("strength").unwrap_or("strong");
    let strength_idx = match strength {
        "light" => 0,
        "medium" => 1,
        "strong" => 2,
        other => {
            return Err(IpcError::new(
                error_code::INVALID_PARAMS,
                format!("strength must be 'light', 'medium' or 'strong', got '{other}'"),
            ));
        }
    };
    let (tool, style) = match mode {
        // Solid pixelate fills each region with a single flat color so redacted text cannot be recovered.
        "solid" => (Tool::Pixelate, SOLID_PIXELATE),
        "pixelate" => (Tool::Pixelate, strength_idx),
        "blur" => (Tool::Blur, strength_idx),
        other => {
            return Err(IpcError::new(
                error_code::INVALID_PARAMS,
                format!("mode must be 'solid', 'pixelate' or 'blur', got '{other}'"),
            ));
        }
    };

    let mut annotations = Vec::with_capacity(regions.len());
    for region in regions {
        let x = require_finite_f64(region, "x")?;
        let y = require_finite_f64(region, "y")?;
        let w = require_finite_f64(region, "width")?;
        let h = require_finite_f64(region, "height")?;
        if w < 1.0 || h < 1.0 {
            return Err(IpcError::new(
                error_code::INVALID_PARAMS,
                "each redaction region must have width and height >= 1",
            ));
        }
        let mut mark = Annotation::new(tool, Point::new(x, y), Color::RED, Size::Medium, style);
        mark.points[1] = Point::new(x + w, y + h);
        annotations.push(mark);
    }

    let include_image = params.get_bool("include_image").unwrap_or(true);
    let max_dimension = parse_max_dimension(params)?;

    let resolved = resolve_image(server, session, image_id, "redact a library screenshot", cancel)?;
    let (image, scale) = decode_resolved(&resolved)?;
    let (orig_w, orig_h) = (CGImage::width(Some(&image)) as f64, CGImage::height(Some(&image)) as f64);
    let doc = Doc { state: State::original(orig_w, orig_h), annotations, base: 0, backdrop: None };
    let rendered = render_with_paint(server, image, doc, scale)?;
    store_and_format_edit(session, &rendered, scale, include_image, max_dimension)
}

fn op_save_image(
    server: &McpServer,
    session: &ClientSession,
    params: &JsonValue,
    cancel: &AtomicBool,
) -> Result<JsonValue, IpcError> {
    let image_id = require_image_id(params)?;
    let settings = Settings::load();
    let requested_format = match params.get_str("format") {
        Some(key) => Format::from_key(&key.to_ascii_lowercase()).ok_or_else(|| {
            IpcError::new(error_code::INVALID_PARAMS, "format must be one of 'png', 'jpeg', 'heic', 'auto'")
        })?,
        None => settings.format,
    };
    let stem = match params.get_str("filename") {
        Some(raw) => {
            security::validate_plain_filename(raw).map_err(|msg| IpcError::new(error_code::INVALID_PARAMS, msg))?
        }
        None => output::templated_file_name(&settings.file_name_template, None),
    };
    let downscale_retina = params.get_bool("downscale_retina").unwrap_or(settings.downscale_retina);
    let add_to_library = params.get_bool("add_to_library").unwrap_or(server.delegate().library_enabled());

    let resolved = resolve_image(server, session, image_id, "export a library screenshot", cancel)?;
    let (image, scale) = decode_resolved(&resolved)?;
    let (export_image, export_scale) = maybe_downscale(&image, scale, downscale_retina);
    let concrete_format = output::resolve_format(&export_image, requested_format);
    let bytes = output::encode_with_quality(&export_image, concrete_format, export_scale, 0.9)
        .ok_or_else(|| IpcError::new(error_code::INTERNAL_ERROR, "Failed to encode image"))?;

    let target_dir = server.delegate().screenshots_dir();
    let (saved_path, mut file) = security::create_unique_confined(&target_dir, &stem, concrete_format.extension())
        .map_err(|err| {
            IpcError::new(error_code::PERMISSION_DENIED, format!("Failed to create output file safely: {err}"))
        })?;
    file.write_all(&bytes)
        .map_err(|err| IpcError::new(error_code::INTERNAL_ERROR, format!("Failed to write output file: {err}")))?;
    drop(file);

    let indexed = add_to_library && server.delegate().library_enabled();
    if indexed {
        library::add(&saved_path);
    }
    let mut fields = vec![
        ("saved_path", JsonValue::from(saved_path.to_string_lossy().as_ref())),
        ("format", JsonValue::from(concrete_format.key())),
        ("width", JsonValue::from(CGImage::width(Some(&export_image)))),
        ("height", JsonValue::from(CGImage::height(Some(&export_image)))),
        ("byte_size", JsonValue::from(bytes.len())),
        ("added_to_library", JsonValue::Bool(indexed)),
    ];
    if indexed {
        fields.push(("library_id", JsonValue::from(library_id_for_path(&saved_path))));
    }
    Ok(JsonValue::object(fields))
}

fn op_upload_image(
    server: &McpServer,
    session: &ClientSession,
    params: &JsonValue,
    cancel: &AtomicBool,
) -> Result<JsonValue, IpcError> {
    if !server.delegate().upload_enabled() {
        return Err(IpcError::new(
            error_code::PERMISSION_DENIED,
            "S3 upload is disabled in Kadro Settings -> General -> Advanced.",
        ));
    }
    let storage = server.delegate().upload_storage();
    if !storage.is_configured() {
        return Err(IpcError::new(
            error_code::NOT_FOUND,
            "S3 upload storage is not configured in Kadro Settings -> Upload.",
        ));
    }
    if let Some(problem) = storage.problem() {
        return Err(IpcError::new(error_code::INVALID_PARAMS, problem));
    }

    let image_id = require_image_id(params)?;
    let settings = Settings::load();
    let requested_format = match params.get_str("format") {
        Some(key) => Format::from_key(&key.to_ascii_lowercase()).ok_or_else(|| {
            IpcError::new(error_code::INVALID_PARAMS, "format must be one of 'png', 'jpeg', 'heic', 'auto'")
        })?,
        None => settings.format,
    };
    let downscale_retina = params.get_bool("downscale_retina").unwrap_or(settings.downscale_retina);

    let resolved = resolve_image(server, session, image_id, "read a library screenshot for upload", cancel)?;
    let (image, scale) = decode_resolved(&resolved)?;

    let link_description = match storage.links {
        LinkKind::None => "no share link",
        LinkKind::Presigned => "a temporary presigned link",
        LinkKind::Public => "a permanent public link",
    };
    let summary = format!(
        "Target bucket: {} ({link_description}). Image: {} ({}x{} px).",
        storage.bucket,
        resolved.id,
        CGImage::width(Some(&image)),
        CGImage::height(Some(&image))
    );
    if !server.delegate().confirm_upload(&session.client_name(), &summary, cancel) {
        return Err(IpcError::new(error_code::USER_CANCELLED, "User declined S3 upload"));
    }

    let (export_image, export_scale) = maybe_downscale(&image, scale, downscale_retina);
    let concrete_format = output::resolve_format(&export_image, requested_format);
    let bytes = output::encode_with_quality(&export_image, concrete_format, export_scale, 0.9)
        .ok_or_else(|| IpcError::new(error_code::INTERNAL_ERROR, "Failed to encode image for upload"))?;
    let base_name = output::templated_file_name(&settings.file_name_template, None);
    let ext = concrete_format.extension();
    let object_name = format!("{base_name} {}.{ext}", random_hex(12));
    let mime = match ext {
        "jpg" => "image/jpeg",
        "heic" => "image/heic",
        _ => "image/png",
    };

    let link = storage
        .put(&object_name, &bytes, mime)
        .map_err(|err| IpcError::new(error_code::INTERNAL_ERROR, format!("Upload failed: {err}")))?;
    Ok(JsonValue::object(vec![
        ("uploaded", JsonValue::Bool(true)),
        ("link", link.map_or(JsonValue::Null, JsonValue::from)),
        ("link_kind", JsonValue::from(storage.links.key())),
        ("format", JsonValue::from(concrete_format.key())),
        ("byte_size", JsonValue::from(bytes.len())),
    ]))
}

fn decode_resolved(resolved: &ResolvedImage) -> Result<(CFRetained<CGImage>, f64), IpcError> {
    output::decode(&resolved.bytes)
        .ok_or_else(|| IpcError::new(error_code::INVALID_PARAMS, "Failed to decode image bytes"))
}

fn maybe_downscale(image: &CGImage, scale: f64, downscale_retina: bool) -> (CFRetained<CGImage>, f64) {
    if downscale_retina && scale > 1.0 {
        let w = ((CGImage::width(Some(image)) as f64 / scale).round() as usize).max(1);
        let h = ((CGImage::height(Some(image)) as f64 / scale).round() as usize).max(1);
        if let Some(small) = output::resize_cgimage(image, w, h) {
            return (small, 1.0);
        }
    }
    (output::retain(image), scale)
}

fn compute_resize_state(
    orig_w: f64,
    orig_h: f64,
    req_width: Option<u32>,
    req_height: Option<u32>,
    keep_aspect: bool,
) -> Result<State, IpcError> {
    let base = State::original(orig_w, orig_h);
    let (target_w, target_h) = match (req_width, req_height, keep_aspect) {
        (Some(w), None, true) => {
            let s = base.resized(f64::from(w));
            (s.width, s.height)
        }
        (None, Some(h), true) => {
            let h = f64::from(h);
            let w = (h * orig_w / orig_h).round().max(1.0);
            (w, h)
        }
        (Some(w), Some(h), true) => {
            let ratio = (f64::from(w) / orig_w).min(f64::from(h) / orig_h);
            ((orig_w * ratio).round().max(1.0), (orig_h * ratio).round().max(1.0))
        }
        (Some(w), Some(h), false) => (f64::from(w), f64::from(h)),
        _ => {
            return Err(IpcError::new(error_code::INVALID_PARAMS, "invalid resize dimensions"));
        }
    };
    if target_w > f64::from(MAX_EDIT_DIMENSION) || target_h > f64::from(MAX_EDIT_DIMENSION) {
        return Err(IpcError::new(
            error_code::INVALID_PARAMS,
            format!("computed output size ({target_w}x{target_h}) exceeds maximum {MAX_EDIT_DIMENSION}px"),
        ));
    }
    Ok(State { width: target_w, height: target_h, ..base })
}

fn render_with_paint(
    server: &McpServer,
    image: CFRetained<CGImage>,
    doc: Doc,
    scale: f64,
) -> Result<CFRetained<CGImage>, IpcError> {
    struct SendImage(CFRetained<CGImage>);
    // SAFETY: `CGImage` is immutable and safe to transfer to the rendering thread.
    unsafe impl Send for SendImage {}
    let send_img = SendImage(image);
    server
        .delegate()
        .render_annotated(Box::new(move || {
            let img = send_img.0;
            document::render(std::slice::from_ref(&img), &doc, None, scale)
        }))
        .ok_or_else(|| IpcError::new(error_code::INTERNAL_ERROR, "Failed to render annotated image"))
}

fn store_and_format_edit(
    session: &ClientSession,
    image: &CGImage,
    scale: f64,
    include_image: bool,
    max_dimension: u32,
) -> Result<JsonValue, IpcError> {
    let stored = session.store.insert_image(image, scale)?;
    let mut fields = vec![
        ("image_id", JsonValue::from(stored.id.as_str())),
        ("width", JsonValue::from(stored.width)),
        ("height", JsonValue::from(stored.height)),
        ("scale", JsonValue::from(stored.scale)),
        ("format", JsonValue::from("png")),
    ];
    if include_image {
        let transport = encode_transport_image(image, scale, max_dimension)?;
        append_transport_fields(&mut fields, transport);
    }
    Ok(JsonValue::object(fields))
}

fn parse_annotation(spec: &JsonValue) -> Result<Annotation, IpcError> {
    let tool_name = spec
        .get_str("tool")
        .ok_or_else(|| IpcError::new(error_code::INVALID_PARAMS, "each annotation requires a 'tool' name"))?;
    let tool = match tool_name {
        "arrow" => Tool::Arrow,
        "line" => Tool::Line,
        "rect" => Tool::Rect,
        "oval" => Tool::Oval,
        "pen" => Tool::Pen,
        "highlighter" => Tool::Highlighter,
        "text" => Tool::Text,
        "counter" => Tool::Counter,
        "spotlight" => Tool::Spotlight,
        "magnifier" => Tool::Magnifier,
        other => {
            return Err(IpcError::new(
                error_code::INVALID_PARAMS,
                format!(
                    "unsupported annotation tool '{other}'; use arrow, line, rect, oval, pen, highlighter, text, counter, spotlight or magnifier"
                ),
            ));
        }
    };
    let color = match spec.get_str("color") {
        Some(hex) => settings::parse_color(hex).ok_or_else(|| {
            IpcError::new(error_code::INVALID_PARAMS, format!("color '{hex}' must use #RRGGBB format"))
        })?,
        None => Color::RED,
    };
    let size = match spec.get_str("size").unwrap_or("m") {
        "s" | "small" => Size::Small,
        "m" | "medium" => Size::Medium,
        "l" | "large" => Size::Large,
        "xl" | "huge" => Size::Huge,
        other => {
            return Err(IpcError::new(
                error_code::INVALID_PARAMS,
                format!("size must be 's', 'm', 'l' or 'xl', got '{other}'"),
            ));
        }
    };
    let style = spec.get_u64("style").map_or(0, |s| s as usize);
    let max_styles = tool.styles().len();
    if max_styles > 0 && style >= max_styles {
        return Err(IpcError::new(
            error_code::INVALID_PARAMS,
            format!("style {style} out of range for tool '{tool_name}' (0..{max_styles})"),
        ));
    }

    let mut annotation = match tool {
        Tool::Pen | Tool::Highlighter => {
            let raw_points =
                spec.get("points").and_then(JsonValue::as_array).filter(|pts| pts.len() >= 2).ok_or_else(|| {
                    IpcError::new(
                        error_code::INVALID_PARAMS,
                        format!("tool '{tool_name}' requires a 'points' array with at least 2 {{x, y}} items"),
                    )
                })?;
            let mut pts = Vec::with_capacity(raw_points.len());
            for pt in raw_points {
                pts.push(Point::new(require_finite_f64(pt, "x")?, require_finite_f64(pt, "y")?));
            }
            let mut a = Annotation::new(tool, pts[0], color, size, style);
            a.points = pts;
            a
        }
        Tool::Text => {
            let text = spec
                .get_str("text")
                .filter(|t| !t.trim().is_empty())
                .ok_or_else(|| IpcError::new(error_code::INVALID_PARAMS, "tool 'text' requires non-empty 'text'"))?;
            let at = Point::new(require_finite_f64(spec, "x")?, require_finite_f64(spec, "y")?);
            let mut a = Annotation::new(Tool::Text, at, color, size, style);
            a.text = text.to_string();
            a
        }
        Tool::Counter => {
            let at = Point::new(require_finite_f64(spec, "x")?, require_finite_f64(spec, "y")?);
            Annotation::new(Tool::Counter, at, color, size, style)
        }
        _ => {
            let start = Point::new(require_finite_f64(spec, "x")?, require_finite_f64(spec, "y")?);
            let end = Point::new(require_finite_f64(spec, "x2")?, require_finite_f64(spec, "y2")?);
            let mut a = Annotation::new(tool, start, color, size, style);
            a.points[1] = end;
            a
        }
    };
    if annotation.is_degenerate() {
        return Err(IpcError::new(
            error_code::INVALID_PARAMS,
            format!("annotation '{tool_name}' is too small or degenerate"),
        ));
    }
    annotation.style = if max_styles == 0 { 0 } else { style };
    Ok(annotation)
}

fn require_finite_f64(obj: &JsonValue, key: &str) -> Result<f64, IpcError> {
    obj.get_f64(key)
        .filter(|v| v.is_finite())
        .ok_or_else(|| IpcError::new(error_code::INVALID_PARAMS, format!("'{key}' must be a finite number")))
}

fn parse_optional_edit_dim(obj: &JsonValue, key: &str) -> Result<Option<u32>, IpcError> {
    let Some(raw) = obj.get(key) else {
        return Ok(None);
    };
    if matches!(raw, JsonValue::Null) {
        return Ok(None);
    }
    let value = raw
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| IpcError::new(error_code::INVALID_PARAMS, format!("'{key}' must be a positive integer")))?;
    if value == 0 || value > MAX_EDIT_DIMENSION {
        return Err(IpcError::new(
            error_code::INVALID_PARAMS,
            format!("'{key}' must be between 1 and {MAX_EDIT_DIMENSION}"),
        ));
    }
    Ok(Some(value))
}

/// Resolves an `image_id` strictly within the session image store or the user's screenshot library.
pub fn resolve_image(
    server: &McpServer,
    session: &ClientSession,
    image_id: &str,
    library_action: &str,
    cancel: &AtomicBool,
) -> Result<ResolvedImage, IpcError> {
    if image_id.starts_with("img_") {
        let stored = session
            .store
            .get(image_id)
            .ok_or_else(|| IpcError::new(error_code::NOT_FOUND, format!("Unknown session image_id '{image_id}'")))?;
        let bytes = security::read_regular_file_confined(&stored.path, None, MAX_IMAGE_FILE_BYTES)
            .map_err(|err| IpcError::new(error_code::INTERNAL_ERROR, format!("Failed to read session image: {err}")))?;
        return Ok(ResolvedImage { id: stored.id, path: stored.path, bytes, from_library: false, modified: None });
    }
    if image_id.starts_with("lib_") {
        if !server.delegate().library_enabled() {
            return Err(IpcError::new(
                error_code::NOT_FOUND,
                "Screenshot library is disabled in Kadro Settings -> Saving.",
            ));
        }
        ensure_library_access(server, session, library_action, cancel)?;
        let entries = server.delegate().library_entries();
        let entry = entries
            .into_iter()
            .find(|e| library_id_for_path(&e.path) == image_id)
            .ok_or_else(|| IpcError::new(error_code::NOT_FOUND, format!("Unknown library screenshot '{image_id}'")))?;
        let allowed_root = server.delegate().screenshots_dir();
        let bytes = security::read_regular_file_confined(&entry.path, Some(&allowed_root), MAX_IMAGE_FILE_BYTES)
            .map_err(|err| {
                IpcError::new(error_code::PERMISSION_DENIED, format!("Refused to read screenshot file safely: {err}"))
            })?;
        return Ok(ResolvedImage {
            id: image_id.to_string(),
            path: entry.path,
            bytes,
            from_library: true,
            modified: Some(entry.modified),
        });
    }
    Err(IpcError::new(
        error_code::INVALID_PARAMS,
        "image_id must be an opaque handle returned by Kadro ('img_...' or 'lib_...')",
    ))
}

fn ensure_library_access(
    server: &McpServer,
    session: &ClientSession,
    action: &str,
    cancel: &AtomicBool,
) -> Result<(), IpcError> {
    if session.library_session_allowed.load(Ordering::SeqCst) {
        return Ok(());
    }
    match server.delegate().confirm_library_access(&session.client_name(), action, cancel) {
        LibraryAccessDecision::AllowOnce => Ok(()),
        LibraryAccessDecision::AllowSession => {
            session.library_session_allowed.store(true, Ordering::SeqCst);
            Ok(())
        }
        LibraryAccessDecision::Deny => {
            Err(IpcError::new(error_code::USER_CANCELLED, "User denied access to the screenshot library"))
        }
    }
}

fn recognize_resolved(resolved: &ResolvedImage, language: Option<&str>) -> Result<recognize::Found, IpcError> {
    // Under `cargo test`, spawning `current_exe() --recognize` would run the test harness instead of Kadro.
    if cfg!(test) {
        let (image, _) = output::decode(&resolved.bytes)
            .ok_or_else(|| IpcError::new(error_code::INTERNAL_ERROR, "Failed to decode image for recognition"))?;
        return Ok(recognize::recognize(&image, language));
    }
    Ok(recognize::recognize_files(std::slice::from_ref(&resolved.path), language).pop().unwrap_or_default())
}

/// Encoded transport image payload bounded by pixel dimensions and byte budget.
pub struct TransportImage {
    pub base64: String,
    pub mime_type: &'static str,
    pub width: usize,
    pub height: usize,
    pub byte_size: usize,
    pub resized: bool,
}

/// Encodes `image` for MCP transport, scaling down or compressing if needed to stay under
/// `max_dimension` and [`MAX_TRANSPORT_IMAGE_BYTES`]. The stored session image stays untouched.
pub fn encode_transport_image(image: &CGImage, scale: f64, max_dimension: u32) -> Result<TransportImage, IpcError> {
    let orig_w = CGImage::width(Some(image));
    let orig_h = CGImage::height(Some(image));
    let longest = orig_w.max(orig_h);
    let max_dim = max_dimension as usize;
    let mut resized = false;
    let mut current: CFRetained<CGImage> = if longest > max_dim && longest > 0 {
        resized = true;
        let ratio = max_dim as f64 / longest as f64;
        let w = ((orig_w as f64 * ratio).round() as usize).max(1);
        let h = ((orig_h as f64 * ratio).round() as usize).max(1);
        output::resize_cgimage(image, w, h)
            .ok_or_else(|| IpcError::new(error_code::INTERNAL_ERROR, "Failed to resize image for MCP transport"))?
    } else {
        output::retain(image)
    };

    if let Some(png) = output::encode_with_quality(&current, Format::Png, if resized { 1.0 } else { scale }, 0.9)
        && png.len() <= MAX_TRANSPORT_IMAGE_BYTES
    {
        return Ok(TransportImage {
            base64: base64::encode(&png),
            mime_type: "image/png",
            width: CGImage::width(Some(&current)),
            height: CGImage::height(Some(&current)),
            byte_size: png.len(),
            resized,
        });
    }

    // Fall back to JPEG and progressive downscaling if PNG exceeds the transport byte budget.
    for quality in [0.85, 0.72, 0.55] {
        if let Some(jpeg) = output::encode_with_quality(&current, Format::Jpeg, 1.0, quality)
            && jpeg.len() <= MAX_TRANSPORT_IMAGE_BYTES
        {
            return Ok(TransportImage {
                base64: base64::encode(&jpeg),
                mime_type: "image/jpeg",
                width: CGImage::width(Some(&current)),
                height: CGImage::height(Some(&current)),
                byte_size: jpeg.len(),
                resized,
            });
        }
        let next_w = (CGImage::width(Some(&current)) * 3 / 4).max(64);
        let next_h = (CGImage::height(Some(&current)) * 3 / 4).max(64);
        if let Some(smaller) = output::resize_cgimage(&current, next_w, next_h) {
            current = smaller;
            resized = true;
        }
    }
    Err(IpcError::new(
        error_code::INTERNAL_ERROR,
        format!("Image exceeds MCP transport limit of {MAX_TRANSPORT_IMAGE_BYTES} bytes even after compression"),
    ))
}

pub fn append_transport_fields(fields: &mut Vec<(&'static str, JsonValue)>, transport: TransportImage) {
    fields.push(("image_base64", JsonValue::from(transport.base64)));
    fields.push(("image_mime_type", JsonValue::from(transport.mime_type)));
    fields.push(("transport_width", JsonValue::from(transport.width)));
    fields.push(("transport_height", JsonValue::from(transport.height)));
    fields.push(("transport_bytes", JsonValue::from(transport.byte_size)));
    fields.push(("transport_resized", JsonValue::Bool(transport.resized)));
}

pub fn require_image_id(params: &JsonValue) -> Result<&str, IpcError> {
    params
        .get_str("image_id")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| IpcError::new(error_code::INVALID_PARAMS, "image_id is required"))
}

pub fn parse_max_dimension(params: &JsonValue) -> Result<u32, IpcError> {
    let Some(raw) = params.get("max_dimension") else {
        return Ok(DEFAULT_MAX_IMAGE_DIMENSION);
    };
    let value = raw
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| IpcError::new(error_code::INVALID_PARAMS, "max_dimension must be a positive integer"))?;
    if !(64..=MAX_TRANSPORT_IMAGE_DIMENSION).contains(&value) {
        return Err(IpcError::new(
            error_code::INVALID_PARAMS,
            format!("max_dimension must be between 64 and {MAX_TRANSPORT_IMAGE_DIMENSION}"),
        ));
    }
    Ok(value)
}

pub fn random_hex(num_bytes: usize) -> String {
    let mut bytes = vec![0u8; num_bytes];
    // SAFETY: `bytes` has `num_bytes` writable bytes; NULL selects the default macOS CSPRNG.
    let status = unsafe { SecRandomCopyBytes(std::ptr::null(), bytes.len(), bytes.as_mut_ptr()) };
    if status != 0 {
        let fallback = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let hash = sigv4::sha256(&fallback.to_le_bytes());
        return sigv4::hex(&hash[..num_bytes.min(hash.len())]);
    }
    sigv4::hex(&bytes)
}

fn format_date(unix_seconds: u64) -> String {
    let formatter = NSDateFormatter::new();
    formatter.setDateFormat(Some(ns_string!("yyyy-MM-dd")));
    let date = NSDate::dateWithTimeIntervalSince1970(unix_seconds as f64);
    formatter.stringFromDate(&date).to_string()
}

fn is_iso_date(text: &str) -> bool {
    let b = text.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..10].iter().all(u8::is_ascii_digit)
}

fn truncate_chars(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        out.push('…');
    }
    out
}
