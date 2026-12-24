use std::fs;
use std::path::{Component, Path, PathBuf};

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

    /// Returns the language identifying the server session that handles this one.
    ///
    /// One TypeScript server process covers JavaScript too, so both share a session.
    pub fn session_language(self) -> Self {
        match self {
            Self::JavaScript => Self::TypeScript,
            other => other,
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
/// identity, and the session language (see [`Language::session_language`]).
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
        language: language.session_language(),
    })
}

/// Returns the directory a server for `language` would be started in for files in `dir`,
/// spelled like `dir` itself.
pub fn language_root(dir: &Path, language: Language) -> PathBuf {
    find_nearest_manifest(dir, language)
        .or_else(|| enclosing_checkout(dir).map(Path::to_path_buf))
        .unwrap_or_else(|| dir.to_path_buf())
}

/// Returns the closest ancestor of `dir`, or `dir` itself, that is the root of a git
/// checkout.
pub fn enclosing_checkout(dir: &Path) -> Option<&Path> {
    dir.ancestors()
        .find(|ancestor| ancestor.join(".git").exists())
}

/// Walks upward from `start_dir` to find the nearest manifest for `language`.
///
/// Primary manifests (e.g., `tsconfig.json`/`jsconfig.json`) take precedence over
/// fallback manifests (e.g., `package.json`). The search ends at the root of the enclosing
/// git repository, so an unrelated manifest above a checkout is never picked up.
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
        // A directory in regular repositories, a file in linked worktrees and submodules.
        if ancestor.join(".git").exists() {
            break;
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

/// Resolves the canonical workspace root enclosing `base_dir`.
///
/// Prefers the enclosing Git worktree root when inside a Git repository, then
/// falls back to the nearest language manifest directory, and finally to `base_dir`.
pub fn resolve_workspace_root(base_dir: &Path) -> Result<PathBuf> {
    let canonical = fs::canonicalize(base_dir)?;
    let dir = if canonical.is_dir() {
        canonical
    } else {
        canonical
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or(canonical)
    };

    if let Some(wt) = detect_git_worktree(&dir) {
        return Ok(wt.worktree_root);
    }

    if let Some(manifest_dir) = find_nearest_any_manifest(&dir) {
        return Ok(canonicalize_best_effort(&manifest_dir));
    }

    Ok(dir)
}

fn find_nearest_any_manifest(start_dir: &Path) -> Option<PathBuf> {
    const PRIMARY_MANIFESTS: &[&str] = &[
        "Cargo.toml",
        "tsconfig.json",
        "jsconfig.json",
        "pyproject.toml",
        "pyrightconfig.json",
        "go.mod",
    ];
    let mut fallback_hit: Option<PathBuf> = None;

    for ancestor in start_dir.ancestors() {
        if PRIMARY_MANIFESTS
            .iter()
            .any(|name| ancestor.join(name).is_file())
        {
            return Some(ancestor.to_path_buf());
        }
        if fallback_hit.is_none() && ancestor.join("package.json").is_file() {
            fallback_hit = Some(ancestor.to_path_buf());
        }
    }

    fallback_hit
}

/// Canonicalizes `requested` (resolved relative to `workspace_root` when relative)
/// and rejects any path traversal, symlink escape, or out-of-workspace absolute path.
pub fn confine_path_to_workspace(requested: &Path, workspace_root: &Path) -> Result<PathBuf> {
    confine_path_in_workspace(requested, workspace_root, workspace_root)
}

/// Canonicalizes `requested` (resolved relative to `base_dir` when relative)
/// and enforces strict confinement within `workspace_root`.
///
/// Rejects:
/// - Relative traversal escapes (e.g., `../../etc/passwd`)
/// - Symlinks resolving outside `workspace_root`
/// - Absolute paths outside `workspace_root`
pub fn confine_path_in_workspace(
    requested: &Path,
    base_dir: &Path,
    workspace_root: &Path,
) -> Result<PathBuf> {
    let canon_root = fs::canonicalize(workspace_root)?;
    let canon_base = fs::canonicalize(base_dir)?;
    let candidate = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        canon_base.join(requested)
    };

    match fs::canonicalize(&candidate) {
        Ok(canon_target) => {
            if is_path_within_root(&canon_target, &canon_root) {
                Ok(canon_target)
            } else {
                Err(FastLspError::SecurityPolicy(format!(
                    "path '{}' resolves to '{}' which is outside workspace root '{}'",
                    requested.display(),
                    normalize_key_path(&canon_target),
                    normalize_key_path(&canon_root),
                )))
            }
        }
        Err(io_err) => {
            // Even when the target does not exist on disk, detect and explicitly report
            // path traversal or out-of-workspace escapes as SecurityPolicy violations.
            let lexical = lexically_normalize(&candidate);
            if !is_path_within_root(&lexical, &canon_root) {
                return Err(FastLspError::SecurityPolicy(format!(
                    "path '{}' escapes workspace root '{}'",
                    requested.display(),
                    normalize_key_path(&canon_root),
                )));
            }
            if let Some(parent) = candidate.parent() {
                if let Ok(canon_parent) = fs::canonicalize(parent) {
                    if !is_path_within_root(&canon_parent, &canon_root) {
                        return Err(FastLspError::SecurityPolicy(format!(
                            "path '{}' escapes workspace root '{}' via symlinked parent",
                            requested.display(),
                            normalize_key_path(&canon_root),
                        )));
                    }
                }
            }
            Err(FastLspError::Io(io_err))
        }
    }
}

