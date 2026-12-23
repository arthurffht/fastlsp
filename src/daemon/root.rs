use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{FastLspError, Result};

/// Supported primary language families managed by the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    TypeScript,
    JavaScript,
    Python,
    Rust,
    Go,
}

impl Language {
    /// Infers `Language` from a file path extension.
    pub fn from_path(path: &Path) -> Result<Self> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .ok_or_else(|| FastLspError::LanguageUnsupported(path.display().to_string()))?;

        match ext.as_str() {
            "ts" | "tsx" | "mts" | "cts" => Ok(Self::TypeScript),
            "js" | "jsx" | "mjs" | "cjs" => Ok(Self::JavaScript),
            "py" | "pyi" => Ok(Self::Python),
            "rs" => Ok(Self::Rust),
            "go" => Ok(Self::Go),
            _ => Err(FastLspError::LanguageUnsupported(
                path.display().to_string(),
            )),
        }
    }

    /// Returns the LSP `languageId` sent in `textDocument/didOpen`.
    pub fn lsp_language_id(self, path: &Path) -> &'static str {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        match self {
            Self::TypeScript => match ext.as_deref() {
                Some("tsx") => "typescriptreact",
                _ => "typescript",
            },
            Self::JavaScript => match ext.as_deref() {
                Some("jsx") => "javascriptreact",
                _ => "javascript",
            },
            Self::Python => "python",
            Self::Rust => "rust",
            Self::Go => "go",
        }
    }

    /// Returns the canonical configuration section name for this language.
    pub fn config_key(self) -> &'static str {
        match self {
            Self::TypeScript | Self::JavaScript => "typescript",
            Self::Python => "python",
            Self::Rust => "rust",
            Self::Go => "go",
        }
    }

    /// Returns the human-readable language identifier.
    pub fn display_name(self) -> &'static str {
        match self {
            Self::TypeScript => "typescript",
            Self::JavaScript => "javascript",
            Self::Python => "python",
            Self::Rust => "rust",
            Self::Go => "go",
        }
    }

    /// Returns the primary and fallback manifest filenames for this language.
    pub fn manifests(self) -> (&'static [&'static str], &'static [&'static str]) {
        match self {
            Self::TypeScript | Self::JavaScript => {
                (&["tsconfig.json", "jsconfig.json"], &["package.json"])
            }
            Self::Python => (&["pyproject.toml", "pyrightconfig.json"], &[]),
            Self::Rust => (&["Cargo.toml"], &[]),
            Self::Go => (&["go.mod"], &[]),
        }
    }
}

/// Information about the enclosing Git repository or linked worktree.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct GitWorktreeInfo {
    /// Canonical path to the checkout root containing `.git`.
    pub worktree_root: PathBuf,
    /// Canonical path to the actual gitdir (same as `<root>/.git` for normal repos,
    /// or the target path from `.git` file `gitdir:` for linked worktrees).
    pub git_dir: PathBuf,
    /// True when `.git` is a regular file pointing to a linked worktree gitdir.
    pub is_linked_worktree: bool,
}

/// Unique daemon routing key combining nearest manifest root, canonical git worktree
/// identity, and target language.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WorkspaceKey {
    pub manifest_root: PathBuf,
    pub canonical_worktree_id: String,
    pub language: Language,
}

/// Resolves the nearest language manifest root and canonical git worktree identity
/// for `file_path`.
pub fn resolve_workspace(file_path: &Path) -> Result<WorkspaceKey> {
    let language = Language::from_path(file_path)?;
    let abs_file = canonicalize_best_effort(file_path);
    let start_dir = if abs_file.is_dir() {
        abs_file.as_path()
    } else {
        abs_file.parent().unwrap_or(abs_file.as_path())
    };

    let worktree = detect_git_worktree(start_dir);
    let manifest_root = find_nearest_manifest(start_dir, language)
        .or_else(|| worktree.as_ref().map(|w| w.worktree_root.clone()))
        .unwrap_or_else(|| start_dir.to_path_buf());
    let manifest_root = canonicalize_best_effort(&manifest_root);

    let canonical_worktree_id = match &worktree {
        Some(wt) => format!(
            "{}::{}",
            normalize_key_path(&wt.worktree_root),
            normalize_key_path(&wt.git_dir)
        ),
        None => normalize_key_path(&manifest_root),
    };

    Ok(WorkspaceKey {
        manifest_root,
        canonical_worktree_id,
        language,
    })
}

