use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;

use tokio::net::{UnixListener, UnixStream};

use crate::error::{FastLspError, Result};
use crate::ipc::{is_sandbox_permission_error, user_scope_hash};

/// Returns the user-isolated Unix runtime directory (`0700`):
/// `$XDG_RUNTIME_DIR/fastlsp` or `~/.cache/fastlsp`.
pub fn socket_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("fastlsp");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home).join(".cache").join("fastlsp");
        }
    }
    std::env::temp_dir().join(format!("fastlsp-{}", user_scope_hash()))
}

/// Returns the Unix domain socket path (`0600`).
pub fn socket_path() -> PathBuf {
    socket_dir().join("fastlsp.sock")
}

/// Returns the `flock` lock file path used to serialize daemon startup.
pub fn lock_path() -> PathBuf {
    socket_dir().join("fastlsp.lock")
}

fn ensure_private_dir() -> Result<PathBuf> {
    let dir = socket_dir();
    if let Err(err) = fs::create_dir_all(&dir) {
        if is_sandbox_permission_error(&err) {
            return Err(FastLspError::SandboxFallback(err.to_string()));
        }
        return Err(FastLspError::Io(err));
    }
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    Ok(dir)
}

/// Binds the Unix domain socket inside a `0700` directory and sets `0600` permissions on the socket.
pub fn bind_unix_server() -> Result<UnixListener> {
    let _dir = ensure_private_dir()?;
    let path = socket_path();

    if path.exists() {
        let _ = fs::remove_file(&path);
    }

    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(err) if is_sandbox_permission_error(&err) => {
            return Err(FastLspError::SandboxFallback(err.to_string()));
        }
        Err(err) => return Err(FastLspError::Io(err)),
    };

    if let Err(err) = fs::set_permissions(&path, fs::Permissions::from_mode(0o600)) {
        if is_sandbox_permission_error(&err) {
            return Err(FastLspError::SandboxFallback(err.to_string()));
        }
        return Err(FastLspError::Io(err));
    }

    Ok(listener)
}

/// Connects a CLI shim client to the user-scoped Unix domain socket.
pub async fn connect_unix_client() -> Result<UnixStream> {
    let path = socket_path();
    match UnixStream::connect(&path).await {
        Ok(stream) => Ok(stream),
        Err(err) if is_sandbox_permission_error(&err) => {
            Err(FastLspError::SandboxFallback(err.to_string()))
        }
        Err(err) => Err(FastLspError::Io(err)),
    }
}

/// RAII `flock(LOCK_EX)` startup lock serializing concurrent daemon launches.
pub struct StartupLock {
    file: File,
}

impl StartupLock {
    pub fn acquire() -> Result<Self> {
        let _dir = ensure_private_dir()?;
        let path = lock_path();
        let file = match OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
        {
            Ok(f) => f,
            Err(err) if is_sandbox_permission_error(&err) => {
                return Err(FastLspError::SandboxFallback(err.to_string()));
            }
            Err(err) => return Err(FastLspError::Io(err)),
        };

        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));

        // SAFETY: `file.as_raw_fd()` is a valid open file descriptor.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if is_sandbox_permission_error(&err) {
                return Err(FastLspError::SandboxFallback(err.to_string()));
            }
            return Err(FastLspError::Io(err));
        }

        Ok(Self { file })
    }
}

impl Drop for StartupLock {
    fn drop(&mut self) {
        // SAFETY: Releases advisory lock held on `self.file`.
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// Sends `SIGTERM` to a child process group (negative PID) for clean descendant teardown.
pub fn terminate_process_group(pid: u32) {
    signal_process_group(pid, libc::SIGTERM);
}

/// Sends `SIGKILL` to a child process group (negative PID) when graceful termination times out.
pub fn force_kill_process_group(pid: u32) {
    signal_process_group(pid, libc::SIGKILL);
}

fn signal_process_group(pid: u32, sig: i32) {
    if let Ok(pgid) = i32::try_from(pid) {
        if pgid > 0 {
            // SAFETY: Sends `sig` to process group `-pgid` and falls back to `pgid`.
            unsafe {
                if libc::kill(-pgid, sig) != 0 {
                    libc::kill(pgid, sig);
                }
            }
        }
    }
}

/// Queries the resident set size (RSS) in bytes for `pid`.
pub fn process_rss_bytes(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let statm = fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
        let resident_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
        // SAFETY: `sysconf(_SC_PAGESIZE)` has no preconditions.
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if page_size <= 0 {
            return None;
        }
        Some(resident_pages.saturating_mul(page_size as u64))
    }

    #[cfg(not(target_os = "linux"))]
    {
        let output = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let kb: u64 = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .ok()?;
        Some(kb.saturating_mul(1024))
    }
}