/// Returns true when `target` is equal to or strictly inside `root` by path component,
/// normalizing Windows verbatim prefixes (`\\?\`) and Windows case-insensitivity.
pub fn is_path_within_root(target: &Path, root: &Path) -> bool {
    let target_clean = PathBuf::from(crate::lsp::uri::strip_windows_verbatim_prefix(
        &target.to_string_lossy(),
    ));
    let root_clean = PathBuf::from(crate::lsp::uri::strip_windows_verbatim_prefix(
        &root.to_string_lossy(),
    ));

    let root_comps: Vec<Component<'_>> = root_clean.components().collect();
    let target_comps: Vec<Component<'_>> = target_clean.components().collect();

    if target_comps.len() < root_comps.len() {
        return false;
    }

    root_comps
        .iter()
        .zip(target_comps.iter())
        .all(|(r, t)| components_equal(*r, *t))
}

fn components_equal(a: Component<'_>, b: Component<'_>) -> bool {
    #[cfg(windows)]
    {
        a.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn lexically_normalize(path: &Path) -> PathBuf {
    let clean = PathBuf::from(crate::lsp::uri::strip_windows_verbatim_prefix(
        &path.to_string_lossy(),
    ));
    let mut out = PathBuf::new();
    for comp in clean.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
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
    fn typescript_and_javascript_files_share_one_session_key() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("tsconfig.json"), "{}").unwrap();
        let keys: Vec<WorkspaceKey> = ["a.ts", "b.tsx", "c.js", "d.jsx", "e.mjs"]
            .iter()
            .map(|name| {
                let file = tmp.path().join(name);
                fs::write(&file, "export {};").unwrap();
                resolve_workspace(&file).unwrap()
            })
            .collect();
        assert!(keys.iter().all(|key| *key == keys[0]), "{keys:?}");

        fs::write(tmp.path().join("f.py"), "").unwrap();
        let python = resolve_workspace(&tmp.path().join("f.py")).unwrap();
        assert_ne!(python.language, keys[0].language);
    }

    #[test]
    fn manifest_search_never_leaves_the_git_repository() {
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path();
        fs::write(outer.join("Cargo.toml"), "[workspace]").unwrap();
        fs::write(outer.join("tsconfig.json"), "{}").unwrap();

        let repo = outer.join("repo");
        let src = repo.join("src");
        fs::create_dir_all(&src).unwrap();
        assert_eq!(
            find_nearest_manifest(&src, Language::Rust).as_deref(),
            Some(outer)
        );

        // `.git` is a directory in a regular repository and a file in a linked worktree.
        fs::create_dir(repo.join(".git")).unwrap();
        assert_eq!(find_nearest_manifest(&src, Language::Rust), None);
        let file = src.join("lib.rs");
        fs::write(&file, "").unwrap();
        assert_eq!(
            resolve_workspace(&file).unwrap().manifest_root,
            canonicalize_best_effort(&repo)
        );
        fs::remove_dir(repo.join(".git")).unwrap();
        fs::write(repo.join(".git"), "gitdir: elsewhere\n").unwrap();
        assert_eq!(find_nearest_manifest(&src, Language::Rust), None);

        // Manifests in the repository root still count, including fallback ones.
        fs::write(repo.join("package.json"), "{}").unwrap();
        assert_eq!(
            find_nearest_manifest(&src, Language::TypeScript),
            Some(repo)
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

    #[test]
    fn workspace_path_confinement_allows_in_workspace_and_rejects_escapes() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("project");
        let sibling = tmp.path().join("project-other");
        let src_dir = workspace.join("src");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&sibling).unwrap();

        let inside_file = src_dir.join("lib.rs");
        fs::write(&inside_file, "pub fn ok() {}").unwrap();
        let outside_file = sibling.join("secret.rs");
        fs::write(&outside_file, "pub fn secret() {}").unwrap();

        // 1. Valid relative and absolute in-workspace paths pass.
        let ok_rel = confine_path_to_workspace(Path::new("src/lib.rs"), &workspace).unwrap();
        assert_eq!(ok_rel, fs::canonicalize(&inside_file).unwrap());

        let ok_dotdot =
            confine_path_in_workspace(Path::new("../src/lib.rs"), &src_dir, &workspace).unwrap();
        assert_eq!(ok_dotdot, fs::canonicalize(&inside_file).unwrap());

        let ok_abs = confine_path_to_workspace(&inside_file, &workspace).unwrap();
        assert_eq!(ok_abs, fs::canonicalize(&inside_file).unwrap());

        // 2. Relative traversal escaping workspace root is rejected.
        let err_rel =
            confine_path_to_workspace(Path::new("../../etc/passwd"), &workspace).unwrap_err();
        assert!(matches!(err_rel, FastLspError::SecurityPolicy(_)));

        let err_sibling_rel =
            confine_path_to_workspace(Path::new("../project-other/secret.rs"), &workspace)
                .unwrap_err();
        assert!(matches!(err_sibling_rel, FastLspError::SecurityPolicy(_)));

        // 3. Absolute path outside workspace (including prefix-similar sibling) is rejected.
        let err_abs = confine_path_to_workspace(&outside_file, &workspace).unwrap_err();
        assert!(matches!(err_abs, FastLspError::SecurityPolicy(_)));

        // 4. Symlink inside workspace pointing outside workspace is rejected (when OS permits symlink).
        let link_path = src_dir.join("escape_link.rs");
        #[cfg(unix)]
        let link_res = std::os::unix::fs::symlink(&outside_file, &link_path);
        #[cfg(windows)]
        let link_res = std::os::windows::fs::symlink_file(&outside_file, &link_path);

        if link_res.is_ok() {
            let err_link = confine_path_to_workspace(&link_path, &workspace).unwrap_err();
            assert!(
                matches!(err_link, FastLspError::SecurityPolicy(_)),
                "expected symlink escape to fail with SecurityPolicy, got: {err_link:?}"
            );
        }
    }
}
