pub mod check;
pub mod context;
pub mod hook;
pub mod impact;
pub mod outline;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;
use tokio::sync::Mutex as AsyncMutex;

use crate::daemon::logger::{default_log_dir, FileLogger};
use crate::daemon::root::{confine_path_in_workspace, resolve_workspace_root, Language};
use crate::daemon::server::{
    send_daemon_request, send_daemon_request_ipc_only, DaemonConfig, DaemonState,
};
use crate::error::{FastLspError, Result};
use crate::ipc::IpcRequest;
use crate::lsp::uri::{strip_windows_verbatim_prefix, uri_to_path};

/// Execution backend for tool handlers.
///
/// Connects transparently to the persistent background daemon over IPC (handling
/// auto-start and version-skew restarts). When OS sandboxing blocks IPC with
/// `PermissionDenied`, a long-lived `ToolBackend::persistent()` instance switches
/// seamlessly to a warm single-workspace in-process `DaemonState`.
pub struct ToolBackend {
    persistent_sandbox: bool,
    logger: FileLogger,
    in_process: AsyncMutex<Option<Arc<DaemonState>>>,
}

impl ToolBackend {
    /// Creates a one-shot CLI backend backed by the shared daemon (with one-shot
    /// sandbox fallback on `PermissionDenied`).
    pub fn cli() -> Self {
        Self {
            persistent_sandbox: false,
            logger: FileLogger::new(default_log_dir()),
            in_process: AsyncMutex::new(None),
        }
    }

    /// Creates a long-lived backend (used by `fastlsp mcp`) that keeps a warm
    /// single-workspace in-process LSP session alive if IPC is sandbox-restricted.
    pub fn persistent(logger: FileLogger) -> Self {
        Self {
            persistent_sandbox: true,
            logger,
            in_process: AsyncMutex::new(None),
        }
    }

    /// Sends an RPC request to the daemon or the active in-process sandbox session.
    pub async fn request(&self, method: &str, params: Value, auto_start: bool) -> Result<Value> {
        if !self.persistent_sandbox {
            return send_daemon_request(method, params, auto_start).await;
        }

        // If already in sandbox fallback mode, reuse the warm single-workspace session directly.
        if let Some(state) = self.in_process.lock().await.clone() {
            return Self::dispatch_in_process(&state, method, params).await;
        }

        match send_daemon_request_ipc_only(method, params.clone(), auto_start).await {
            Ok(val) => Ok(val),
            Err(FastLspError::SandboxFallback(reason)) => {
                self.logger.warn(
                    "tools:sandbox",
                    &format!(
                        "IPC blocked ({reason}); switching to in-process single-workspace LSP"
                    ),
                );
                let state = self.get_or_init_in_process().await;
                Self::dispatch_in_process(&state, method, params).await
            }
            Err(err) => Err(err),
        }
    }

    /// Shuts down any in-process sandbox LSP session cleanly when exiting.
    pub async fn shutdown(&self) {
        let maybe_state = self.in_process.lock().await.take();
        if let Some(state) = maybe_state {
            state.shutdown_all_sessions().await;
        }
    }

    async fn get_or_init_in_process(&self) -> Arc<DaemonState> {
        let mut guard = self.in_process.lock().await;
        if let Some(existing) = guard.as_ref() {
            return Arc::clone(existing);
        }
        let cfg = DaemonConfig {
            max_workspaces: 1,
            ..DaemonConfig::default()
        };
        let (state, _rx) = DaemonState::new(cfg, self.logger.clone());
        *guard = Some(Arc::clone(&state));
        state
    }

    async fn dispatch_in_process(
        state: &Arc<DaemonState>,
        method: &str,
        params: Value,
    ) -> Result<Value> {
        let resp = state
            .handle_rpc(IpcRequest {
                id: 1,
                method: method.to_string(),
                params,
            })
            .await;
        if let Some(err) = resp.error {
            return Err(FastLspError::Protocol(err.message));
        }
        Ok(resp.result.unwrap_or(Value::Null))
    }
}

