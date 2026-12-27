//! Socket directory hardening, macOS peer credential inspection, and file path safety checks.

use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::RawFd;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

/// macOS `SOL_LOCAL` socket option level from `<sys/un.h>`.
const SOL_LOCAL: i32 = 0;
/// macOS `LOCAL_PEERPID` socket option from `<sys/un.h>`.
const LOCAL_PEERPID: i32 = 0x002;
/// macOS `PROC_PIDT_SHORTBSDINFO` flavor from `<sys/proc_info.h>`.
const PROC_PIDT_SHORTBSDINFO: i32 = 13;
/// macOS `PROC_PIDPATHINFO_MAXSIZE` (4 * MAXPATHLEN) from `<sys/proc_info.h>`.
const PROC_PIDPATHINFO_MAXSIZE: usize = 4096;
/// macOS `O_NONBLOCK` from `<sys/fcntl.h>`.
const O_NONBLOCK: i32 = 0x0004;
/// macOS `O_NOFOLLOW` from `<sys/fcntl.h>`.
const O_NOFOLLOW: i32 = 0x0100;
/// macOS `O_CLOEXEC` from `<sys/fcntl.h>`.
const O_CLOEXEC: i32 = 0x0100_0000;
/// Maximum `sun_path` byte length on macOS (104 bytes minus NUL terminator).
const MAX_UNIX_SOCKET_PATH: usize = 103;

/// Kernel `struct proc_bsdshortinfo` layout from `<sys/proc_info.h>`.
#[repr(C)]
struct ProcBsdShortInfo {
    pbsi_pid: u32,
    pbsi_ppid: u32,
    pbsi_pgid: u32,
    pbsi_status: u32,
    pbsi_comm: [u8; 16],
    pbsi_flags: u32,
    pbsi_uid: u32,
    pbsi_gid: u32,
    pbsi_ruid: u32,
    pbsi_rgid: u32,
    pbsi_svuid: u32,
    pbsi_svgid: u32,
    pbsi_rfu: u32,
}

unsafe extern "C" {
    fn geteuid() -> u32;
    fn getpeereid(fd: i32, euid: *mut u32, egid: *mut u32) -> i32;
    fn getsockopt(socket: i32, level: i32, option_name: i32, option_value: *mut c_void, option_len: *mut u32) -> i32;
    fn proc_pidpath(pid: i32, buffer: *mut c_void, buffersize: u32) -> i32;
    fn proc_pidinfo(pid: i32, flavor: i32, arg: u64, buffer: *mut c_void, buffersize: i32) -> i32;
}

/// Kernel-verified identity of a local Unix socket peer and its parent process.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PeerIdentity {
    pub euid: u32,
    pub pid: i32,
    pub executable_path: Option<String>,
    pub parent_pid: Option<i32>,
    pub parent_path: Option<String>,
}

impl PeerIdentity {
    /// Whether the parent process is a generic shell or script interpreter that cannot uniquely
    /// distinguish one script from another for persistent "Always Allow" grants.
    pub fn has_generic_parent(&self) -> bool {
        let Some(path) = self.parent_path.as_deref() else {
            return true;
        };
        is_generic_interpreter_path(path)
    }

    /// Short display name for the parent process, or its path when no file name is present.
    pub fn parent_label(&self) -> String {
        self.parent_path
            .as_deref()
            .and_then(|p| Path::new(p).file_name().and_then(|n| n.to_str()))
            .map_or_else(|| "unknown".into(), str::to_string)
    }
}

/// Default private MCP runtime directory inside Application Support.
pub fn default_mcp_dir() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    home.join("Library/Application Support/Kadro/mcp")
}

/// Default Unix Domain Socket path for Kadro MCP IPC.
pub fn default_socket_path() -> PathBuf {
    default_mcp_dir().join("kadro.sock")
}

/// Returns the current effective UID.
pub fn current_euid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    unsafe { geteuid() }
}

/// Creates or verifies a private `0o700` directory owned by the current user, rejecting symlinks.
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "refusing to use symlink directory"));
        }
        if !meta.is_dir() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "path exists and is not a directory"));
        }
    } else {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    verify_private_dir(dir)
}

