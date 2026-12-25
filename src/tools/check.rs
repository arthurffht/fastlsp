use std::path::{Path, PathBuf};

use serde_json::json;

use crate::daemon::root::confine_path_to_workspace;
use crate::error::{FastLspError, Result};
use crate::lsp::diagnostics::{DiagnosticItem, DiagnosticsSummary, MAX_DIAGNOSTICS_CAP};
use crate::tools::{
    confine_to_current_workspace, find_representative_source_file, finish_report,
    format_uri_display, ToolBackend,
};

/// Resolved target for a `check` invocation.
#[derive(Debug, Clone)]
pub struct CheckTarget {
    pub file: PathBuf,
    pub workspace_root: PathBuf,
    pub workspace_wide: bool,
    /// Source files in the requested directory that are not UTF-8 text.
    pub skipped_files: usize,
}

/// Resolves an optional file or directory path into a canonical target file
/// strictly confined within the current workspace root.
pub fn resolve_check_target(path: Option<&Path>) -> Result<CheckTarget> {
    let raw = match path {
        Some(p) => p.to_path_buf(),
        None => std::env::current_dir()?,
    };
    let (canonical, workspace_root) = confine_to_current_workspace(&raw)?;

    if canonical.is_file() {
        return Ok(CheckTarget {
            file: canonical,
            workspace_root,
            workspace_wide: false,
            skipped_files: 0,
        });
    }

    if canonical.is_dir() {
        let search = find_representative_source_file(&canonical);
        let rep = search.file.ok_or_else(|| {
            let mut message = format!(
                "no supported source files found under {}",
                canonical.display()
            );
            if search.skipped > 0 {
                message.push_str(&format!(" ({})", describe_skipped(search.skipped)));
            }
            FastLspError::LanguageUnsupported(message)
        })?;
        let confined_rep = confine_path_to_workspace(&rep, &workspace_root)?;
        return Ok(CheckTarget {
            file: confined_rep,
            workspace_root,
            workspace_wide: true,
            skipped_files: search.skipped,
        });
    }

    Err(FastLspError::Protocol(format!(
        "path is neither a file nor a directory: {}",
        raw.display()
    )))
}

/// Executes `check` against the warm daemon (or sandbox fallback) and returns
/// the capped, prioritized `DiagnosticsSummary` (max 20 entries).
pub async fn execute_check(
    backend: &ToolBackend,
    path: Option<&Path>,
) -> Result<DiagnosticsSummary> {
    execute_check_on(backend, &resolve_check_target(path)?).await
}

/// Executes `check` like [`execute_check`] on a target that is already resolved.
pub async fn execute_check_on(
    backend: &ToolBackend,
    target: &CheckTarget,
) -> Result<DiagnosticsSummary> {
    let resp = backend
        .request(
            "lsp/check",
            json!({
                "file": target.file.display().to_string(),
                "workspace_root": target.workspace_root.display().to_string(),
                "workspace_wide": target.workspace_wide
            }),
            true,
        )
        .await?;

    let mut summary: DiagnosticsSummary = serde_json::from_value(resp)?;
    enforce_check_cap(&mut summary);
    summary.skipped_files = target.skipped_files;
    Ok(summary)
}

fn describe_skipped(count: usize) -> String {
    let noun = if count == 1 { "file" } else { "files" };
    format!("skipped {count} non-UTF-8/binary {noun}")
}

/// Enforces the hard top-20 cap defensively on any `DiagnosticsSummary`.
pub fn enforce_check_cap(summary: &mut DiagnosticsSummary) {
    if summary.diagnostics.len() > MAX_DIAGNOSTICS_CAP {
        let overflow = summary.diagnostics.len() - MAX_DIAGNOSTICS_CAP;
        summary.diagnostics.truncate(MAX_DIAGNOSTICS_CAP);
        summary.truncated_count = summary.truncated_count.saturating_add(overflow);
        summary.overflow_notice = Some(format!("...and {} more", summary.truncated_count));
    }
}

