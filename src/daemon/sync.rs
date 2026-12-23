use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::daemon::root::Language;
use crate::error::{FastLspError, Result};
use crate::lsp::uri::path_to_uri;

/// LSP `FileChangeType` numeric codes for `workspace/didChangeWatchedFiles`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum FileChangeType {
    Created = 1,
    Changed = 2,
    Deleted = 3,
}

/// Normalized watched-file event forwarded to an active language server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchedFileEvent {
    pub path: PathBuf,
    pub uri: String,
    pub change_type: FileChangeType,
}

/// Snapshot of a tracked document's on-disk metadata and LSP document version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileSnapshot {
    pub mtime: SystemTime,
    pub size: u64,
    pub version: i32,
}

/// Action required to bring a language server's view of a file up to date with disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncAction {
    Open {
        uri: String,
        language_id: String,
        version: i32,
        text: String,
    },
    Change {
        uri: String,
        version: i32,
        text: String,
    },
    Unchanged {
        uri: String,
        version: i32,
    },
}

/// Tracks open documents via disk `mtime` and file `size` diffing so the daemon
/// emits `textDocument/didOpen` or `textDocument/didChange` only when needed.
#[derive(Debug, Default)]
pub struct DocumentSyncState {
    snapshots: HashMap<PathBuf, FileSnapshot>,
}

impl DocumentSyncState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Computes whether `path` needs `didOpen`, `didChange`, or is already synced.
    pub fn diff_file(&mut self, path: &Path, language: Language) -> Result<SyncAction> {
        let canonical = fs::canonicalize(path)?;
        let meta = fs::metadata(&canonical)?;
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let size = meta.len();
        let uri = path_to_uri(&canonical)?;

        if let Some(prev) = self.snapshots.get(&canonical).copied() {
            if prev.mtime == mtime && prev.size == size {
                return Ok(SyncAction::Unchanged {
                    uri,
                    version: prev.version,
                });
            }

            let text = fs::read_to_string(&canonical)?;
            let next_version = prev.version.saturating_add(1);
            self.snapshots.insert(
                canonical,
                FileSnapshot {
                    mtime,
                    size,
                    version: next_version,
                },
            );
            return Ok(SyncAction::Change {
                uri,
                version: next_version,
                text,
            });
        }

        let text = fs::read_to_string(&canonical)?;
        let language_id = language.lsp_language_id(&canonical).to_string();
        self.snapshots.insert(
            canonical,
            FileSnapshot {
                mtime,
                size,
                version: 1,
            },
        );

        Ok(SyncAction::Open {
            uri,
            language_id,
            version: 1,
            text,
        })
    }

    /// Forces the next sync of `path` to re-read from disk (e.g., after watcher event).
    pub fn invalidate(&mut self, path: &Path) {
        if let Ok(canonical) = fs::canonicalize(path) {
            self.snapshots.remove(&canonical);
        } else {
            self.snapshots.remove(path);
        }
    }

    /// Returns the number of currently tracked documents.
    pub fn tracked_count(&self) -> usize {
        self.snapshots.len()
    }
}

/// Filesystem watcher wrapping `notify::RecommendedWatcher` that emits
/// LSP-compatible `WatchedFileEvent` items over an async channel.
pub struct WorkspaceWatcher {
    _watcher: RecommendedWatcher,
    rx: mpsc::UnboundedReceiver<WatchedFileEvent>,
}

impl WorkspaceWatcher {
    /// Starts watching `root` recursively for file create/modify/delete events.
    pub fn watch(root: &Path) -> Result<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            let Ok(event) = res else {
                return;
            };
            let Some(change_type) = map_event_kind(&event.kind) else {
                return;
            };
            for path in event.paths {
                if should_ignore_watched_path(&path) {
                    continue;
                }
                if let Ok(uri) = path_to_uri(&path) {
                    let _ = tx.send(WatchedFileEvent {
                        path,
                        uri,
                        change_type,
                    });
                }
            }
        })
        .map_err(|e| FastLspError::Protocol(format!("failed to initialize file watcher: {e}")))?;

        watcher
            .watch(root, RecursiveMode::Recursive)
            .map_err(|e| FastLspError::Protocol(format!("failed to watch workspace root: {e}")))?;

        Ok(Self {
            _watcher: watcher,
            rx,
        })
    }

    /// Drains all currently queued watched file events without blocking.
    pub fn drain_pending(&mut self) -> Vec<WatchedFileEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            out.push(ev);
        }
        out
    }
}

fn map_event_kind(kind: &EventKind) -> Option<FileChangeType> {
    match kind {
        EventKind::Create(_) => Some(FileChangeType::Created),
        EventKind::Modify(_) => Some(FileChangeType::Changed),
        EventKind::Remove(_) => Some(FileChangeType::Deleted),
        _ => None,
    }
}

fn should_ignore_watched_path(path: &Path) -> bool {
    const IGNORED_DIRS: &[&str] = &[
        ".git",
        "node_modules",
        "target",
        ".venv",
        "venv",
        "__pycache__",
        "dist",
        "build",
        ".next",
    ];
    path.components().any(|c| {
        c.as_os_str()
            .to_str()
            .is_some_and(|s| IGNORED_DIRS.contains(&s))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_file_transitions_open_unchanged_change() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("sample.rs");
        fs::write(&file, "fn main() {}\n").unwrap();

        let mut sync = DocumentSyncState::new();
        let first = sync.diff_file(&file, Language::Rust).unwrap();
        assert!(matches!(first, SyncAction::Open { version: 1, .. }));

        let second = sync.diff_file(&file, Language::Rust).unwrap();
        assert!(matches!(second, SyncAction::Unchanged { version: 1, .. }));

        fs::write(&file, "fn main() { println!(\"changed\"); }\n").unwrap();
        let third = sync.diff_file(&file, Language::Rust).unwrap();
        assert!(matches!(third, SyncAction::Change { version: 2, .. }));
    }
}