/// Verifies `dir` is a real directory owned by the current user with no group/other permissions.
pub fn verify_private_dir(dir: &Path) -> io::Result<()> {
    let meta = std::fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "MCP directory must be a real directory"));
    }
    if meta.uid() != current_euid() {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "MCP directory is not owned by the current user"));
    }
    if meta.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "MCP directory permissions are too open"));
    }
    Ok(())
}

/// Verifies a socket path fits macOS `sun_path`, lives inside a private `0o700` directory,
/// and is either absent or a user-owned Unix socket (never a symlink or regular file).
pub fn prepare_socket_path(socket_path: &Path) -> io::Result<()> {
    if socket_path.as_os_str().len() > MAX_UNIX_SOCKET_PATH {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("socket path exceeds macOS {MAX_UNIX_SOCKET_PATH}-byte limit"),
        ));
    }
    let dir =
        socket_path.parent().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "socket path has no parent"))?;
    ensure_private_dir(dir)?;
    if let Ok(meta) = std::fs::symlink_metadata(socket_path) {
        if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "refusing to remove non-socket file at IPC socket path",
            ));
        }
        if meta.uid() != current_euid() {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "IPC socket is not owned by the current user"));
        }
        std::fs::remove_file(socket_path)?;
    }
    Ok(())
}

/// Restricts socket permissions to owner read/write (`0o600`).
pub fn harden_socket_permissions(socket_path: &Path) -> io::Result<()> {
    std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600))
}

/// Verifies that an existing IPC socket is safe for a client to connect to:
/// private `0o700` parent directory, real Unix socket (no symlink), owned by current UID, mode `0o600`.
pub fn verify_client_socket(socket_path: &Path) -> io::Result<()> {
    let dir =
        socket_path.parent().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "socket path has no parent"))?;
    verify_private_dir(dir)?;
    let meta = std::fs::symlink_metadata(socket_path)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "IPC path is not a Unix socket"));
    }
    if meta.uid() != current_euid() {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "IPC socket is not owned by the current user"));
    }
    if meta.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "IPC socket permissions are too open"));
    }
    Ok(())
}

/// Reads kernel-verified peer credentials (EUID, PID, executable path, parent PID and path)
/// from a connected Unix domain socket file descriptor. Rejects peers from another user.
pub fn inspect_peer(fd: RawFd) -> io::Result<PeerIdentity> {
    let mut euid: u32 = u32::MAX;
    let mut egid: u32 = u32::MAX;
    // SAFETY: `euid` and `egid` are valid writable pointers for the duration of the call.
    if unsafe { getpeereid(fd, &raw mut euid, &raw mut egid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let expected = current_euid();
    if euid != expected {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("peer UID {euid} does not match current user UID {expected}"),
        ));
    }

    let mut pid: i32 = 0;
    let mut len = size_of::<i32>() as u32;
    // SAFETY: `pid` and `len` match the expected `pid_t` and `socklen_t` sizes for `LOCAL_PEERPID`.
    if unsafe { getsockopt(fd, SOL_LOCAL, LOCAL_PEERPID, (&raw mut pid).cast(), &raw mut len) } != 0 || pid <= 0 {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "failed to verify peer PID"));
    }

    let executable_path = process_path(pid);
    let parent_pid = parent_process_id(pid);
    let parent_path = parent_pid.and_then(process_path);
    Ok(PeerIdentity { euid, pid, executable_path, parent_pid, parent_path })
}

/// Resolves the executable path of `pid` through macOS `proc_pidpath`.
pub fn process_path(pid: i32) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    let mut buf = vec![0u8; PROC_PIDPATHINFO_MAXSIZE];
    // SAFETY: `buf` has length `PROC_PIDPATHINFO_MAXSIZE` and is valid for writing.
    let written = unsafe { proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if written <= 0 {
        return None;
    }
    buf.truncate(written as usize);
    String::from_utf8(buf).ok().filter(|path| !path.is_empty())
}