/// Walks upward from `start_dir` to find the nearest manifest for `language`.
///
/// Primary manifests (e.g., `tsconfig.json`/`jsconfig.json`) take precedence over
/// fallback manifests (e.g., `package.json`).
pub fn find_nearest_manifest(start_dir: &Path, language: Language) -> Option<PathBuf> {
    let (primary, fallback) = language.manifests();
    let mut fallback_hit: Option<PathBuf> = None;

    for ancestor in start_dir.ancestors() {
        if primary.iter().any(|name| ancestor.join(name).is_file()) {
            return Some(ancestor.to_path_buf());
        }
        if fallback_hit.is_none() && fallback.iter().any(|name| ancestor.join(name).is_file()) {
            fallback_hit = Some(ancestor.to_path_buf());
        }
    }

    fallback_hit
}

/// Detects the enclosing Git repository or linked worktree by walking upward from `start_dir`.
pub fn detect_git_worktree(start_dir: &Path) -> Option<GitWorktreeInfo> {
    for ancestor in start_dir.ancestors() {
        let dot_git = ancestor.join(".git");
        if dot_git.is_dir() {
            return Some(GitWorktreeInfo {
                worktree_root: canonicalize_best_effort(ancestor),
                git_dir: canonicalize_best_effort(&dot_git),
                is_linked_worktree: false,
            });
        }
        if dot_git.is_file() {
            if let Ok(contents) = fs::read_to_string(&dot_git) {
                if let Some(raw_gitdir) = parse_gitdir_pointer(&contents) {
                    let resolved = if Path::new(raw_gitdir).is_absolute() {
                        PathBuf::from(raw_gitdir)
                    } else {
                        ancestor.join(raw_gitdir)
                    };
                    return Some(GitWorktreeInfo {
                        worktree_root: canonicalize_best_effort(ancestor),
                        git_dir: canonicalize_best_effort(&resolved),
                        is_linked_worktree: true,
                    });
                }
            }
        }
    }
    None
}

/// Parses the `gitdir: <path>` directive inside a linked git worktree `.git` file.
pub fn parse_gitdir_pointer(contents: &str) -> Option<&str> {
    for line in contents.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("gitdir:") {
            let path = rest.trim();
            if !path.is_empty() {
                return Some(path);
            }
        }
    }
    None
}

/// Resolves the path to the active `.git/HEAD` file for either a normal repo or
/// a linked git worktree.
pub fn resolve_git_head_path(start_dir: &Path) -> Option<PathBuf> {
    let wt = detect_git_worktree(start_dir)?;
    let head = wt.git_dir.join("HEAD");
    if head.is_file() {
        Some(head)
    } else {
        None
    }
}

/// Event emitted when `.git/HEAD` transitions between refs or detached commits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchSwitch {
    pub previous: String,
    pub current: String,
}

/// Polls/tracks `.git/HEAD` contents to detect branch switches and trigger
/// language server workspace invalidation or re-indexing.
#[derive(Debug, Clone)]
pub struct GitHeadWatcher {
    head_path: PathBuf,
    last_head: Option<String>,
}

impl GitHeadWatcher {
    /// Initializes a watcher for the workspace containing `start_dir`.
    pub fn for_workspace(start_dir: &Path) -> Option<Self> {
        let head_path = resolve_git_head_path(start_dir)?;
        let initial = fs::read_to_string(&head_path)
            .ok()
            .map(|s| s.trim().to_string());
        Some(Self {
            head_path,
            last_head: initial,
        })
    }

    /// Returns the watched `HEAD` file path.
    pub fn head_path(&self) -> &Path {
        &self.head_path
    }

    /// Reads `HEAD` and returns `Some(BranchSwitch)` if the ref or commit changed.
    pub fn check_changed(&mut self) -> Option<BranchSwitch> {
        let current = fs::read_to_string(&self.head_path)
            .ok()
            .map(|s| s.trim().to_string())?;
        let previous = self.last_head.replace(current.clone());
        match previous {
            Some(prev) if prev != current => Some(BranchSwitch {
                previous: prev,
                current,
            }),
            _ => None,
        }
    }
}