/// Formats `DiagnosticsSummary` into a compact, deterministic text report.
pub fn format_check_text(summary: &DiagnosticsSummary, cwd: Option<&Path>) -> String {
    let mut lines = Vec::with_capacity(summary.diagnostics.len() + 3);
    if summary.diagnostics.is_empty() && !summary.indexing {
        lines.push("No diagnostics.".to_string());
    }
    for diag in &summary.diagnostics {
        lines.push(format_diagnostic_line(diag, cwd));
    }
    if let Some(notice) = &summary.overflow_notice {
        lines.push(notice.clone());
    }
    if summary.skipped_files > 0 {
        lines.push(format!(
            "[note: {}]",
            describe_skipped(summary.skipped_files)
        ));
    }
    finish_report(lines, summary.indexing)
}

fn format_diagnostic_line(diag: &DiagnosticItem, cwd: Option<&Path>) -> String {
    let loc = format_uri_display(&diag.uri, cwd);
    let line = diag.range.start.line + 1;
    let col = diag.range.start.character + 1;
    let msg = diag.message.replace(['\r', '\n'], " ");
    match &diag.code {
        Some(code) if !code.is_empty() => {
            format!(
                "[{}] {loc}:{line}:{col} ({code}) {msg}",
                diag.severity.label()
            )
        }
        _ => format!("[{}] {loc}:{line}:{col} {msg}", diag.severity.label()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::diagnostics::DiagnosticSeverity;
    use crate::lsp::encoding::{Position, Range};
    use crate::tools::INDEXING_WARNING;

    #[test]
    fn formats_capped_diagnostics_with_overflow_footer() {
        let mut items = Vec::new();
        for i in 0..25u32 {
            items.push(DiagnosticItem {
                uri: "file:///repo/src/lib.rs".to_string(),
                range: Range {
                    start: Position {
                        line: i,
                        character: 0,
                    },
                    end: Position {
                        line: i,
                        character: 4,
                    },
                },
                severity: DiagnosticSeverity::Error,
                code: Some("E0308".to_string()),
                source: Some("rustc".to_string()),
                message: format!("error {i}"),
            });
        }

        let mut summary = DiagnosticsSummary {
            diagnostics: items,
            total_count: 25,
            truncated_count: 0,
            overflow_notice: None,
            indexing: false,
            skipped_files: 0,
        };
        enforce_check_cap(&mut summary);
        assert_eq!(summary.diagnostics.len(), MAX_DIAGNOSTICS_CAP);
        assert_eq!(summary.truncated_count, 5);
        assert_eq!(summary.overflow_notice.as_deref(), Some("...and 5 more"));

        let text = format_check_text(&summary, None);
        assert!(text.contains("[error]"));
        assert!(text.ends_with("...and 5 more"));

        summary.indexing = true;
        let text = format_check_text(&summary, None);
        assert!(text.ends_with(&format!("...and 5 more\n{INDEXING_WARNING}")));
    }

    #[test]
    fn empty_result_is_only_clean_when_server_is_not_indexing() {
        let mut summary = DiagnosticsSummary::default();
        assert_eq!(format_check_text(&summary, None), "No diagnostics.");
        summary.indexing = true;
        assert_eq!(format_check_text(&summary, None), INDEXING_WARNING);
    }

    #[test]
    fn skipped_files_are_mentioned_before_the_warning() {
        let mut summary = DiagnosticsSummary {
            skipped_files: 1,
            ..DiagnosticsSummary::default()
        };
        assert_eq!(
            format_check_text(&summary, None),
            "No diagnostics.\n[note: skipped 1 non-UTF-8/binary file]"
        );
        summary.skipped_files = 2;
        summary.indexing = true;
        assert_eq!(
            format_check_text(&summary, None),
            format!("[note: skipped 2 non-UTF-8/binary files]\n{INDEXING_WARNING}")
        );
    }
}