/// Resolves the parent PID of `pid` through macOS `proc_pidinfo(PROC_PIDT_SHORTBSDINFO)`.
pub fn parent_process_id(pid: i32) -> Option<i32> {
    if pid <= 0 {
        return None;
    }
    let mut info = std::mem::MaybeUninit::<ProcBsdShortInfo>::zeroed();
    let size = size_of::<ProcBsdShortInfo>() as i32;
    // SAFETY: `info` is a valid buffer of `size` bytes for `PROC_PIDT_SHORTBSDINFO`.
    let ret = unsafe { proc_pidinfo(pid, PROC_PIDT_SHORTBSDINFO, 0, info.as_mut_ptr().cast(), size) };
    if ret != size {
        return None;
    }
    // SAFETY: `proc_pidinfo` filled the full struct when returning `size`.
    let info = unsafe { info.assume_init() };
    i32::try_from(info.pbsi_ppid).ok().filter(|ppid| *ppid > 0)
}

/// Whether `executable_path` refers to a generic shell or script runtime where many unrelated
/// scripts share the same executable path.
pub fn is_generic_interpreter_path(executable_path: &str) -> bool {
    let Some(name) = Path::new(executable_path).file_name().and_then(|n| n.to_str()) else {
        return true;
    };
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "sh" | "bash"
            | "zsh"
            | "fish"
            | "dash"
            | "ksh"
            | "tcsh"
            | "csh"
            | "env"
            | "node"
            | "bun"
            | "deno"
            | "npx"
            | "uvx"
            | "ruby"
            | "perl"
            | "osascript"
            | "swift"
            | "java"
    ) || lower.starts_with("python")
}

/// Validates a plain single-component file stem (no path separators, traversal, hidden dot prefix,
/// or control characters) for `save_image`.
pub fn validate_plain_filename(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("filename must not be empty".into());
    }
    if trimmed.len() > 200 {
        return Err("filename is too long (max 200 characters)".into());
    }
    if trimmed.starts_with('.') {
        return Err("filename must not start with a dot".into());
    }
    if trimmed.contains(['/', '\\', ':', '\0']) || trimmed.chars().any(char::is_control) {
        return Err("filename must not contain path separators, colons or control characters".into());
    }
    let path = Path::new(trimmed);
    let mut components = path.components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(trimmed.to_string()),
        _ => Err("filename must be a single plain file name without path traversal".into()),
    }
}

/// Reads a regular file safely without following a final symlink and without blocking on a FIFO.
/// When `allowed_root` is provided, verifies the canonicalized path lies inside `allowed_root`.
pub fn read_regular_file_confined(path: &Path, allowed_root: Option<&Path>, max_bytes: u64) -> io::Result<Vec<u8>> {
    if let Some(root) = allowed_root {
        let canonical_root = root.canonicalize()?;
        let canonical_file = path.canonicalize()?;
        if !canonical_file.starts_with(&canonical_root) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "file path escapes the allowed directory"));
        }
        // Reject symlinks anywhere at the target leaf as well.
        if std::fs::symlink_metadata(path)?.file_type().is_symlink() {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "symlinks are not permitted"));
        }
    }
    // O_NOFOLLOW blocks a symlink swap at open time; O_NONBLOCK prevents hanging on a FIFO before fstat.
    let mut file = OpenOptions::new().read(true).custom_flags(O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC).open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "target is not a regular file"));
    }
    if meta.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds maximum allowed size of {max_bytes} bytes"),
        ));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    let read = file.by_ref().take(max_bytes.saturating_add(1)).read_to_end(&mut bytes)?;
    if (read as u64) > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file grew past maximum allowed size of {max_bytes} bytes"),
        ));
    }
    Ok(bytes)
}