/// Best-effort path canonicalization that preserves the original path when the
/// target does not yet exist on disk.
pub fn canonicalize_best_effort(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn normalize_key_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let stripped = crate::lsp::uri::strip_windows_verbatim_prefix(&raw);
    stripped.replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_nested_monorepo_manifests_by_language() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        // Root has package.json and Cargo.toml
        fs::write(root.join("package.json"), "{}").unwrap();
        fs::write(root.join("Cargo.toml"), "[workspace]").unwrap();

        // Nested TS app with its own tsconfig.json
        let web_src = root.join("apps").join("web").join("src");
        fs::create_dir_all(&web_src).unwrap();
        fs::write(root.join("apps").join("web").join("tsconfig.json"), "{}").unwrap();
        let ts_file = web_src.join("index.ts");
        fs::write(&ts_file, "export const x = 1;").unwrap();

        // Nested Python service with pyproject.toml
        let py_src = root.join("services").join("ml").join("app");
        fs::create_dir_all(&py_src).unwrap();
        fs::write(
            root.join("services").join("ml").join("pyproject.toml"),
            "[project]\nname='ml'\n",
        )
        .unwrap();
        let py_file = py_src.join("main.py");
        fs::write(&py_file, "def run(): pass").unwrap();

        // Nested Go service with go.mod
        let go_src = root.join("services").join("gateway").join("cmd");
        fs::create_dir_all(&go_src).unwrap();
        fs::write(
            root.join("services").join("gateway").join("go.mod"),
            "module example.com/gw\n",
        )
        .unwrap();
        let go_file = go_src.join("main.go");
        fs::write(&go_file, "package main").unwrap();

        let ts_key = resolve_workspace(&ts_file).unwrap();
        assert_eq!(ts_key.language, Language::TypeScript);
        assert_eq!(
            ts_key.manifest_root,
            canonicalize_best_effort(&root.join("apps").join("web"))
        );

        let py_key = resolve_workspace(&py_file).unwrap();
        assert_eq!(py_key.language, Language::Python);
        assert_eq!(
            py_key.manifest_root,
            canonicalize_best_effort(&root.join("services").join("ml"))
        );

        let go_key = resolve_workspace(&go_file).unwrap();
        assert_eq!(go_key.language, Language::Go);
        assert_eq!(
            go_key.manifest_root,
            canonicalize_best_effort(&root.join("services").join("gateway"))
        );
    }

    #[test]
    fn linked_git_worktrees_receive_distinct_keys_and_watch_head() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        let main_repo = root.join("main-repo");
        let main_git = main_repo.join(".git");
        let wt_gitdir = main_git.join("worktrees").join("feature-x");
        fs::create_dir_all(&wt_gitdir).unwrap();
        fs::write(main_git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(wt_gitdir.join("HEAD"), "ref: refs/heads/feature-x\n").unwrap();

        let wt_dir = root.join("wt-feature-x");
        fs::create_dir_all(wt_dir.join("src")).unwrap();
        fs::write(
            wt_dir.join(".git"),
            format!("gitdir: {}\n", wt_gitdir.display()),
        )
        .unwrap();
        fs::write(wt_dir.join("Cargo.toml"), "[package]\nname='demo'\n").unwrap();
        let wt_file = wt_dir.join("src").join("lib.rs");
        fs::write(&wt_file, "pub fn a() {}").unwrap();

        fs::create_dir_all(main_repo.join("src")).unwrap();
        fs::write(main_repo.join("Cargo.toml"), "[package]\nname='demo'\n").unwrap();
        let main_file = main_repo.join("src").join("lib.rs");
        fs::write(&main_file, "pub fn a() {}").unwrap();

        let main_key = resolve_workspace(&main_file).unwrap();
        let wt_key = resolve_workspace(&wt_file).unwrap();
        assert_ne!(main_key.canonical_worktree_id, wt_key.canonical_worktree_id);

        let mut watcher = GitHeadWatcher::for_workspace(&wt_dir).unwrap();
        assert!(watcher.check_changed().is_none());

        fs::write(wt_gitdir.join("HEAD"), "ref: refs/heads/feature-y\n").unwrap();
        let sw = watcher.check_changed().unwrap();
        assert_eq!(sw.previous, "ref: refs/heads/feature-x");
        assert_eq!(sw.current, "ref: refs/heads/feature-y");
    }
}
