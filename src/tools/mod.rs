pub mod check;
pub mod context;
pub mod hook;
pub mod impact;
pub mod outline;
pub mod path_filter;
pub mod tsconfig;

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use tokio::sync::Mutex as AsyncMutex;

use crate::daemon::client::{send_daemon_request, PersistentConnection};
use crate::daemon::logger::{default_log_dir, FileLogger};
use crate::daemon::root::{confine_path_in_workspace, resolve_workspace_root, Language};
use crate::daemon::server::{DaemonConfig, DaemonState};
use crate::daemon::sync::read_source_text;
use crate::error::{FastLspError, Result};
use crate::ipc::IpcRequest;
use crate::lsp::encoding::Position;
use crate::lsp::fuzzy::is_mentioned;
use crate::lsp::uri::{strip_windows_verbatim_prefix, uri_to_path};

/// Ends every result obtained from a language server that has not loaded the project yet, so
/// that missing entries are not mistaken for a complete answer.
pub const INDEXING_WARNING: &str =
    "[warning: language server still indexing — results may be incomplete; retry in a moment]";

/// Joins the `lines` of a text report, followed by [`INDEXING_WARNING`] if it applies.
fn finish_report(mut lines: Vec<String>, indexing: bool) -> String {
    if indexing {
        lines.push(INDEXING_WARNING.to_string());
    }
    lines.join("\n")
}

