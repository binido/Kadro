//! Local Unix Domain Socket IPC server for optional MCP integration.
//!
//! Disabled by default: nothing starts, no sockets are created, and no threads run unless
//! the user explicitly enables MCP integration in Settings.

use std::collections::HashMap;
use std::io;
use std::net::Shutdown;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dispatch2::DispatchQueue;
use objc2::MainThreadMarker;
use objc2_app_kit::{NSAlert, NSAlertFirstButtonReturn, NSAlertSecondButtonReturn, NSApplication};
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::CGImage;
use objc2_foundation::{NSString, ns_string};

use kadro_ipc::json::{self, JsonValue};
use kadro_ipc::protocol::{self, IpcError, PROTOCOL_VERSION, Request, Response, error_code};
use kadro_ipc::security::{self, PeerIdentity};

use crate::capture;
use crate::library;
use crate::mcp_ops::{self, CaptureRequest, SessionStore};
use crate::output::{self, CaptureOutcome, CapturedFrame};
use crate::overlay;
use crate::scroll;
use crate::settings::{self, Settings};
use crate::upload;

/// Maximum simultaneous MCP client connections accepted by Kadro.
const MAX_CLIENTS: usize = 16;
/// Maximum concurrent in-flight tool requests per client connection.
const MAX_IN_FLIGHT_PER_CLIENT: usize = 16;

/// `POLLIN` event mask from `<sys/poll.h>` on macOS.
const POLLIN: i16 = 0x0001;

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

unsafe extern "C" {
    fn pipe(fds: *mut i32) -> i32;
    fn poll(fds: *mut PollFd, nfds: u32, timeout: i32) -> i32;
    fn write(fd: i32, buf: *const std::ffi::c_void, count: usize) -> isize;
    fn read(fd: i32, buf: *mut std::ffi::c_void, count: usize) -> isize;
}

/// Persisted "Always Allow" client identity grant.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct TrustedClient {
    pub client_name: String,
    pub peer_path: String,
    pub parent_path: String,
    pub approved_at: u64,
}

impl TrustedClient {
    fn matches(&self, client_name: &str, peer: &PeerIdentity) -> bool {
        self.client_name == client_name
            && peer.executable_path.as_deref() == Some(self.peer_path.as_str())
            && peer.parent_path.as_deref() == Some(self.parent_path.as_str())
    }

    fn to_json(&self) -> JsonValue {
        JsonValue::object(vec![
            ("client_name", JsonValue::from(self.client_name.as_str())),
            ("peer_path", JsonValue::from(self.peer_path.as_str())),
            ("parent_path", JsonValue::from(self.parent_path.as_str())),
            ("approved_at", JsonValue::from(self.approved_at)),
        ])
    }

    fn from_json(value: &JsonValue) -> Option<Self> {
        Some(TrustedClient {
            client_name: value.get_str("client_name")?.to_string(),
            peer_path: value.get_str("peer_path")?.to_string(),
            parent_path: value.get_str("parent_path")?.to_string(),
            approved_at: value.get_u64("approved_at").unwrap_or(0),
        })
    }
}

/// Storage backend for persistent "Always Allow" client grants.
pub trait TrustedStore: Send + Sync + 'static {
    fn load(&self) -> Vec<TrustedClient>;
    fn save(&self, clients: &[TrustedClient]);
}

/// Stores trusted MCP clients in `NSUserDefaults`.
struct DefaultsTrustedStore;

impl TrustedStore for DefaultsTrustedStore {
    fn load(&self) -> Vec<TrustedClient> {
        let Some(raw) = settings::string(settings::MCP_AUTHORIZED_CLIENTS) else {
            return Vec::new();
        };
        let Ok(JsonValue::Array(items)) = json::parse(&raw) else {
            return Vec::new();
        };
        items.iter().filter_map(TrustedClient::from_json).collect()
    }

    fn save(&self, clients: &[TrustedClient]) {
        let json = JsonValue::Array(clients.iter().map(TrustedClient::to_json).collect()).to_json_string();
        settings::set_string(settings::MCP_AUTHORIZED_CLIENTS, &json);
    }
}

/// Snapshot of one connected MCP client session for Settings UI and diagnostics.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ConnectedClientInfo {
    pub session_id: u64,
    pub client_name: String,
    pub client_version: String,
    pub peer_pid: i32,
    pub parent_name: String,
    pub connected_at: u64,
    pub authorized: bool,
}

/// Live status of the Kadro MCP IPC server.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct McpStatus {
    pub running: bool,
    pub socket_path: PathBuf,
    pub last_error: Option<String>,
    pub connected_clients: Vec<ConnectedClientInfo>,
    pub trusted_client_count: usize,
}

/// User decision when a new MCP client connects.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ClientAuthDecision {
    AllowSession,
    AllowAlways,
    Deny,
}

/// User decision when a client requests library access.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LibraryAccessDecision {
    AllowOnce,
    AllowSession,
    Deny,
}

/// Host abstraction separating AppKit dialogs/captures from testable IPC server logic.
pub trait McpDelegate: Send + Sync + 'static {
    fn authorize_client(
        &self,
        client_name: &str,
        client_version: &str,
        peer: &PeerIdentity,
        allow_persistent: bool,
        cancel: &AtomicBool,
    ) -> ClientAuthDecision;
    fn confirm_silent_capture(&self, client_name: &str, description: &str, cancel: &AtomicBool) -> bool;
    fn confirm_library_access(&self, client_name: &str, action: &str, cancel: &AtomicBool) -> LibraryAccessDecision;
    fn confirm_upload(&self, client_name: &str, summary: &str, cancel: &AtomicBool) -> bool;
    fn screen_recording_granted(&self) -> bool;
    fn accessibility_granted(&self) -> bool;
    fn has_last_area(&self) -> bool;
    fn library_enabled(&self) -> bool;
    fn library_entries(&self) -> Vec<library::Entry>;
    fn screenshots_dir(&self) -> PathBuf;
    fn upload_enabled(&self) -> bool;
    fn upload_storage(&self) -> upload::Storage;
    fn run_capture(&self, request: CaptureRequest, cancel: &AtomicBool) -> Result<CapturedFrame, IpcError>;
    fn render_annotated(
        &self,
        work: Box<dyn FnOnce() -> Option<CFRetained<CGImage>> + Send>,
    ) -> Option<CFRetained<CGImage>>;
    fn cancel_active_ui(&self);
    fn on_status_changed(&self);
}

static ACTIVE_MODAL: AtomicBool = AtomicBool::new(false);

/// Production AppKit delegate executing prompts, captures and AppKit drawing on the main thread.
struct AppKitDelegate;

impl AppKitDelegate {
    fn run_modal_on_main<T: Send + 'static>(
        cancel: &AtomicBool,
        default: T,
        build: impl FnOnce(MainThreadMarker) -> T + Send + 'static,
    ) -> T {
        if cancel.load(Ordering::SeqCst) {
            return default;
        }
        let (tx, rx) = mpsc::channel();
        let cancelled = cancel.load(Ordering::SeqCst);
        if cancelled {
            return default;
        }
        DispatchQueue::main().exec_async(move || {
            let Some(mtm) = MainThreadMarker::new() else {
                let _ = tx.send(None);
                return;
            };
            ACTIVE_MODAL.store(true, Ordering::SeqCst);
            let value = build(mtm);
            ACTIVE_MODAL.store(false, Ordering::SeqCst);
            let _ = tx.send(Some(value));
        });
        match rx.recv() {
            Ok(Some(value)) if !cancel.load(Ordering::SeqCst) => value,
            _ => default,
        }
    }
}

