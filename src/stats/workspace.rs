//! Workspace labels and their normalized path keys.

use std::fs;
use std::path::Path;

use crate::daemon::root::{canonicalize_best_effort, detect_git_worktree, resolve_workspace};
use crate::lsp::uri::strip_windows_verbatim_prefix;

pub(super) fn resolve_workspace_label(target_file: Option<&Path>) -> String {
    if let Some(file) = target_file {
        let abs = if file.is_relative() {
            std::env::current_dir()
                .map(|cwd| cwd.join(file))
                .unwrap_or_else(|_| file.to_path_buf())
        } else {
            file.to_path_buf()
        };
        let abs = canonicalize_best_effort(&abs);
        let start_dir = if abs.is_dir() {
            abs.as_path()
        } else {
            abs.parent().unwrap_or(abs.as_path())
        };
        if let Some(wt) = detect_git_worktree(start_dir) {
            return normalize_display_path(&wt.worktree_root);
        }
        if let Ok(key) = resolve_workspace(&abs) {
            return normalize_display_path(&key.manifest_root);
        }
        return normalize_display_path(start_dir);
    }
    if let Ok(cwd) = std::env::current_dir() {
        if let Some(wt) = detect_git_worktree(&cwd) {
            return normalize_display_path(&wt.worktree_root);
        }
        return normalize_display_path(&cwd);
    }
    "unknown".to_string()
}

pub(super) fn normalize_display_path(path: &Path) -> String {
    let canonical = fs::canonicalize(path).ok();
    let raw = canonical.as_deref().unwrap_or(path).to_string_lossy();
    normalize_workspace_key(&raw)
}

fn is_windows_drive_root(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'/'
}

fn trim_trailing_slash(s: &str) -> &str {
    if s == "/" || is_windows_drive_root(s) {
        return s;
    }
    let trimmed = s.trim_end_matches('/');
    if trimmed.is_empty() && s.starts_with('/') {
        "/"
    } else if trimmed.len() == 2
        && trimmed.as_bytes()[0].is_ascii_alphabetic()
        && trimmed.as_bytes()[1] == b':'
        && s.len() > 2
    {
        &s[..3]
    } else {
        trimmed
    }
}

pub(super) fn normalize_workspace_key(path: &str) -> String {
    let stripped = strip_windows_verbatim_prefix(path).replace('\\', "/");
    trim_trailing_slash(&stripped).to_string()
}

pub(super) fn parent_normalized_path(path: &str) -> Option<&str> {
    let trimmed = trim_trailing_slash(path);
    if trimmed.is_empty() || trimmed == "/" || is_windows_drive_root(trimmed) {
        return None;
    }
    let idx = trimmed.rfind('/')?;
    if idx == 0 {
        Some("/")
    } else {
        let parent = &trimmed[..idx];
        if parent.len() == 2
            && parent.as_bytes()[0].is_ascii_alphabetic()
            && parent.as_bytes()[1] == b':'
        {
            Some(&trimmed[..=idx])
        } else {
            Some(parent)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_workspace_label_prefers_git_root_for_monorepo_subpackages() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("zod");
        fs::create_dir_all(root.join(".git")).unwrap();
        let sub_src = root.join("packages").join("zod").join("src");
        fs::create_dir_all(&sub_src).unwrap();
        fs::write(root.join("package.json"), "{}").unwrap();
        fs::write(root.join("packages").join("zod").join("package.json"), "{}").unwrap();
        fs::write(
            root.join("packages").join("zod").join("tsconfig.json"),
            "{}",
        )
        .unwrap();
        let ts_file = sub_src.join("index.ts");
        fs::write(&ts_file, "export const z = 1;").unwrap();

        let label = resolve_workspace_label(Some(&ts_file));
        assert_eq!(label, normalize_display_path(&root));
    }
}