/// Creates a brand-new regular file inside `directory` without following symlinks (`O_NOFOLLOW` + `create_new`).
pub fn create_unique_confined(directory: &Path, stem: &str, extension: &str) -> io::Result<(PathBuf, File)> {
    let clean_stem = validate_plain_filename(stem).map_err(|msg| io::Error::new(io::ErrorKind::InvalidInput, msg))?;
    let clean_ext =
        validate_plain_filename(extension).map_err(|msg| io::Error::new(io::ErrorKind::InvalidInput, msg))?;
    std::fs::create_dir_all(directory)?;
    let canonical_dir = directory.canonicalize()?;
    let mut candidate = canonical_dir.join(format!("{clean_stem}.{clean_ext}"));
    let mut n = 2u32;
    loop {
        if !candidate.starts_with(&canonical_dir) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "output path escapes target directory"));
        }
        match OpenOptions::new().write(true).create_new(true).custom_flags(O_NOFOLLOW | O_CLOEXEC).open(&candidate) {
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                candidate = canonical_dir.join(format!("{clean_stem} ({n}).{clean_ext}"));
                n = n.checked_add(1).ok_or_else(|| io::Error::other("too many file name collisions"))?;
            }
            result => return result.map(|file| (candidate, file)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;

    use super::*;

    fn temp_root(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kadro-ipc-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn private_socket_directory_rejects_symlinks_and_enforces_0700() {
        let root = temp_root("sockdir");
        let real = root.join("mcp");
        ensure_private_dir(&real).unwrap();
        let mode = std::fs::symlink_metadata(&real).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);

        let link = root.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(ensure_private_dir(&link).is_err());

        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(verify_private_dir(&real).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn peer_credentials_identify_current_process_and_parent() {
        let (a, _b) = UnixStream::pair().unwrap();
        let peer = inspect_peer(a.as_raw_fd()).unwrap();
        assert_eq!(peer.euid, current_euid());
        assert_eq!(peer.pid, std::process::id() as i32);
        assert!(peer.executable_path.as_deref().is_some_and(|p| !p.is_empty()));
        assert!(peer.parent_pid.is_some());
    }

    #[test]
    fn generic_interpreters_are_flagged_while_native_clients_are_not() {
        for path in ["/bin/zsh", "/usr/bin/python3", "/opt/homebrew/bin/node", "/usr/bin/osascript"] {
            assert!(is_generic_interpreter_path(path), "{path}");
        }
        for path in ["/opt/homebrew/Caskroom/claude-code/2.1.352/claude", "/opt/homebrew/Caskroom/codex/0.180.0/codex"]
        {
            assert!(!is_generic_interpreter_path(path), "{path}");
        }
    }

    #[test]
    fn filename_validation_blocks_traversal_separators_and_dotfiles() {
        assert_eq!(validate_plain_filename("Screenshot 1"), Ok("Screenshot 1".into()));
        for bad in ["", "   ", ".hidden", "..", "../etc/passwd", "a/b", "a\\b", "a:b", "bad\0name", "bad\nname"] {
            assert!(validate_plain_filename(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn confined_file_reader_blocks_symlinks_escapes_fifos_and_oversized_files() {
        let root = temp_root("confined");
        let allowed = root.join("shots");
        let outside = root.join("secret.png");
        std::fs::create_dir_all(&allowed).unwrap();
        std::fs::write(&outside, b"secret").unwrap();

        let inside = allowed.join("ok.png");
        std::fs::write(&inside, b"hello").unwrap();
        assert_eq!(read_regular_file_confined(&inside, Some(&allowed), 1024).unwrap(), b"hello");
        assert!(read_regular_file_confined(&inside, Some(&allowed), 3).is_err());

        // Symlink inside allowed directory pointing outside must be rejected.
        let link = allowed.join("escape.png");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert!(read_regular_file_confined(&link, Some(&allowed), 1024).is_err());

        // Traversal via .. must be rejected.
        assert!(read_regular_file_confined(&allowed.join("../secret.png"), Some(&allowed), 1024).is_err());

        // FIFO must fail immediately without blocking.
        let fifo = allowed.join("pipe.png");
        assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        assert!(read_regular_file_confined(&fifo, Some(&allowed), 1024).is_err());

        std::fs::remove_dir_all(&root).unwrap();
    }
}