impl McpDelegate for AppKitDelegate {
    fn authorize_client(
        &self,
        client_name: &str,
        client_version: &str,
        peer: &PeerIdentity,
        allow_persistent: bool,
        cancel: &AtomicBool,
    ) -> ClientAuthDecision {
        let title = format!("Allow MCP client \"{client_name}\" to connect to Kadro?");
        let peer_path = peer.executable_path.as_deref().unwrap_or("unknown");
        let parent_path = peer.parent_path.as_deref().unwrap_or("unknown");
        let parent_pid = peer.parent_pid.map_or_else(|| "unknown".into(), |p| p.to_string());
        let version_part = if client_version.is_empty() { String::new() } else { format!(" ({client_version})") };
        let generic_note = if allow_persistent {
            ""
        } else {
            "\n\nBecause the parent process is a generic runtime, this client can only be allowed for this session."
        };
        let body = format!(
            "Client: {client_name}{version_part}\nProcess: {peer_path} (PID {})\nParent: {parent_path} (PID {parent_pid})\n\nAn MCP client may send captured images and recognized text to an external AI model.{generic_note}",
            peer.pid
        );
        Self::run_modal_on_main(cancel, ClientAuthDecision::Deny, move |mtm| {
            let alert = NSAlert::new(mtm);
            alert.setMessageText(&NSString::from_str(&title));
            alert.setInformativeText(&NSString::from_str(&body));
            alert.addButtonWithTitle(ns_string!("Allow for Session"));
            if allow_persistent {
                alert.addButtonWithTitle(ns_string!("Always Allow"));
                alert.addButtonWithTitle(ns_string!("Deny"));
            } else {
                alert.addButtonWithTitle(ns_string!("Deny"));
            }
            NSApplication::sharedApplication(mtm).activate();
            let response = alert.runModal();
            if response == NSAlertFirstButtonReturn {
                ClientAuthDecision::AllowSession
            } else if allow_persistent && response == NSAlertSecondButtonReturn {
                ClientAuthDecision::AllowAlways
            } else {
                ClientAuthDecision::Deny
            }
        })
    }

    fn confirm_silent_capture(&self, client_name: &str, description: &str, cancel: &AtomicBool) -> bool {
        let title = format!("Allow \"{client_name}\" to capture your screen?");
        let body = format!(
            "{description}.\n\nThe captured image will be returned to \"{client_name}\", which may send it to an external AI model."
        );
        Self::run_modal_on_main(cancel, false, move |mtm| {
            let alert = NSAlert::new(mtm);
            alert.setMessageText(&NSString::from_str(&title));
            alert.setInformativeText(&NSString::from_str(&body));
            alert.addButtonWithTitle(ns_string!("Allow"));
            alert.addButtonWithTitle(ns_string!("Cancel"));
            NSApplication::sharedApplication(mtm).activate();
            alert.runModal() == NSAlertFirstButtonReturn
        })
    }

    fn confirm_library_access(&self, client_name: &str, action: &str, cancel: &AtomicBool) -> LibraryAccessDecision {
        let title = format!("Allow \"{client_name}\" to read your screenshot library?");
        let body = format!(
            "Requested action: {action}.\n\nYour library may contain personal screenshots and recognized text, and the client may send them to an external AI model."
        );
        Self::run_modal_on_main(cancel, LibraryAccessDecision::Deny, move |mtm| {
            let alert = NSAlert::new(mtm);
            alert.setMessageText(&NSString::from_str(&title));
            alert.setInformativeText(&NSString::from_str(&body));
            alert.addButtonWithTitle(ns_string!("Allow Once"));
            alert.addButtonWithTitle(ns_string!("Allow for Session"));
            alert.addButtonWithTitle(ns_string!("Deny"));
            NSApplication::sharedApplication(mtm).activate();
            let response = alert.runModal();
            if response == NSAlertFirstButtonReturn {
                LibraryAccessDecision::AllowOnce
            } else if response == NSAlertSecondButtonReturn {
                LibraryAccessDecision::AllowSession
            } else {
                LibraryAccessDecision::Deny
            }
        })
    }

    fn confirm_upload(&self, client_name: &str, summary: &str, cancel: &AtomicBool) -> bool {
        let title = format!("Upload screenshot requested by \"{client_name}\"?");
        let body = format!("{summary}\n\nThe image will leave this Mac and be uploaded to your configured S3 storage.");
        Self::run_modal_on_main(cancel, false, move |mtm| {
            let alert = NSAlert::new(mtm);
            alert.setMessageText(&NSString::from_str(&title));
            alert.setInformativeText(&NSString::from_str(&body));
            alert.addButtonWithTitle(ns_string!("Upload"));
            alert.addButtonWithTitle(ns_string!("Cancel"));
            NSApplication::sharedApplication(mtm).activate();
            alert.runModal() == NSAlertFirstButtonReturn
        })
    }

    fn screen_recording_granted(&self) -> bool {
        capture::is_screen_recording_granted()
    }

    fn accessibility_granted(&self) -> bool {
        scroll::is_trusted()
    }

    fn has_last_area(&self) -> bool {
        capture::has_last_area()
    }

    fn library_enabled(&self) -> bool {
        Settings::load().library
    }

    fn library_entries(&self) -> Vec<library::Entry> {
        library::entries()
    }

    fn screenshots_dir(&self) -> PathBuf {
        Settings::load().directory
    }

    fn upload_enabled(&self) -> bool {
        settings::upload_enabled()
    }

    fn upload_storage(&self) -> upload::Storage {
        upload::Storage::load()
    }

    fn run_capture(&self, request: CaptureRequest, cancel: &AtomicBool) -> Result<CapturedFrame, IpcError> {
        if !self.screen_recording_granted() {
            return Err(IpcError::new(
                error_code::PERMISSION_DENIED,
                "Kadro does not have macOS Screen Recording permission. Enable Kadro in System Settings -> Privacy & Security -> Screen & System Audio Recording.",
            ));
        }
        let Some(rx) = output::try_arm_mcp_capture() else {
            return Err(IpcError::new(
                error_code::CAPTURE_IN_PROGRESS,
                "Another capture is already in progress. Wait for it to finish or cancel it first.",
            ));
        };
        let (start_tx, start_rx) = mpsc::channel::<Result<(), IpcError>>();
        let kind = request.clone();
        DispatchQueue::main().exec_async(move || {
            let Some(mtm) = MainThreadMarker::new() else {
                let _ = start_tx.send(Err(IpcError::new(error_code::INTERNAL_ERROR, "Main thread unavailable")));
                return;
            };
            if overlay::is_active() || scroll::is_active() {
                let _ = start_tx.send(Err(IpcError::new(
                    error_code::CAPTURE_IN_PROGRESS,
                    "An interactive capture is already active in Kadro.",
                )));
                return;
            }
            let started = match kind {
                CaptureRequest::Region => {
                    if overlay::select(mtm, overlay::Mode::Region) {
                        Ok(())
                    } else {
                        Err(IpcError::new(error_code::CAPTURE_IN_PROGRESS, "Could not open region selection overlay"))
                    }
                }
                CaptureRequest::Screen { display_index } => {
                    capture::capture_screen_direct(display_index);
                    Ok(())
                }
                CaptureRequest::WindowInteractive => {
                    if overlay::select(mtm, overlay::Mode::Window) {
                        Ok(())
                    } else {
                        Err(IpcError::new(error_code::CAPTURE_IN_PROGRESS, "Could not open window selection overlay"))
                    }
                }
                CaptureRequest::WindowById { window_id } => {
                    capture::capture_window(window_id);
                    Ok(())
                }
                CaptureRequest::Scrolling => {
                    output::route_next(output::Route::Scroll);
                    if overlay::select(mtm, overlay::Mode::Region) {
                        Ok(())
                    } else {
                        output::cancel_route();
                        Err(IpcError::new(error_code::CAPTURE_IN_PROGRESS, "Could not open scrolling capture overlay"))
                    }
                }
                CaptureRequest::Repeat => {
                    capture::repeat_area_direct().map_err(|msg| IpcError::new(error_code::NOT_FOUND, msg))
                }
            };
            let _ = start_tx.send(started);
        });

        match start_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                output::disarm_mcp_capture();
                return Err(err);
            }
            Err(_) => {
                output::disarm_mcp_capture();
                return Err(IpcError::new(error_code::INTERNAL_ERROR, "Failed to dispatch capture to main thread"));
            }
        }

        let deadline = std::time::Instant::now() + request.timeout();
        loop {
            if cancel.load(Ordering::SeqCst) {
                self.cancel_active_ui();
                output::disarm_mcp_capture();
                return Err(IpcError::new(error_code::USER_CANCELLED, "Capture was cancelled"));
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                self.cancel_active_ui();
                output::disarm_mcp_capture();
                return Err(IpcError::new(error_code::TIMEOUT, "Capture timed out waiting for completion"));
            }
            let wait = (deadline - now).min(Duration::from_millis(100));
            match rx.recv_timeout(wait) {
                Ok(CaptureOutcome::Image(frame)) => return Ok(frame),
                Ok(CaptureOutcome::Cancelled) => {
                    return Err(IpcError::new(error_code::USER_CANCELLED, "User cancelled the capture"));
                }
                Ok(CaptureOutcome::Failed(message)) => {
                    return Err(IpcError::new(error_code::INTERNAL_ERROR, message));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(IpcError::new(error_code::USER_CANCELLED, "Capture was interrupted"));
                }
            }
        }
    }

    fn render_annotated(
        &self,
        work: Box<dyn FnOnce() -> Option<CFRetained<CGImage>> + Send>,
    ) -> Option<CFRetained<CGImage>> {
        // `paint::draw` uses AppKit graphics state and fonts, which require the main thread inside NSApplication.
        struct SendImage(Option<CFRetained<CGImage>>);
        // SAFETY: `CGImage` is immutable after creation and safe to transfer across threads.
        unsafe impl Send for SendImage {}
        impl SendImage {
            fn into_inner(self) -> Option<CFRetained<CGImage>> {
                self.0
            }
        }
        let (tx, rx) = mpsc::channel();
        DispatchQueue::main().exec_async(move || {
            let _ = tx.send(SendImage(work()));
        });
        rx.recv().ok().and_then(SendImage::into_inner)
    }

    fn cancel_active_ui(&self) {
        DispatchQueue::main().exec_async(|| {
            overlay::cancel_active();
            scroll::cancel_active();
            if ACTIVE_MODAL.load(Ordering::SeqCst)
                && let Some(mtm) = MainThreadMarker::new()
            {
                NSApplication::sharedApplication(mtm).abortModal();
            }
        });
    }

    fn on_status_changed(&self) {
        DispatchQueue::main().exec_async(|| {
            crate::prefs::refresh_mcp_status();
        });
    }
}

