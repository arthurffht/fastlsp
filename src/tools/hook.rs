use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::time::Instant;

use crate::daemon::logger::{default_log_dir, FileLogger};
use crate::daemon::root::Language;
use crate::error::Result;
use crate::lsp::diagnostics::{DiagnosticSeverity, DiagnosticsSummary};
use crate::lsp::uri::path_to_uri;
use crate::stats::{detect_client, record_for_client};
use crate::tools::check::execute_check;
use crate::tools::{format_path_display, ToolBackend, INDEXING_WARNING};

/// Executes the post-edit hook `fastlsp hook --file <path>`.
///
/// Guarantees:
/// - Queries the warm daemon for diagnostics on `<path>`.
/// - Outputs **0 bytes** to stdout and stderr and exits with code `0` when the
///   file has zero errors (or is an unsupported non-code file / unavailable server).
/// - Outputs a compact `[fastlsp]` error block to stdout only when real errors exist.
/// - Stays silent but logs a warning when the server was still indexing, because then the
///   absence of errors is not a verdict on the file.
pub async fn execute_hook(file: &Path) -> Result<()> {
    let logger = FileLogger::new(default_log_dir());

    if !file.is_file() {
        logger.info(
            "hook",
            &format!("skipping non-existent path: {}", file.display()),
        );
        return Ok(());
    }

    if Language::from_path(file).is_err() {
        // Non-code file (e.g. markdown, JSON, TOML): exit cleanly with 0 bytes.
        return Ok(());
    }

    let backend = ToolBackend::cli();
    let started = Instant::now();
    let summary = match execute_check(&backend, Some(file)).await {
        Ok(s) => s,
        Err(err) => {
            logger.warn(
                "hook",
                &format!("check failed for {}: {err}", file.display()),
            );
            return Ok(());
        }
    };

    if summary.indexing {
        logger.warn("hook", &format!("{}: {INDEXING_WARNING}", file.display()));
    }

    let canonical = fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    let target_uri = path_to_uri(&canonical).ok();
    let cwd = std::env::current_dir().ok();

    let block =
        format_hook_error_block(&summary, target_uri.as_deref(), &canonical, cwd.as_deref());
    let output_bytes = block.as_ref().map_or(0, |b| b.len() as u64);
    record_for_client(
        "hook",
        Some(&canonical),
        started.elapsed(),
        output_bytes,
        &detect_client(None, "Unknown"),
    );

    if let Some(block) = block {
        let mut stdout = io::stdout().lock();
        stdout.write_all(block.as_bytes())?;
        stdout.flush()?;
    }

    Ok(())
}

/// Formats a compact `[fastlsp]` error block when real `Error`-severity diagnostics
/// exist for the target file. Returns `None` (0 output bytes) when there are zero errors.
pub fn format_hook_error_block(
    summary: &DiagnosticsSummary,
    target_uri: Option<&str>,
    target_path: &Path,
    cwd: Option<&Path>,
) -> Option<String> {
    let errors: Vec<_> = summary
        .diagnostics
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Error)
        .filter(|d| target_uri.is_none_or(|uri| d.uri == uri))
        .collect();

    if errors.is_empty() {
        return None;
    }

    let display = format_path_display(target_path, cwd);
    let noun = if errors.len() == 1 { "error" } else { "errors" };
    let mut out = String::new();
    out.push_str(&format!(
        "[fastlsp] {} {noun} in {display}:\n",
        errors.len()
    ));
    for err in errors {
        let line = err.range.start.line + 1;
        let col = err.range.start.character + 1;
        let msg = err.message.replace(['\r', '\n'], " ");
        out.push_str(&format!("  L{line}:{col} {msg}\n"));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::diagnostics::DiagnosticItem;
    use crate::lsp::encoding::{Position, Range};

    #[test]
    fn clean_or_warning_only_summary_produces_zero_bytes() {
        let summary = DiagnosticsSummary {
            diagnostics: vec![DiagnosticItem {
                uri: "file:///repo/src/lib.rs".to_string(),
                range: Range {
                    start: Position {
                        line: 2,
                        character: 0,
                    },
                    end: Position {
                        line: 2,
                        character: 5,
                    },
                },
                severity: DiagnosticSeverity::Warning,
                code: None,
                source: Some("rustc".to_string()),
                message: "unused variable".to_string(),
            }],
            total_count: 1,
            truncated_count: 0,
            overflow_notice: None,
            indexing: false,
            skipped_files: 0,
        };

        let out = format_hook_error_block(
            &summary,
            Some("file:///repo/src/lib.rs"),
            Path::new("/repo/src/lib.rs"),
            Some(Path::new("/repo")),
        );
        assert!(out.is_none());
    }

    #[test]
    fn error_summary_produces_compact_fastlsp_block() {
        let summary = DiagnosticsSummary {
            diagnostics: vec![DiagnosticItem {
                uri: "file:///repo/src/lib.rs".to_string(),
                range: Range {
                    start: Position {
                        line: 9,
                        character: 4,
                    },
                    end: Position {
                        line: 9,
                        character: 12,
                    },
                },
                severity: DiagnosticSeverity::Error,
                code: Some("E0308".to_string()),
                source: Some("rustc".to_string()),
                message: "mismatched types".to_string(),
            }],
            total_count: 1,
            truncated_count: 0,
            overflow_notice: None,
            indexing: false,
            skipped_files: 0,
        };

        let out = format_hook_error_block(
            &summary,
            Some("file:///repo/src/lib.rs"),
            Path::new("/repo/src/lib.rs"),
            Some(Path::new("/repo")),
        )
        .unwrap();
        assert!(out.starts_with("[fastlsp] 1 error in src/lib.rs:\n"));
        assert!(out.contains("L10:5 mismatched types"));
    }
}