/// Reads the `indexing` flag of a daemon response.
fn is_indexing(response: &Value) -> bool {
    response
        .get("indexing")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Execution backend for tool handlers.
///
/// Connects transparently to the persistent background daemon over IPC (handling
/// auto-start and version-skew restarts). When OS sandboxing blocks IPC with
/// `PermissionDenied`, a long-lived `ToolBackend::persistent()` instance switches
/// seamlessly to a warm single-workspace in-process `DaemonState`.
pub struct ToolBackend {
    /// Connection reused across requests, or `None` for one-shot commands.
    connection: Option<PersistentConnection>,
    logger: FileLogger,
    in_process: AsyncMutex<Option<Arc<DaemonState>>>,
}

impl ToolBackend {
    /// Creates a one-shot CLI backend backed by the shared daemon (with one-shot
    /// sandbox fallback on `PermissionDenied`).
    pub fn cli() -> Self {
        Self {
            connection: None,
            logger: FileLogger::new(default_log_dir()),
            in_process: AsyncMutex::new(None),
        }
    }

    /// Creates a long-lived backend (used by `fastlsp mcp`) that keeps its daemon
    /// connection open, or a warm single-workspace in-process LSP session if IPC is
    /// sandbox-restricted.
    pub fn persistent(logger: FileLogger) -> Self {
        Self {
            connection: Some(PersistentConnection::default()),
            logger,
            in_process: AsyncMutex::new(None),
        }
    }

    /// Sends an RPC request to the daemon or the active in-process sandbox session.
    pub async fn request(&self, method: &str, params: Value, auto_start: bool) -> Result<Value> {
        let Some(connection) = &self.connection else {
            return send_daemon_request(method, params, auto_start).await;
        };

        // If already in sandbox fallback mode, reuse the warm single-workspace session directly.
        if let Some(state) = self.in_process.lock().await.clone() {
            return Self::dispatch_in_process(&state, method, params).await;
        }

        match connection.request(method, params.clone(), auto_start).await {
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
                client_path: None,
            })
            .await;
        if let Some(err) = resp.error {
            return Err(FastLspError::DaemonRpc {
                code: err.code,
                message: err.message,
            });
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

/// Confines `file` like [`confine_to_current_workspace`] and makes sure that it mentions
/// `symbol`, so that a typo is reported without starting a language server.
fn confine_symbol_query(file: &Path, symbol: &str) -> Result<(PathBuf, PathBuf)> {
    let (file, workspace_root) = confine_to_current_workspace(file)?;
    if is_mentioned(&read_source_text(&file)?, symbol) {
        Ok((file, workspace_root))
    } else {
        Err(FastLspError::SymbolNotFound {
            symbol: symbol.to_string(),
            file: file.display().to_string(),
        })
    }
}

/// Reads the name and position of the symbol that the daemon found for `requested`.
fn resolved_symbol(response: &Value, requested: &str) -> Result<(String, Position)> {
    let name = response["symbol"].as_str().unwrap_or(requested);
    let position = Position::deserialize(&response["position"])?;
    Ok((name.to_string(), position))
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

/// Lines of the source files quoted in one response, so that any number of locations in
/// the same file cost a single read.
#[derive(Default)]
pub struct SourceLines {
    files: HashMap<PathBuf, Vec<String>>,
}

impl SourceLines {
    /// Returns all lines of `path`, or none if it cannot be read.
    pub fn lines(&mut self, path: &Path) -> &[String] {
        if !self.files.contains_key(path) {
            let content = fs::read_to_string(path).unwrap_or_default();
            let lines = content.lines().map(ToString::to_string).collect();
            self.files.insert(path.to_path_buf(), lines);
        }
        self.files.get(path).map_or(&[], Vec::as_slice)
    }

    /// Returns a single 0-based line of `path`, trimmed and length-capped.
    pub fn read_line_snippet(
        &mut self,
        path: &Path,
        line_0based: u32,
        max_chars: usize,
    ) -> Option<String> {
        let line = self.lines(path).get(line_0based as usize)?.trim();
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
}

/// Source files examined in a directory once a usable one is known.
const MAX_EXAMINED_FILES: usize = 200;

/// Directory entries looked at once a usable source file is known.
const MAX_EXAMINED_ENTRIES: usize = 2_000;

/// Directory levels searched for source files.
const MAX_SEARCH_DEPTH: usize = 4;

/// Files examined at the same time once a usable source file is known. Opening them takes much
/// longer than reading them, in particular on Windows.
const EXAMINING_THREADS: usize = 4;

/// Files collected before they are examined by [`EXAMINING_THREADS`].
const EXAMINED_BATCH: usize = 64;

/// Source files found in a directory.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SourceSearch {
    /// Representative file for commands on the whole directory.
    pub file: Option<PathBuf>,
    /// Files that cannot be checked because they are not UTF-8 text.
    pub skipped: usize,
    examined_files: usize,
    examined_entries: usize,
    /// Files found but not examined yet.
    pending: Vec<PathBuf>,
}

/// What examining a source file has shown.
#[derive(Clone, Copy)]
enum Examined {
    Text,
    NotText,
    /// Deleted in the meantime, locked or not readable for this user.
    Unreadable,
}

impl Examined {
    /// Reads all of `file`, because a wrong byte near its end counts as well.
    fn read(file: &Path) -> Self {
        match read_source_text(file) {
            Ok(_) => Self::Text,
            Err(FastLspError::NotText(_)) => Self::NotText,
            Err(_) => Self::Unreadable,
        }
    }
}

/// Locates a representative source file within `dir` for directory-scoped commands such as
/// `fastlsp check [dir]`, passing over files that no language server can be asked about.
///
/// Looks on for more of the latter to report them, but only so far that this takes no
/// noticeable time in a large repository.
pub fn find_representative_source_file(dir: &Path) -> SourceSearch {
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

    let entrypoint = COMMON_ENTRYPOINTS
        .iter()
        .map(|rel| dir.join(rel))
        .find(|file| Language::from_path(file).is_ok() && read_source_text(file).is_ok());
    let mut search = SourceSearch {
        file: entrypoint,
        ..SourceSearch::default()
    };
    search.visit(dir, 0);
    search.examine_pending();
    search
}

impl SourceSearch {
    /// Returns true when there is no need to look any further.
    fn is_done(&self) -> bool {
        self.file.is_some()
            && (self.examined_files + self.pending.len() >= MAX_EXAMINED_FILES
                || self.examined_entries >= MAX_EXAMINED_ENTRIES)
    }

    /// Examines the files of `dir` by name and then its subdirectories.
    fn visit(&mut self, dir: &Path, depth: usize) {
        if depth > MAX_SEARCH_DEPTH || self.is_done() {
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        let mut dirs = Vec::new();
        let mut files = Vec::new();
        for entry in entries.flatten() {
            self.examined_entries += 1;
            let path = entry.path();
            // Only links have to be followed to find out what they are.
            let is_dir = match entry.file_type() {
                Ok(kind) if !kind.is_symlink() => kind.is_dir(),
                _ => path.is_dir(),
            };
            if is_dir {
                if !is_ignored_dir(&path) {
                    dirs.push(path);
                }
            } else if Language::from_path(&path).is_ok() {
                files.push(path);
            }
        }

        files.sort();
        for file in files {
            if self.is_done() {
                return;
            }
            self.pending.push(file);
            // Until there is a usable file, each one may be it and end the search early.
            if self.file.is_none() || self.pending.len() >= EXAMINED_BATCH {
                self.examine_pending();
            }
        }

        dirs.sort();
        for dir in dirs {
            self.visit(&dir, depth + 1);
        }
    }

    fn examine_pending(&mut self) {
        let mut files = std::mem::take(&mut self.pending);
        self.examined_files += files.len();
        // Already read as the entry point.
        files.retain(|file| self.file.as_ref() != Some(file));

        let mut results = vec![None; files.len()];
        if files.len() >= 2 * EXAMINING_THREADS {
            let share = files.len().div_ceil(EXAMINING_THREADS);
            std::thread::scope(|scope| {
                for (files, results) in files.chunks(share).zip(results.chunks_mut(share)) {
                    let examine = move || {
                        for (file, result) in files.iter().zip(results) {
                            *result = Some(Examined::read(file));
                        }
                    };
                    // Without the thread, its share is examined below.
                    let _ = std::thread::Builder::new().spawn_scoped(scope, examine);
                }
            });
        }

        for (file, result) in files.into_iter().zip(results) {
            match result.unwrap_or_else(|| Examined::read(&file)) {
                Examined::Text => {
                    self.file.get_or_insert(file);
                }
                Examined::NotText => self.skipped += 1,
                Examined::Unreadable => {}
            }
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn representative_file_is_the_first_readable_one() {
        const LATIN1: &[u8] = b"# caf\xe9\n";
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let write = |name: &str, content: &[u8]| {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, content).unwrap();
            path
        };
        let found = || {
            let search = find_representative_source_file(root);
            (search.file, search.skipped)
        };
        assert_eq!(found(), (None, 0));

        // Neither other kinds of files nor ignored directories count.
        write("photo.png", b"\x89PNG\0");
        write("node_modules/dep/index.js", LATIN1);
        assert_eq!(found(), (None, 0));
        write("a_legacy.py", LATIN1);
        assert_eq!(found(), (None, 1));

        let nested = write("pkg/nested.py", b"x = 1\n");
        assert_eq!(found(), (Some(nested), 1));
        let sibling = write("b_valid.py", b"x = 1\n");
        write("c_binary.py", b"\0\x01");
        assert_eq!(found(), (Some(sibling.clone()), 2));

        // An unusable entry point must not be preferred.
        write("main.py", LATIN1);
        assert_eq!(found(), (Some(sibling), 3));
        let main = write("main.py", b"x = 1\n");
        assert_eq!(found(), (Some(main), 2));
    }

    #[test]
    fn skipped_files_are_counted_up_to_the_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        // Only wrong after the part that is searched for a NUL.
        let late = [b"# ".repeat(8192).as_slice(), b"\xe9\n"].concat();
        for i in 0..MAX_EXAMINED_FILES + 10 {
            let content = if i % 5 == 0 {
                late.as_slice()
            } else {
                b"x = 1\n"
            };
            fs::write(root.join(format!("m{i:03}.py")), content).unwrap();
        }
        let search = find_representative_source_file(root);
        assert_eq!(search.file, Some(root.join("m001.py")));
        assert_eq!(search.examined_files, MAX_EXAMINED_FILES);
        assert_eq!(search.skipped, MAX_EXAMINED_FILES / 5);

        // The entry point comes first by name, and does not take the place of another file.
        let main = root.join("app.py");
        fs::write(&main, "x = 1\n").unwrap();
        let search = find_representative_source_file(root);
        assert_eq!(search.file, Some(main));
        assert_eq!(search.examined_files, MAX_EXAMINED_FILES);
        assert_eq!(search.skipped, MAX_EXAMINED_FILES / 5);
        assert!(search.pending.is_empty());
    }

    #[test]
    fn source_lines_are_read_once_per_file() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("lib.rs");
        fs::write(&file, "fn a() {}\r\n\n    let long_name = 1;\n").unwrap();

        let mut source = SourceLines::default();
        assert_eq!(
            source.read_line_snippet(&file, 0, 100).as_deref(),
            Some("fn a() {}")
        );
        // Every later line comes from memory, even once the file is gone.
        fs::remove_file(&file).unwrap();
        assert_eq!(source.read_line_snippet(&file, 1, 100), None);
        assert_eq!(
            source.read_line_snippet(&file, 2, 11).as_deref(),
            Some("let long...")
        );
        assert_eq!(source.read_line_snippet(&file, 3, 100), None);
        assert_eq!(
            source.read_line_snippet(&tmp.path().join("missing.rs"), 0, 100),
            None
        );
    }
}