/// Active state for one connected MCP client session.
pub struct ClientSession {
    pub id: u64,
    pub peer: PeerIdentity,
    pub client_name: Mutex<String>,
    pub client_version: Mutex<String>,
    pub authorized: AtomicBool,
    pub library_session_allowed: AtomicBool,
    pub disconnected: AtomicBool,
    pub connected_at: u64,
    pub store: SessionStore,
    writer: Mutex<UnixStream>,
    in_flight: Mutex<HashMap<u64, Arc<AtomicBool>>>,
}

impl ClientSession {
    fn info(&self) -> ConnectedClientInfo {
        ConnectedClientInfo {
            session_id: self.id,
            client_name: self.client_name.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone(),
            client_version: self.client_version.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone(),
            peer_pid: self.peer.pid,
            parent_name: self.peer.parent_label(),
            connected_at: self.connected_at,
            authorized: self.authorized.load(Ordering::SeqCst),
        }
    }

    pub fn client_name(&self) -> String {
        self.client_name.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    fn send_response(&self, response: &Response) {
        if self.disconnected.load(Ordering::SeqCst) {
            return;
        }
        let mut stream = self.writer.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if protocol::write_frame(&mut *stream, &response.to_json()).is_err() {
            self.disconnected.store(true, Ordering::SeqCst);
        }
    }

    fn terminate(&self) {
        self.disconnected.store(true, Ordering::SeqCst);
        let flags: Vec<Arc<AtomicBool>> = {
            let map = self.in_flight.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            map.values().cloned().collect()
        };
        for flag in flags {
            flag.store(true, Ordering::SeqCst);
        }
        let stream = self.writer.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = stream.shutdown(Shutdown::Both);
        self.store.clear();
    }
}

/// Local Unix Domain Socket server managing MCP client sessions and authorization.
pub struct McpServer {
    socket_path: PathBuf,
    sessions_root: PathBuf,
    delegate: Arc<dyn McpDelegate>,
    trusted_store: Arc<dyn TrustedStore>,
    shutdown: AtomicBool,
    wakeup_write: Mutex<Option<OwnedFd>>,
    accept_thread: Mutex<Option<JoinHandle<()>>>,
    next_session_id: AtomicU64,
    sessions: Mutex<HashMap<u64, Arc<ClientSession>>>,
    trusted_cache: Mutex<Vec<TrustedClient>>,
}

impl McpServer {
    /// Starts an IPC server on `socket_path` with explicit delegate and trust storage.
    pub fn start_with(
        socket_path: PathBuf,
        sessions_root: PathBuf,
        delegate: Arc<dyn McpDelegate>,
        trusted_store: Arc<dyn TrustedStore>,
    ) -> Result<Arc<Self>, String> {
        security::prepare_socket_path(&socket_path).map_err(|err| format!("Socket setup failed: {err}"))?;
        security::ensure_private_dir(&sessions_root).map_err(|err| format!("Session directory setup failed: {err}"))?;
        let listener = UnixListener::bind(&socket_path).map_err(|err| format!("Failed to bind IPC socket: {err}"))?;
        security::harden_socket_permissions(&socket_path)
            .map_err(|err| format!("Failed to restrict IPC socket permissions: {err}"))?;
        listener.set_nonblocking(true).map_err(|err| format!("Failed to configure non-blocking IPC socket: {err}"))?;

        let (wake_read, wake_write) = create_pipe().map_err(|err| format!("Failed to create wakeup pipe: {err}"))?;
        let trusted = trusted_store.load();

        let server = Arc::new(McpServer {
            socket_path,
            sessions_root,
            delegate,
            trusted_store,
            shutdown: AtomicBool::new(false),
            wakeup_write: Mutex::new(Some(wake_write)),
            accept_thread: Mutex::new(None),
            next_session_id: AtomicU64::new(1),
            sessions: Mutex::new(HashMap::new()),
            trusted_cache: Mutex::new(trusted),
        });

        let server_for_loop = Arc::clone(&server);
        let handle = thread::Builder::new()
            .name("kadro-mcp-accept".into())
            .spawn(move || accept_loop(&server_for_loop, &listener, &wake_read))
            .map_err(|err| format!("Failed to spawn MCP accept thread: {err}"))?;
        *server.accept_thread.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(handle);
        server.delegate.on_status_changed();
        Ok(server)
    }

    pub fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }

    pub fn delegate(&self) -> &Arc<dyn McpDelegate> {
        &self.delegate
    }

    pub fn status(&self) -> McpStatus {
        let connected_clients = {
            let sessions = self.sessions.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut list: Vec<_> = sessions.values().map(|s| s.info()).collect();
            list.sort_by_key(|c| c.session_id);
            list
        };
        let trusted_client_count = self.trusted_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).len();
        McpStatus {
            running: !self.is_shutdown(),
            socket_path: self.socket_path.clone(),
            last_error: None,
            connected_clients,
            trusted_client_count,
        }
    }

    /// Revokes all persisted "Always Allow" grants and disconnects every active MCP client session.
    pub fn revoke_all(&self) {
        {
            let mut trusted = self.trusted_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            trusted.clear();
            self.trusted_store.save(&trusted);
        }
        self.disconnect_all_sessions();
        self.delegate.cancel_active_ui();
        self.delegate.on_status_changed();
    }

    /// Stops the listener, disconnects every active client session, and cleans up socket and temp files.
    pub fn stop(&self) {
        if self.shutdown.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Some(fd) = self.wakeup_write.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref() {
            let byte: u8 = 1;
            // SAFETY: `byte` is a 1-byte readable buffer and `fd` is an open pipe write end.
            unsafe {
                let _ = write(fd.as_raw_fd(), (&raw const byte).cast(), 1);
            }
        }
        if let Some(handle) = self.accept_thread.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
            let _ = handle.join();
        }
        self.disconnect_all_sessions();
        self.delegate.cancel_active_ui();
        output::cancel_mcp_capture();
        let _ = std::fs::remove_file(&self.socket_path);
        let _ = std::fs::remove_dir_all(&self.sessions_root);
        self.delegate.on_status_changed();
    }

    fn disconnect_all_sessions(&self) {
        let active: Vec<Arc<ClientSession>> = {
            let mut map = self.sessions.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            map.drain().map(|(_, s)| s).collect()
        };
        for session in active {
            session.terminate();
        }
    }

    fn is_trusted(&self, client_name: &str, peer: &PeerIdentity) -> bool {
        if peer.has_generic_parent() {
            return false;
        }
        self.trusted_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|c| c.matches(client_name, peer))
    }

    fn save_trusted(&self, client_name: &str, peer: &PeerIdentity) {
        let (Some(peer_path), Some(parent_path)) = (peer.executable_path.clone(), peer.parent_path.clone()) else {
            return;
        };
        if peer.has_generic_parent() {
            return;
        }
        let mut trusted = self.trusted_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !trusted.iter().any(|c| c.matches(client_name, peer)) {
            trusted.push(TrustedClient {
                client_name: client_name.to_string(),
                peer_path,
                parent_path,
                approved_at: unix_now(),
            });
            self.trusted_store.save(&trusted);
        }
    }

    fn remove_session(&self, session_id: u64) {
        let removed = self.sessions.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&session_id);
        if let Some(session) = removed {
            session.terminate();
            self.delegate.on_status_changed();
        }
    }
}