/// Resolves `requested` against the current working directory and enforces strict
/// confinement inside the resolved workspace root.
///
/// Returns `(canonical_path, canonical_workspace_root)`.
pub fn confine_to_current_workspace(requested: &Path) -> Result<(PathBuf, PathBuf)> {
    let cwd = std::env::current_dir()?;
    let workspace_root = resolve_workspace_root(&cwd)?;
    let confined = confine_path_in_workspace(requested, &cwd, &workspace_root)?;
    Ok((confined, workspace_root))
}

/// Formats a `file://` URI into a compact, display-friendly path relative to `cwd`
/// when possible.
pub fn format_uri_display(uri: &str, cwd: Option<&Path>) -> String {
    let Ok(path) = uri_to_path(uri) else {
        return uri.to_string();
    };
    format_path_display(&path, cwd)
}

/// Formats an absolute path relative to `cwd` when inside `cwd`, using forward slashes.
pub fn format_path_display(path: &Path, cwd: Option<&Path>) -> String {
    let clean_path = PathBuf::from(strip_windows_verbatim_prefix(&path.to_string_lossy()));
    if let Some(base) = cwd {
        let clean_base = PathBuf::from(strip_windows_verbatim_prefix(&base.to_string_lossy()));
        if let Ok(rel) = clean_path.strip_prefix(&clean_base) {
            let s = rel.to_string_lossy().replace('\\', "/");
            if !s.is_empty() {
                return s;
            }
        }
    }
    clean_path.to_string_lossy().replace('\\', "/")
}

/// Reads a single 0-based line snippet from a file on disk, trimmed and length-capped.
pub fn read_line_snippet(path: &Path, line_0based: u32, max_chars: usize) -> Option<String> {
    let content = fs::read_to_string(path).ok()?;
    let line = content.lines().nth(line_0based as usize)?.trim();
    if line.is_empty() {
        return None;
    }
    if line.chars().count() <= max_chars {
        Some(line.to_string())
    } else {
        let truncated: String = line.chars().take(max_chars.saturating_sub(3)).collect();
        Some(format!("{truncated}..."))
    }
}

/// Locates a representative source file within `dir` for directory-scoped commands
/// such as `fastlsp check [dir]` or `fastlsp bench`.
pub fn find_representative_source_file(dir: &Path) -> Option<PathBuf> {
    const COMMON_ENTRYPOINTS: &[&str] = &[
        "src/lib.rs",
        "src/main.rs",
        "src/index.ts",
        "src/index.tsx",
        "src/main.ts",
        "index.ts",
        "src/app.py",
        "src/main.py",
        "main.py",
        "app.py",
        "main.go",
        "cmd/main.go",
    ];

    for rel in COMMON_ENTRYPOINTS {
        let candidate = dir.join(rel);
        if candidate.is_file() && Language::from_path(&candidate).is_ok() {
            return Some(candidate);
        }
    }

    find_first_supported_file(dir, 0, 4)
}

fn find_first_supported_file(dir: &Path, depth: usize, max_depth: usize) -> Option<PathBuf> {
    if depth > max_depth {
        return None;
    }
    let entries = fs::read_dir(dir).ok()?;
    let mut dirs = Vec::new();
    let mut files = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            if Language::from_path(&path).is_ok() {
                files.push(path);
            }
        } else if path.is_dir() && !is_ignored_dir(&path) {
            dirs.push(path);
        }
    }

    files.sort();
    if let Some(first) = files.into_iter().next() {
        return Some(first);
    }

    dirs.sort();
    for sub in dirs {
        if let Some(found) = find_first_supported_file(&sub, depth + 1, max_depth) {
            return Some(found);
        }
    }
    None
}

fn is_ignored_dir(path: &Path) -> bool {
    const IGNORED: &[&str] = &[
        ".git",
        "target",
        "node_modules",
        ".venv",
        "venv",
        "__pycache__",
        "dist",
        "build",
        ".next",
        ".cache",
    ];
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| IGNORED.contains(&name))
}
