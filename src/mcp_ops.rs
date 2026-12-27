//! Implementation of MCP tool operations on top of Kadro's capture, OCR, library and export modules.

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
    DEFAULT_MAX_IMAGE_DIMENSION, DEFAULT_SEARCH_RESULTS, IpcError, MAX_IMAGE_FILE_BYTES, MAX_SEARCH_RESULTS,
    MAX_TEXT_EXCERPT_CHARS, MAX_TRANSPORT_IMAGE_BYTES, MAX_TRANSPORT_IMAGE_DIMENSION, Request, Response, error_code,
};
use kadro_ipc::security;

use crate::capture;
use crate::library;
use crate::mcp::{ClientSession, LibraryAccessDecision, McpServer};
use crate::output;
use crate::recognize;
use crate::settings::{Choice, Format, Settings};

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
        "search_library" => op_search_library(server, session, &req.params, cancel),
        "get_screenshot" => op_get_screenshot(server, session, &req.params, cancel),
        "save_image" => op_save_image(server, session, &req.params, cancel),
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
    let digest = library::sha256_hex(canonical.to_string_lossy().as_bytes());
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
    let mut fields = vec![
        ("id", JsonValue::from(resolved.id.as_str())),
        ("image_id", JsonValue::from(resolved.id.as_str())),
        ("path", JsonValue::from(resolved.path.to_string_lossy().as_ref())),
        ("width", JsonValue::from(CGImage::width(Some(&image)))),
        ("height", JsonValue::from(CGImage::height(Some(&image)))),
        ("scale", JsonValue::from(scale)),
    ];
    if let Some(format) = format_from_path(&resolved.path) {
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

fn op_save_image(
    server: &McpServer,
    session: &ClientSession,
    params: &JsonValue,
    cancel: &AtomicBool,
) -> Result<JsonValue, IpcError> {
    let image_id = require_image_id(params)?;
    let settings = Settings::load();
    let format = match params.get_str("format") {
        Some(key) => Format::from_key(&key.to_ascii_lowercase())
            .ok_or_else(|| IpcError::new(error_code::INVALID_PARAMS, "format must be one of 'png', 'jpeg', 'heic'"))?,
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
    let bytes = output::encode_with_quality(&export_image, format, export_scale, 0.9)
        .ok_or_else(|| IpcError::new(error_code::INTERNAL_ERROR, "Failed to encode image"))?;

    let target_dir = server.delegate().screenshots_dir();
    let (saved_path, mut file) =
        security::create_unique_confined(&target_dir, &stem, format.extension()).map_err(|err| {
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
        ("format", JsonValue::from(format.key())),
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

fn format_from_path(path: &Path) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "png" => Some("png"),
        "jpg" | "jpeg" => Some("jpeg"),
        "heic" => Some("heic"),
        "gif" => Some("gif"),
        _ => None,
    }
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
        return Ok(ResolvedImage { id: stored.id, path: stored.path, bytes, modified: None });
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
        return Ok(ResolvedImage { id: image_id.to_string(), path: entry.path, bytes, modified: Some(entry.modified) });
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
        let hash = library::sha256_hex(&fallback.to_le_bytes());
        return hash[..(num_bytes * 2).min(hash.len())].to_string();
    }
    library::hex(&bytes)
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