fn accept_loop(server: &Arc<McpServer>, listener: &UnixListener, wake_read: &OwnedFd) {
    let listener_fd = listener.as_raw_fd();
    let wake_fd = wake_read.as_raw_fd();
    while !server.is_shutdown() {
        let mut fds = [
            PollFd { fd: listener_fd, events: POLLIN, revents: 0 },
            PollFd { fd: wake_fd, events: POLLIN, revents: 0 },
        ];
        // Infinite timeout (-1) guarantees 0% idle CPU usage while waiting for connections or shutdown.
        // SAFETY: `fds` points to 2 valid `PollFd` structs for the duration of `poll`.
        let ready = unsafe { poll(fds.as_mut_ptr(), 2, -1) };
        if ready < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if fds[1].revents != 0 || server.is_shutdown() {
            let mut drain = [0u8; 16];
            // SAFETY: `drain` is writable and `wake_fd` is open.
            unsafe {
                let _ = read(wake_fd, drain.as_mut_ptr().cast(), drain.len());
            }
            break;
        }
        if fds[0].revents != 0 {
            loop {
                match listener.accept() {
                    Ok((stream, _)) => spawn_client(server, stream),
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }
    }
}

fn spawn_client(server: &Arc<McpServer>, stream: UnixStream) {
    let peer = match security::inspect_peer(stream.as_raw_fd()) {
        Ok(peer) => peer,
        Err(err) => {
            eprintln!("kadro: rejected MCP client with invalid peer credentials: {err}");
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
    };
    let count = server.sessions.lock().unwrap_or_else(std::sync::PoisonError::into_inner).len();
    if count >= MAX_CLIENTS {
        let _ = stream.shutdown(Shutdown::Both);
        return;
    }
    let _ = stream.set_nonblocking(false);
    let Ok(writer) = stream.try_clone() else {
        let _ = stream.shutdown(Shutdown::Both);
        return;
    };
    let session_id = server.next_session_id.fetch_add(1, Ordering::Relaxed);
    let session_dir = server.sessions_root.join(format!("s-{session_id}-{}", peer.pid));
    let Ok(store) = SessionStore::new(session_dir) else {
        let _ = stream.shutdown(Shutdown::Both);
        return;
    };
    let session = Arc::new(ClientSession {
        id: session_id,
        peer,
        client_name: Mutex::new("unknown".into()),
        client_version: Mutex::new(String::new()),
        authorized: AtomicBool::new(false),
        library_session_allowed: AtomicBool::new(false),
        disconnected: AtomicBool::new(false),
        connected_at: unix_now(),
        store,
        writer: Mutex::new(writer),
        in_flight: Mutex::new(HashMap::new()),
    });
    server.sessions.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(session_id, Arc::clone(&session));
    server.delegate.on_status_changed();

    let server_clone = Arc::clone(server);
    let session_clone = Arc::clone(&session);
    let _ = thread::Builder::new()
        .name(format!("kadro-mcp-client-{session_id}"))
        .spawn(move || client_loop(&server_clone, &session_clone, stream));
}

fn client_loop(server: &Arc<McpServer>, session: &Arc<ClientSession>, mut reader: UnixStream) {
    loop {
        if server.is_shutdown() || session.disconnected.load(Ordering::SeqCst) {
            break;
        }
        let Ok(Some(frame)) = protocol::read_frame(&mut reader) else { break };
        let req = match Request::from_json(&frame) {
            Ok(req) => req,
            Err(err) => {
                session.send_response(&Response::err(0, error_code::INVALID_PARAMS, err));
                continue;
            }
        };

        if req.method == "cancel" {
            handle_cancel(server, session, &req);
            continue;
        }
        if req.method == "hello" {
            let response = handle_hello(server, session, &req);
            let ok = response.result.is_ok();
            session.send_response(&response);
            if !ok {
                break;
            }
            continue;
        }
        if !session.authorized.load(Ordering::SeqCst) {
            session.send_response(&Response::err(
                req.id,
                error_code::UNAUTHORIZED,
                "Client session is not authorized. Send 'hello' first.",
            ));
            continue;
        }

        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut map = session.in_flight.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if map.len() >= MAX_IN_FLIGHT_PER_CLIENT {
                session.send_response(&Response::err(
                    req.id,
                    error_code::CONFLICT,
                    "Too many concurrent requests on this MCP session.",
                ));
                continue;
            }
            map.insert(req.id, Arc::clone(&cancel));
        }

        let server_bg = Arc::clone(server);
        let session_bg = Arc::clone(session);
        output::in_background(move || {
            let response = if server_bg.is_shutdown() || session_bg.disconnected.load(Ordering::SeqCst) {
                Response::err(req.id, error_code::MCP_DISABLED, "MCP integration is disabled")
            } else {
                mcp_ops::dispatch(&server_bg, &session_bg, &req, &cancel)
            };
            session_bg.in_flight.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&req.id);
            session_bg.send_response(&response);
        });
    }
    server.remove_session(session.id);
}

fn handle_cancel(server: &McpServer, session: &ClientSession, req: &Request) {
    let Some(target_id) = req.params.get_u64("target_id") else {
        session.send_response(&Response::err(req.id, error_code::INVALID_PARAMS, "cancel requires numeric target_id"));
        return;
    };
    let found = {
        let map = session.in_flight.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        map.get(&target_id).cloned()
    };
    if let Some(flag) = found {
        flag.store(true, Ordering::SeqCst);
        server.delegate.cancel_active_ui();
    }
    session.send_response(&Response::ok(req.id, JsonValue::object(vec![("cancelled", JsonValue::Bool(true))])));
}

fn handle_hello(server: &McpServer, session: &ClientSession, req: &Request) -> Response {
    let version = req.params.get_u64("protocol_version").unwrap_or(0);
    if version != PROTOCOL_VERSION {
        return Response::err(
            req.id,
            error_code::INVALID_PARAMS,
            format!("Unsupported IPC protocol version {version}; expected {PROTOCOL_VERSION}"),
        );
    }
    let client_name = req
        .params
        .get_str("client_name")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .chars()
        .take(120)
        .collect::<String>();
    let client_version =
        req.params.get_str("client_version").map(str::trim).unwrap_or("").chars().take(64).collect::<String>();
    *session.client_name.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = client_name.clone();
    *session.client_version.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = client_version.clone();

    if server.is_trusted(&client_name, &session.peer) {
        session.authorized.store(true, Ordering::SeqCst);
        server.delegate.on_status_changed();
        return Response::ok(
            req.id,
            JsonValue::object(vec![
                ("protocol_version", JsonValue::from(PROTOCOL_VERSION)),
                ("kadro_version", JsonValue::from(env!("CARGO_PKG_VERSION"))),
                ("session_id", JsonValue::from(session.id)),
                ("authorized", JsonValue::Bool(true)),
            ]),
        );
    }

    let allow_persistent = !session.peer.has_generic_parent()
        && session.peer.executable_path.is_some()
        && session.peer.parent_path.is_some();
    let cancel = Arc::new(AtomicBool::new(false));
    session.in_flight.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(req.id, Arc::clone(&cancel));
    let decision =
        server.delegate.authorize_client(&client_name, &client_version, &session.peer, allow_persistent, &cancel);
    session.in_flight.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&req.id);

    if server.is_shutdown() || session.disconnected.load(Ordering::SeqCst) {
        return Response::err(req.id, error_code::MCP_DISABLED, "MCP integration was disabled");
    }

    match decision {
        ClientAuthDecision::AllowSession => {
            session.authorized.store(true, Ordering::SeqCst);
            server.delegate.on_status_changed();
        }
        ClientAuthDecision::AllowAlways => {
            server.save_trusted(&client_name, &session.peer);
            session.authorized.store(true, Ordering::SeqCst);
            server.delegate.on_status_changed();
        }
        ClientAuthDecision::Deny => {
            return Response::err(
                req.id,
                error_code::UNAUTHORIZED,
                format!("User denied MCP access for client \"{client_name}\"."),
            );
        }
    }

    Response::ok(
        req.id,
        JsonValue::object(vec![
            ("protocol_version", JsonValue::from(PROTOCOL_VERSION)),
            ("kadro_version", JsonValue::from(env!("CARGO_PKG_VERSION"))),
            ("session_id", JsonValue::from(session.id)),
            ("authorized", JsonValue::Bool(true)),
        ]),
    )
}

