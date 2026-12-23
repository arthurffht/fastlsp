use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

const DEFAULT_MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;
const DEFAULT_MAX_ROTATIONS: usize = 3;

/// Returns the platform-standard directory for rotating daemon log files.
///
/// - Windows: `%LOCALAPPDATA%\fastlsp\logs`
/// - Unix: `$XDG_CACHE_HOME/fastlsp/logs` or `~/.cache/fastlsp/logs`
pub fn default_log_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
            if !local_app_data.is_empty() {
                return PathBuf::from(local_app_data).join("fastlsp").join("logs");
            }
        }
        std::env::temp_dir().join("fastlsp").join("logs")
    }
    #[cfg(not(windows))]
    {
        if let Ok(xdg_cache) = std::env::var("XDG_CACHE_HOME") {
            if !xdg_cache.is_empty() {
                return PathBuf::from(xdg_cache).join("fastlsp").join("logs");
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            if !home.is_empty() {
                return PathBuf::from(home)
                    .join(".cache")
                    .join("fastlsp")
                    .join("logs");
            }
        }
        std::env::temp_dir().join("fastlsp").join("logs")
    }
}

#[derive(Debug)]
struct InnerLogger {
    log_dir: PathBuf,
    file_name: String,
    max_bytes: u64,
    max_rotations: usize,
    enabled: bool,
}

/// File-only rotating logger.
///
/// Strictly avoids writing anything to `stdout` or `stderr` so CLI/MCP protocol
/// streams remain uncontaminated.
#[derive(Debug, Clone)]
pub struct FileLogger {
    inner: Arc<Mutex<InnerLogger>>,
}

impl FileLogger {
    /// Creates a rotating logger backed by `<log_dir>/fastlsp.log`.
    pub fn new(log_dir: PathBuf) -> Self {
        Self::with_limits(log_dir, DEFAULT_MAX_LOG_BYTES, DEFAULT_MAX_ROTATIONS)
    }

    /// Creates a rotating logger with explicit size and rotation bounds.
    pub fn with_limits(log_dir: PathBuf, max_bytes: u64, max_rotations: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(InnerLogger {
                log_dir,
                file_name: "fastlsp.log".to_string(),
                max_bytes,
                max_rotations,
                enabled: true,
            })),
        }
    }

    /// Creates a silent no-op logger useful for unit tests or ephemeral in-process runs.
    pub fn noop() -> Self {
        Self {
            inner: Arc::new(Mutex::new(InnerLogger {
                log_dir: PathBuf::new(),
                file_name: String::new(),
                max_bytes: 0,
                max_rotations: 0,
                enabled: false,
            })),
        }
    }

    pub fn info(&self, component: &str, message: &str) {
        self.write_line("INFO", component, message);
    }

    pub fn warn(&self, component: &str, message: &str) {
        self.write_line("WARN", component, message);
    }

    pub fn error(&self, component: &str, message: &str) {
        self.write_line("ERROR", component, message);
    }

    pub fn log_file_path(&self) -> Option<PathBuf> {
        let guard = self.inner.lock().ok()?;
        if !guard.enabled {
            return None;
        }
        Some(guard.log_dir.join(&guard.file_name))
    }

    fn write_line(&self, level: &str, component: &str, message: &str) {
        let Ok(guard) = self.inner.lock() else {
            return;
        };
        if !guard.enabled {
            return;
        }

        if fs::create_dir_all(&guard.log_dir).is_err() {
            return;
        }

        let active_path = guard.log_dir.join(&guard.file_name);
        if let Ok(meta) = fs::metadata(&active_path) {
            if meta.len() >= guard.max_bytes && guard.max_bytes > 0 {
                rotate_files(&guard.log_dir, &guard.file_name, guard.max_rotations);
            }
        }

        let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&active_path)
        else {
            return;
        };

        let ts = unix_timestamp_millis();
        let sanitized = message.replace(['\r', '\n'], " ");
        let _ = writeln!(file, "{ts} [{level}] [{component}] {sanitized}");
    }
}

fn rotate_files(dir: &Path, base_name: &str, max_rotations: usize) {
    if max_rotations == 0 {
        let _ = fs::remove_file(dir.join(base_name));
        return;
    }

    let oldest = dir.join(format!("{base_name}.{max_rotations}"));
    let _ = fs::remove_file(&oldest);

    for idx in (1..max_rotations).rev() {
        let src = dir.join(format!("{base_name}.{idx}"));
        let dst = dir.join(format!("{base_name}.{}", idx + 1));
        if src.exists() {
            let _ = fs::rename(&src, &dst);
        }
    }

    let active = dir.join(base_name);
    let first_rot = dir.join(format!("{base_name}.1"));
    if active.exists() {
        let _ = fs::rename(&active, &first_rot);
    }
}

fn unix_timestamp_millis() -> String {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => format!("{}.{:03}", d.as_secs(), d.subsec_millis()),
        Err(_) => "0.000".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_log_files_when_threshold_exceeded() {
        let dir = tempfile::tempdir().unwrap();
        let logger = FileLogger::with_limits(dir.path().to_path_buf(), 64, 2);

        for i in 0..8 {
            logger.info("test", &format!("entry number {i} with padding text"));
        }

        assert!(dir.path().join("fastlsp.log").exists());
        assert!(dir.path().join("fastlsp.log.1").exists());
    }
}
