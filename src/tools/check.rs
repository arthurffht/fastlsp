use std::path::{Path, PathBuf};

use serde_json::json;

use crate::daemon::root::confine_path_to_workspace;
use crate::error::{FastLspError, Result};
use crate::lsp::diagnostics::{DiagnosticItem, DiagnosticsSummary, MAX_DIAGNOSTICS_CAP};
use crate::tools::{
    confine_to_current_workspace, find_representative_source_file, format_uri_display, ToolBackend,
};

/// Reported instead of a clean result while the server cannot vouch for the file yet.
pub const INDEXING_MESSAGE: &str = "Server is still indexing; diagnostics not ready yet.";

/// Appended to diagnostics that indexing may still extend or replace.
const PARTIAL_RESULTS_MESSAGE: &str = "Server is still indexing; results may be incomplete.";

/// Resolved target for a `check` invocation.
#[derive(Debug, Clone)]
pub struct CheckTarget {
    pub file: PathBuf,
    pub workspace_root: PathBuf,
    pub workspace_wide: bool,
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
        });
    }

    if canonical.is_dir() {
        let rep = find_representative_source_file(&canonical).ok_or_else(|| {
            FastLspError::LanguageUnsupported(format!(
                "no supported source files found under {}",
                canonical.display()
            ))
        })?;
        let confined_rep = confine_path_to_workspace(&rep, &workspace_root)?;
        return Ok(CheckTarget {
            file: confined_rep,
            workspace_root,
            workspace_wide: true,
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
    let target = resolve_check_target(path)?;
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
    Ok(summary)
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
    if summary.diagnostics.is_empty() {
        let message = if summary.indexing {
            INDEXING_MESSAGE
        } else {
            "No diagnostics."
        };
        return message.to_string();
    }

    let mut lines = Vec::with_capacity(summary.diagnostics.len() + 2);
    for diag in &summary.diagnostics {
        lines.push(format_diagnostic_line(diag, cwd));
    }
    if let Some(notice) = &summary.overflow_notice {
        lines.push(notice.clone());
    }
    if summary.indexing {
        lines.push(PARTIAL_RESULTS_MESSAGE.to_string());
    }
    lines.join("\n")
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
        assert!(text.ends_with(PARTIAL_RESULTS_MESSAGE));
    }

    #[test]
    fn empty_result_is_only_clean_when_server_is_not_indexing() {
        let mut summary = DiagnosticsSummary::default();
        assert_eq!(format_check_text(&summary, None), "No diagnostics.");
        summary.indexing = true;
        assert_eq!(format_check_text(&summary, None), INDEXING_MESSAGE);
    }
}