fn create_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0i32; 2];
    // SAFETY: `fds` is a valid 2-element `c_int` array.
    if unsafe { pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `pipe` returned two newly allocated open file descriptors.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

// --- Global singleton lifecycle for Kadro.app ---

struct GlobalMcp {
    server: Option<Arc<McpServer>>,
    last_error: Option<String>,
}

static GLOBAL: Mutex<GlobalMcp> = Mutex::new(GlobalMcp { server: None, last_error: None });

/// Starts the global MCP IPC server if it is not already running.
pub fn start() {
    let mut guard = GLOBAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.server.is_some() {
        return;
    }
    let socket_path = security::default_socket_path();
    let sessions_root = security::default_mcp_dir().join("sessions");
    match McpServer::start_with(socket_path, sessions_root, Arc::new(AppKitDelegate), Arc::new(DefaultsTrustedStore)) {
        Ok(server) => {
            guard.server = Some(server);
            guard.last_error = None;
        }
        Err(err) => {
            eprintln!("kadro: failed to start MCP IPC server: {err}");
            guard.last_error = Some(err);
        }
    }
}

/// Stops the global MCP IPC server and terminates all active sessions.
pub fn stop() {
    let server = {
        let mut guard = GLOBAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.last_error = None;
        guard.server.take()
    };
    if let Some(server) = server {
        server.stop();
    }
}

/// Revokes all trusted MCP client permissions and disconnects active sessions.
pub fn revoke_all() {
    let server = GLOBAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner).server.clone();
    if let Some(server) = server {
        server.revoke_all();
    } else {
        DefaultsTrustedStore.save(&[]);
        crate::prefs::refresh_mcp_status();
    }
}

/// Returns the current MCP status snapshot for the Settings window.
pub fn status() -> McpStatus {
    let guard = GLOBAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(server) = &guard.server {
        return server.status();
    }
    McpStatus {
        running: false,
        socket_path: security::default_socket_path(),
        last_error: guard.last_error.clone(),
        connected_clients: Vec::new(),
        trusted_client_count: DefaultsTrustedStore.load().len(),
    }
}

/// Best-effort default path for the optional `kadro-mcp` binary when generating config snippets.
pub fn suggested_binary_path() -> String {
    let candidates = ["/opt/homebrew/bin/kadro-mcp", "/usr/local/bin/kadro-mcp"];
    for candidate in candidates {
        if Path::new(candidate).is_file() {
            return candidate.to_string();
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(sibling) = exe.parent().map(|dir| dir.join("kadro-mcp"))
        && sibling.is_file()
    {
        return sibling.to_string_lossy().into_owned();
    }
    "/usr/local/bin/kadro-mcp".to_string()
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::AtomicUsize;

    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use objc2_core_graphics::{CGBitmapContextCreate, CGBitmapContextCreateImage, CGColorSpace};

    use super::*;
    use crate::settings::{LinkExpiry, LinkKind};

    struct MemoryTrustedStore(Mutex<Vec<TrustedClient>>);

    impl MemoryTrustedStore {
        fn new() -> Arc<Self> {
            Arc::new(MemoryTrustedStore(Mutex::new(Vec::new())))
        }
    }

    impl TrustedStore for MemoryTrustedStore {
        fn load(&self) -> Vec<TrustedClient> {
            self.0.lock().unwrap().clone()
        }

        fn save(&self, clients: &[TrustedClient]) {
            *self.0.lock().unwrap() = clients.to_vec();
        }
    }

    struct MockDelegate {
        auth_decision: Mutex<ClientAuthDecision>,
        auth_calls: AtomicUsize,
        silent_confirm: AtomicBool,
        library_decision: Mutex<LibraryAccessDecision>,
        library_prompts: AtomicUsize,
        upload_confirm: AtomicBool,
        upload_enabled: AtomicBool,
        upload_storage: Mutex<upload::Storage>,
        screen_recording: AtomicBool,
        accessibility: AtomicBool,
        has_last_area: AtomicBool,
        library_enabled: AtomicBool,
        library_entries: Mutex<Vec<library::Entry>>,
        screenshots_dir: PathBuf,
        capture_fixture: Mutex<Vec<u8>>,
        capture_delay_ms: AtomicU64,
        capture_active: AtomicBool,
        ui_cancelled: AtomicBool,
    }

    impl MockDelegate {
        fn new(screenshots_dir: PathBuf) -> Arc<Self> {
            let unconfigured = upload::Storage {
                endpoint: String::new(),
                region: "us-east-1".into(),
                bucket: String::new(),
                prefix: String::new(),
                public_url: String::new(),
                access_key: String::new(),
                secret_key: String::new(),
                links: LinkKind::Presigned,
                expiry: LinkExpiry::Day,
            };
            Arc::new(MockDelegate {
                auth_decision: Mutex::new(ClientAuthDecision::AllowSession),
                auth_calls: AtomicUsize::new(0),
                silent_confirm: AtomicBool::new(true),
                library_decision: Mutex::new(LibraryAccessDecision::AllowSession),
                library_prompts: AtomicUsize::new(0),
                upload_confirm: AtomicBool::new(false),
                upload_enabled: AtomicBool::new(false),
                upload_storage: Mutex::new(unconfigured),
                screen_recording: AtomicBool::new(true),
                accessibility: AtomicBool::new(true),
                has_last_area: AtomicBool::new(true),
                library_enabled: AtomicBool::new(true),
                library_entries: Mutex::new(Vec::new()),
                screenshots_dir,
                capture_fixture: Mutex::new(include_bytes!("../tests/fixtures/english.png").to_vec()),
                capture_delay_ms: AtomicU64::new(0),
                capture_active: AtomicBool::new(false),
                ui_cancelled: AtomicBool::new(false),
            })
        }
    }

    impl McpDelegate for MockDelegate {
        fn authorize_client(
            &self,
            _client_name: &str,
            _client_version: &str,
            _peer: &PeerIdentity,
            _allow_persistent: bool,
            _cancel: &AtomicBool,
        ) -> ClientAuthDecision {
            self.auth_calls.fetch_add(1, Ordering::SeqCst);
            *self.auth_decision.lock().unwrap()
        }

        fn confirm_silent_capture(&self, _client_name: &str, _description: &str, _cancel: &AtomicBool) -> bool {
            self.silent_confirm.load(Ordering::SeqCst)
        }

        fn confirm_library_access(
            &self,
            _client_name: &str,
            _action: &str,
            _cancel: &AtomicBool,
        ) -> LibraryAccessDecision {
            self.library_prompts.fetch_add(1, Ordering::SeqCst);
            *self.library_decision.lock().unwrap()
        }

        fn confirm_upload(&self, _client_name: &str, _summary: &str, _cancel: &AtomicBool) -> bool {
            self.upload_confirm.load(Ordering::SeqCst)
        }

        fn screen_recording_granted(&self) -> bool {
            self.screen_recording.load(Ordering::SeqCst)
        }

        fn accessibility_granted(&self) -> bool {
            self.accessibility.load(Ordering::SeqCst)
        }

        fn has_last_area(&self) -> bool {
            self.has_last_area.load(Ordering::SeqCst)
        }

        fn library_enabled(&self) -> bool {
            self.library_enabled.load(Ordering::SeqCst)
        }

        fn library_entries(&self) -> Vec<library::Entry> {
            self.library_entries.lock().unwrap().clone()
        }

        fn screenshots_dir(&self) -> PathBuf {
            self.screenshots_dir.clone()
        }

        fn upload_enabled(&self) -> bool {
            self.upload_enabled.load(Ordering::SeqCst)
        }

        fn upload_storage(&self) -> upload::Storage {
            let s = self.upload_storage.lock().unwrap();
            upload::Storage {
                endpoint: s.endpoint.clone(),
                region: s.region.clone(),
                bucket: s.bucket.clone(),
                prefix: s.prefix.clone(),
                public_url: s.public_url.clone(),
                access_key: s.access_key.clone(),
                secret_key: s.secret_key.clone(),
                links: s.links,
                expiry: s.expiry,
            }
        }

        fn run_capture(&self, _request: CaptureRequest, cancel: &AtomicBool) -> Result<CapturedFrame, IpcError> {
            if !self.screen_recording_granted() {
                return Err(IpcError::new(
                    error_code::PERMISSION_DENIED,
                    "Kadro does not have macOS Screen Recording permission.",
                ));
            }
            if self.capture_active.swap(true, Ordering::SeqCst) {
                return Err(IpcError::new(error_code::CAPTURE_IN_PROGRESS, "Another capture is already in progress."));
            }
            let delay = self.capture_delay_ms.load(Ordering::SeqCst);
            let steps = delay / 20;
            for _ in 0..steps {
                if cancel.load(Ordering::SeqCst) {
                    self.capture_active.store(false, Ordering::SeqCst);
                    return Err(IpcError::new(error_code::USER_CANCELLED, "Capture was cancelled"));
                }
                thread::sleep(Duration::from_millis(20));
            }
            self.capture_active.store(false, Ordering::SeqCst);
            if cancel.load(Ordering::SeqCst) {
                return Err(IpcError::new(error_code::USER_CANCELLED, "Capture was cancelled"));
            }
            let bytes = self.capture_fixture.lock().unwrap().clone();
            let (image, scale) = output::decode(&bytes).expect("valid test fixture");
            let w = CGImage::width(Some(&image)) as f64;
            let h = CGImage::height(Some(&image)) as f64;
            Ok(CapturedFrame {
                image,
                scale,
                shot: capture::Shot {
                    kind: capture::Kind::Region,
                    global_rect: CGRect::new(CGPoint::ZERO, CGSize::new(w, h)),
                    app: "TestApp".into(),
                },
            })
        }

        fn render_annotated(
            &self,
            work: Box<dyn FnOnce() -> Option<CFRetained<CGImage>> + Send>,
        ) -> Option<CFRetained<CGImage>> {
            work()
        }

        fn cancel_active_ui(&self) {
            self.ui_cancelled.store(true, Ordering::SeqCst);
        }

        fn on_status_changed(&self) {}
    }

    fn temp_workspace(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kmcp-{label}-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos() % 1_000_000_000
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn start_test_server(
        label: &str,
    ) -> (PathBuf, PathBuf, Arc<MockDelegate>, Arc<MemoryTrustedStore>, Arc<McpServer>) {
        let root = temp_workspace(label);
        let shots = root.join("shots");
        std::fs::create_dir_all(&shots).unwrap();
        let sock = root.join("m/k.sock");
        let sessions = root.join("m/s");
        let delegate = MockDelegate::new(shots);
        let trust = MemoryTrustedStore::new();
        let delegate_dyn: Arc<dyn McpDelegate> = Arc::clone(&delegate) as Arc<dyn McpDelegate>;
        let trust_dyn: Arc<dyn TrustedStore> = Arc::clone(&trust) as Arc<dyn TrustedStore>;
        let server = McpServer::start_with(sock.clone(), sessions, delegate_dyn, trust_dyn).unwrap();
        (root, sock, delegate, trust, server)
    }

    fn rpc(stream: &mut UnixStream, id: u64, method: &str, params: JsonValue) -> Response {
        let req = Request { id, method: method.into(), params };
        protocol::write_frame(stream, &req.to_json()).unwrap();
        let frame = protocol::read_frame(stream).unwrap().expect("expected response frame");
        Response::from_json(&frame).unwrap()
    }

    fn hello(stream: &mut UnixStream, name: &str) -> Response {
        rpc(
            stream,
            1,
            "hello",
            JsonValue::object(vec![
                ("protocol_version", JsonValue::from(PROTOCOL_VERSION)),
                ("client_name", JsonValue::from(name)),
                ("client_version", JsonValue::from("1.0.0")),
            ]),
        )
    }

    fn pattern_png(width: usize, height: usize) -> Vec<u8> {
        let mut pixels: Vec<u32> =
            (0..width * height).map(|i| 0xff00_0000 | ((i as u32).wrapping_mul(2_654_435_761) >> 8)).collect();
        let space = CGColorSpace::new_device_rgb();
        // SAFETY: `pixels` outlives the bitmap context and holds `width * height * 4` bytes.
        let ctx = unsafe {
            CGBitmapContextCreate(
                pixels.as_mut_ptr().cast(),
                width,
                height,
                8,
                width * 4,
                space.as_deref(),
                objc2_core_graphics::CGImageAlphaInfo::NoneSkipFirst.0
                    | objc2_core_graphics::CGImageByteOrderInfo::Order32Little.0,
            )
        }
        .unwrap();
        let img = CGBitmapContextCreateImage(Some(&ctx)).unwrap();
        output::encode_png(&img, 1.0).unwrap()
    }

    #[test]
    fn authorization_denial_and_revocation_control_session_access() {
        let (root, sock, delegate, trust, server) = start_test_server("auth");

        // Request before hello is rejected.
        let mut unauth = UnixStream::connect(&sock).unwrap();
        let resp = rpc(&mut unauth, 1, "get_status", JsonValue::Object(Vec::new()));
        assert_eq!(resp.result.unwrap_err().code, error_code::UNAUTHORIZED);
        drop(unauth);

        // Denied client receives unauthorized and connection closes.
        *delegate.auth_decision.lock().unwrap() = ClientAuthDecision::Deny;
        let mut denied = UnixStream::connect(&sock).unwrap();
        let resp = hello(&mut denied, "rogue-client");
        assert_eq!(resp.result.unwrap_err().code, error_code::UNAUTHORIZED);
        assert_eq!(protocol::read_frame(&mut denied).unwrap(), None);

        // Approved client connects, appears in status, and persists trust on AllowAlways.
        *delegate.auth_decision.lock().unwrap() = ClientAuthDecision::AllowAlways;
        let auth_before = delegate.auth_calls.load(Ordering::SeqCst);
        let mut allowed = UnixStream::connect(&sock).unwrap();
        assert!(hello(&mut allowed, "claude-code").result.is_ok());
        assert_eq!(delegate.auth_calls.load(Ordering::SeqCst), auth_before + 1);
        assert_eq!(server.status().connected_clients.len(), 1);
        assert_eq!(server.status().connected_clients[0].client_name, "claude-code");
        assert_eq!(server.status().trusted_client_count, 1);

        // Second connection from the same peer + client_name is auto-authorized without re-prompting.
        let mut second = UnixStream::connect(&sock).unwrap();
        assert!(hello(&mut second, "claude-code").result.is_ok());
        assert_eq!(delegate.auth_calls.load(Ordering::SeqCst), auth_before + 1);
        assert_eq!(server.status().connected_clients.len(), 2);

        // Revoking permissions clears persisted trust and disconnects every active session.
        server.revoke_all();
        assert!(trust.load().is_empty());
        assert_eq!(server.status().trusted_client_count, 0);
        assert!(server.status().connected_clients.is_empty());
        assert!(protocol::read_frame(&mut allowed).unwrap_or(None).is_none());
        assert!(protocol::read_frame(&mut second).unwrap_or(None).is_none());

        // Reconnecting after revoke prompts again.
        let mut after_revoke = UnixStream::connect(&sock).unwrap();
        assert!(hello(&mut after_revoke, "claude-code").result.is_ok());
        assert_eq!(delegate.auth_calls.load(Ordering::SeqCst), auth_before + 2);

        server.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn disabling_mcp_during_active_session_terminates_client_and_cleans_socket() {
        let (root, sock, delegate, _trust, server) = start_test_server("disable");
        delegate.capture_delay_ms.store(3000, Ordering::SeqCst);

        let mut client = UnixStream::connect(&sock).unwrap();
        assert!(hello(&mut client, "codex").result.is_ok());
        protocol::write_frame(
            &mut client,
            &Request { id: 2, method: "capture_region".into(), params: JsonValue::Object(Vec::new()) }.to_json(),
        )
        .unwrap();

        thread::sleep(Duration::from_millis(80));
        server.stop();

        assert!(!sock.exists());
        assert!(!server.status().running);
        assert!(delegate.ui_cancelled.load(Ordering::SeqCst));
        let next = protocol::read_frame(&mut client);
        assert!(matches!(next, Ok(None) | Err(_)));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_screen_recording_permission_reports_status_and_refuses_capture() {
        let (root, sock, delegate, _trust, server) = start_test_server("perms");
        delegate.screen_recording.store(false, Ordering::SeqCst);
        delegate.accessibility.store(false, Ordering::SeqCst);

        let mut client = UnixStream::connect(&sock).unwrap();
        assert!(hello(&mut client, "claude-code").result.is_ok());

        let status = rpc(&mut client, 2, "get_status", JsonValue::Object(Vec::new())).result.unwrap();
        assert_eq!(status.get("permissions").and_then(|p| p.get_bool("screen_recording")), Some(false));
        assert_eq!(status.get("permissions").and_then(|p| p.get_bool("accessibility")), Some(false));

        let err = rpc(&mut client, 3, "capture_region", JsonValue::Object(Vec::new())).result.unwrap_err();
        assert_eq!(err.code, error_code::PERMISSION_DENIED);

        server.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn silent_capture_library_and_upload_require_explicit_confirmation() {
        let (root, sock, delegate, _trust, server) = start_test_server("confirm");
        delegate.silent_confirm.store(false, Ordering::SeqCst);
        *delegate.library_decision.lock().unwrap() = LibraryAccessDecision::Deny;
        delegate.upload_enabled.store(true, Ordering::SeqCst);
        *delegate.upload_storage.lock().unwrap() = upload::Storage {
            endpoint: "https://s3.example.com".into(),
            region: "auto".into(),
            bucket: "shots".into(),
            prefix: String::new(),
            public_url: String::new(),
            access_key: "AKIA_TEST".into(),
            secret_key: "SECRET_TEST".into(),
            links: LinkKind::Presigned,
            expiry: LinkExpiry::Day,
        };

        let mut client = UnixStream::connect(&sock).unwrap();
        assert!(hello(&mut client, "codex").result.is_ok());

        // Non-interactive captures are denied when user declines.
        assert_eq!(
            rpc(&mut client, 2, "capture_screen", JsonValue::Object(Vec::new())).result.unwrap_err().code,
            error_code::USER_CANCELLED
        );
        assert_eq!(
            rpc(&mut client, 3, "capture_repeat", JsonValue::Object(Vec::new())).result.unwrap_err().code,
            error_code::USER_CANCELLED
        );

        // Library search denied when user declines.
        assert_eq!(
            rpc(&mut client, 4, "search_library", JsonValue::Object(Vec::new())).result.unwrap_err().code,
            error_code::USER_CANCELLED
        );

        // Capture interactively to obtain a session image_id, then attempt upload while confirm_upload = false.
        let cap =
            rpc(&mut client, 5, "capture_region", JsonValue::object(vec![("include_image", JsonValue::Bool(false))]))
                .result
                .unwrap();
        let img_id = cap.get_str("image_id").unwrap().to_string();
        let upload_err = rpc(
            &mut client,
            6,
            "upload_image",
            JsonValue::object(vec![("image_id", JsonValue::from(img_id.as_str()))]),
        )
        .result
        .unwrap_err();
        assert_eq!(upload_err.code, error_code::USER_CANCELLED);
        // Ensure no Keychain secret leaks in status or error responses.
        let status = rpc(&mut client, 7, "get_status", JsonValue::Object(Vec::new())).result.unwrap().to_json_string();
        assert!(!status.contains("AKIA_TEST") && !status.contains("SECRET_TEST"));

        server.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn concurrent_captures_reject_second_and_cancel_aborts_in_flight_capture() {
        let (root, sock, delegate, _trust, server) = start_test_server("concurrent");
        delegate.capture_delay_ms.store(2000, Ordering::SeqCst);

        let mut c1 = UnixStream::connect(&sock).unwrap();
        let mut c2 = UnixStream::connect(&sock).unwrap();
        assert!(hello(&mut c1, "client-1").result.is_ok());
        assert!(hello(&mut c2, "client-2").result.is_ok());

        // Start capture on c1 without blocking for its reply yet.
        protocol::write_frame(
            &mut c1,
            &Request { id: 10, method: "capture_region".into(), params: JsonValue::Object(Vec::new()) }.to_json(),
        )
        .unwrap();
        thread::sleep(Duration::from_millis(60));

        // Second concurrent capture from c2 immediately receives capture_in_progress.
        let conflict = rpc(&mut c2, 11, "capture_region", JsonValue::Object(Vec::new())).result.unwrap_err();
        assert_eq!(conflict.code, error_code::CAPTURE_IN_PROGRESS);

        // Cancel capture id 10 over c1 while it is still running.
        protocol::write_frame(
            &mut c1,
            &Request {
                id: 12,
                method: "cancel".into(),
                params: JsonValue::object(vec![("target_id", JsonValue::from(10u64))]),
            }
            .to_json(),
        )
        .unwrap();

        let mut saw_cancel_ack = false;
        let mut saw_cancelled_capture = false;
        for _ in 0..2 {
            let resp = Response::from_json(&protocol::read_frame(&mut c1).unwrap().unwrap()).unwrap();
            match resp.id {
                12 => saw_cancel_ack = resp.result.is_ok(),
                10 => saw_cancelled_capture = resp.result.unwrap_err().code == error_code::USER_CANCELLED,
                other => panic!("unexpected response id {other}"),
            }
        }
        assert!(saw_cancel_ack && saw_cancelled_capture);
        assert!(delegate.ui_cancelled.load(Ordering::SeqCst));

        server.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ocr_qr_library_editing_redaction_and_safe_save_work_end_to_end() {
        let (root, sock, delegate, _trust, server) = start_test_server("e2e");

        // Prepare library entries inside screenshots_dir + an illegal symlink escape entry.
        let shot_inside = delegate.screenshots_dir.join("Invoice 2026.png");
        std::fs::write(&shot_inside, include_bytes!("../tests/fixtures/english.png")).unwrap();
        let secret_outside = root.join("outside.png");
        std::fs::write(&secret_outside, include_bytes!("../tests/fixtures/english.png")).unwrap();
        let symlink_escape = delegate.screenshots_dir.join("escape.png");
        std::os::unix::fs::symlink(&secret_outside, &symlink_escape).unwrap();

        *delegate.library_entries.lock().unwrap() = vec![
            library::Entry {
                path: shot_inside.clone(),
                modified: 1_767_225_600,
                recognized: true,
                text: "The quick brown fox invoice".into(),
            },
            library::Entry {
                path: symlink_escape.clone(),
                modified: 1_767_225_601,
                recognized: true,
                text: "escaped secret".into(),
            },
        ];

        let mut client = UnixStream::connect(&sock).unwrap();
        assert!(hello(&mut client, "claude-code").result.is_ok());

        // 1. Search library: symlink escape entry is excluded; AllowSession prompts only once.
        let search = rpc(&mut client, 2, "search_library", JsonValue::object(vec![("query", JsonValue::from("fox"))]))
            .result
            .unwrap();
        assert_eq!(search.get_u64("count"), Some(1));
        let lib_id = search.get("items").unwrap().as_array().unwrap()[0].get_str("id").unwrap().to_string();
        assert!(lib_id.starts_with("lib_"));
        assert_eq!(delegate.library_prompts.load(Ordering::SeqCst), 1);

        // 2. Get screenshot by id + verify OCR and image info without re-prompting.
        let got = rpc(
            &mut client,
            3,
            "get_screenshot",
            JsonValue::object(vec![
                ("id", JsonValue::from(lib_id.as_str())),
                ("max_dimension", JsonValue::from(128u64)),
            ]),
        )
        .result
        .unwrap();
        assert!(got.get_str("image_base64").is_some());
        assert!(got.get_u64("transport_width").unwrap() <= 128);
        assert_eq!(delegate.library_prompts.load(Ordering::SeqCst), 1);

        let ocr = rpc(
            &mut client,
            4,
            "recognize_text",
            JsonValue::object(vec![
                ("image_id", JsonValue::from(lib_id.as_str())),
                ("language", JsonValue::from("en-US")),
                ("single_line", JsonValue::Bool(true)),
            ]),
        )
        .result
        .unwrap();
        assert!(ocr.get_str("text").unwrap().contains("quick brown fox"));

        let info = rpc(
            &mut client,
            5,
            "get_image_info",
            JsonValue::object(vec![("image_id", JsonValue::from(lib_id.as_str()))]),
        )
        .result
        .unwrap();
        assert_eq!(info.get_str("format"), Some("png"));
        assert!(info.get_u64("width").unwrap() > 0);

        // 3. Reject arbitrary filesystem path as image_id.
        let bad_id = rpc(
            &mut client,
            6,
            "get_image_info",
            JsonValue::object(vec![("image_id", JsonValue::from("/etc/passwd"))]),
        )
        .result
        .unwrap_err();
        assert_eq!(bad_id.code, error_code::INVALID_PARAMS);

        // 4. QR code recognition on captured QR fixture.
        *delegate.capture_fixture.lock().unwrap() = include_bytes!("../tests/fixtures/qr.png").to_vec();
        let qr_cap =
            rpc(&mut client, 7, "capture_region", JsonValue::object(vec![("include_image", JsonValue::Bool(false))]))
                .result
                .unwrap();
        let qr_id = qr_cap.get_str("image_id").unwrap().to_string();
        let codes = rpc(
            &mut client,
            8,
            "recognize_codes",
            JsonValue::object(vec![("image_id", JsonValue::from(qr_id.as_str()))]),
        )
        .result
        .unwrap();
        assert_eq!(codes.get_u64("count"), Some(1));
        assert_eq!(
            codes.get("codes").unwrap().as_array().unwrap()[0].get_str("payload"),
            Some("https://github.com/binido/Kadro")
        );

        // 5. Crop, resize, annotate, solid redact, and safe save on synthetic 64x40 image.
        *delegate.capture_fixture.lock().unwrap() = pattern_png(64, 40);
        let pat_cap =
            rpc(&mut client, 9, "capture_region", JsonValue::object(vec![("include_image", JsonValue::Bool(false))]))
                .result
                .unwrap();
        let pat_id = pat_cap.get_str("image_id").unwrap().to_string();

        let cropped = rpc(
            &mut client,
            10,
            "crop_image",
            JsonValue::object(vec![
                ("image_id", JsonValue::from(pat_id.as_str())),
                ("x", JsonValue::from(4.0)),
                ("y", JsonValue::from(6.0)),
                ("width", JsonValue::from(24.0)),
                ("height", JsonValue::from(16.0)),
                ("include_image", JsonValue::Bool(false)),
            ]),
        )
        .result
        .unwrap();
        assert_eq!((cropped.get_u64("width"), cropped.get_u64("height")), (Some(24), Some(16)));
        let crop_id = cropped.get_str("image_id").unwrap().to_string();

        let resized = rpc(
            &mut client,
            11,
            "resize_image",
            JsonValue::object(vec![
                ("image_id", JsonValue::from(crop_id.as_str())),
                ("width", JsonValue::from(48u64)),
                ("include_image", JsonValue::Bool(false)),
            ]),
        )
        .result
        .unwrap();
        assert_eq!((resized.get_u64("width"), resized.get_u64("height")), (Some(48), Some(32)));

        let annotated = rpc(
            &mut client,
            12,
            "annotate_image",
            JsonValue::object(vec![
                ("image_id", JsonValue::from(pat_id.as_str())),
                (
                    "annotations",
                    JsonValue::Array(vec![JsonValue::object(vec![
                        ("tool", JsonValue::from("rect")),
                        ("x", JsonValue::from(5.0)),
                        ("y", JsonValue::from(5.0)),
                        ("x2", JsonValue::from(30.0)),
                        ("y2", JsonValue::from(20.0)),
                        ("color", JsonValue::from("#3366CC")),
                        ("size", JsonValue::from("m")),
                    ])]),
                ),
                ("include_image", JsonValue::Bool(false)),
            ]),
        )
        .result
        .unwrap();
        assert_eq!(annotated.get_u64("width"), Some(64));

        let redacted = rpc(
            &mut client,
            13,
            "redact_image",
            JsonValue::object(vec![
                ("image_id", JsonValue::from(pat_id.as_str())),
                (
                    "regions",
                    JsonValue::Array(vec![JsonValue::object(vec![
                        ("x", JsonValue::from(8.0)),
                        ("y", JsonValue::from(6.0)),
                        ("width", JsonValue::from(20.0)),
                        ("height", JsonValue::from(14.0)),
                    ])]),
                ),
                ("mode", JsonValue::from("solid")),
                ("include_image", JsonValue::Bool(true)),
            ]),
        )
        .result
        .unwrap();
        let redacted_id = redacted.get_str("image_id").unwrap().to_string();
        let redacted_png = kadro_ipc::base64::decode(redacted.get_str("image_base64").unwrap()).unwrap();
        let (redacted_img, _) = output::decode(&redacted_png).unwrap();
        // Verify solid redaction left a single uniform color inside the redacted box.
        let mut rgba = vec![0u32; 64 * 40];
        let space = CGColorSpace::new_device_rgb();
        // SAFETY: `rgba` holds 64*40 4-byte pixels for the duration of the bitmap context.
        let ctx = unsafe {
            CGBitmapContextCreate(
                rgba.as_mut_ptr().cast(),
                64,
                40,
                8,
                64 * 4,
                space.as_deref(),
                objc2_core_graphics::CGImageAlphaInfo::NoneSkipFirst.0
                    | objc2_core_graphics::CGImageByteOrderInfo::Order32Little.0,
            )
        }
        .unwrap();
        objc2_core_graphics::CGContext::draw_image(
            Some(&ctx),
            CGRect::new(CGPoint::ZERO, CGSize::new(64.0, 40.0)),
            Some(&redacted_img),
        );
        drop(ctx);
        let first_redacted = rgba[6 * 64 + 8];
        for y in 6..20 {
            for x in 8..28 {
                assert_eq!(rgba[y * 64 + x], first_redacted, "pixel ({x},{y}) not solidly redacted");
            }
        }

        // 6. Save rejects traversal and writes safely inside screenshots_dir without following planted symlinks.
        let bad_save = rpc(
            &mut client,
            14,
            "save_image",
            JsonValue::object(vec![
                ("image_id", JsonValue::from(redacted_id.as_str())),
                ("filename", JsonValue::from("../escape")),
            ]),
        )
        .result
        .unwrap_err();
        assert_eq!(bad_save.code, error_code::INVALID_PARAMS);

        let victim = root.join("victim.png");
        std::os::unix::fs::symlink(&victim, delegate.screenshots_dir.join("export.png")).unwrap();
        let saved = rpc(
            &mut client,
            15,
            "save_image",
            JsonValue::object(vec![
                ("image_id", JsonValue::from(redacted_id.as_str())),
                ("filename", JsonValue::from("export")),
                ("format", JsonValue::from("png")),
                ("add_to_library", JsonValue::Bool(false)),
            ]),
        )
        .result
        .unwrap();
        let saved_path = PathBuf::from(saved.get_str("saved_path").unwrap());
        assert!(saved_path.starts_with(delegate.screenshots_dir.canonicalize().unwrap()));
        assert!(!victim.exists());
        assert!(saved_path.exists());

        server.stop();
        let _ = std::fs::remove_dir_all(&root);
    }
}
