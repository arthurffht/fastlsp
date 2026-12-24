use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::{FastLspError, Result};
use crate::lsp::encoding::Position;
use crate::lsp::fuzzy::locate_symbol_1based;
use crate::lsp::uri::uri_to_path;
use crate::tools::{confine_to_current_workspace, format_uri_display, SourceLines, ToolBackend};

/// Hard cap on returned reference/call sites to keep output compact and deterministic.
pub const MAX_IMPACT_REFERENCES: usize = 30;

/// Single normalized reference location returned by `impact`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImpactReference {
    pub uri: String,
    pub path: String,
    /// 1-based line number.
    pub line: u32,
    /// 1-based column number (UTF-16 code unit + 1).
    pub column: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
}

/// Per-file reference count included when results are truncated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileReferenceCount {
    pub path: String,
    pub count: usize,
}

/// Deterministic, capped impact report returned by `fastlsp impact` and MCP `impact`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImpactSummary {
    pub symbol: String,
    pub origin_uri: String,
    pub origin_position: Position,
    pub total_count: usize,
    pub shown_count: usize,
    pub truncated_count: usize,
    pub references: Vec<ImpactReference>,
    pub per_file_counts: Vec<FileReferenceCount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overflow_notice: Option<String>,
}

/// Executes `impact` by first resolving the exact `(line, col)` of `symbol` with
/// `src/lsp/fuzzy.rs` before querying the language server for references.
pub async fn execute_impact(
    backend: &ToolBackend,
    file: &Path,
    symbol: &str,
    line_hint: Option<u32>,
) -> Result<ImpactSummary> {
    let (abs, workspace_root) = confine_to_current_workspace(file)?;
    let content = fs::read_to_string(&abs)?;
    let located = locate_symbol_1based(&content, symbol, line_hint).ok_or_else(|| {
        FastLspError::SymbolNotFound {
            symbol: symbol.to_string(),
            file: abs.display().to_string(),
        }
    })?;

    let resp = backend
        .request(
            "lsp/impact",
            json!({
                "file": abs.display().to_string(),
                "workspace_root": workspace_root.display().to_string(),
                "symbol": symbol,
                "line_hint": located.line + 1
            }),
            true,
        )
        .await?;

    let cwd = std::env::current_dir().ok();
    let origin_uri = resp
        .get("uri")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let origin_position = Position {
        line: located.line,
        character: located.utf16_col,
    };
    let raw_refs = resp.get("references").unwrap_or(&Value::Null);
    Ok(summarize_impact(
        symbol,
        origin_uri,
        origin_position,
        raw_refs,
        cwd.as_deref(),
        MAX_IMPACT_REFERENCES,
    ))
}

/// Normalizes, deduplicates, sorts, and caps an LSP `textDocument/references` response.
pub fn summarize_impact(
    symbol: &str,
    origin_uri: String,
    origin_position: Position,
    raw_references: &Value,
    cwd: Option<&Path>,
    cap: usize,
) -> ImpactSummary {
    let mut seen: BTreeSet<(String, u32, u32)> = BTreeSet::new();
    let mut parsed: Vec<(String, String, u32, u32)> = Vec::new();

    if let Some(arr) = raw_references.as_array() {
        for loc in arr {
            let Some(uri) = loc.get("uri").and_then(Value::as_str) else {
                continue;
            };
            let Some(start) = loc.get("range").and_then(|r| r.get("start")) else {
                continue;
            };
            let Some(line) = start.get("line").and_then(Value::as_u64) else {
                continue;
            };
            let Some(character) = start.get("character").and_then(Value::as_u64) else {
                continue;
            };
            let line_u32 = line as u32;
            let char_u32 = character as u32;
            let display_path = format_uri_display(uri, cwd);
            if seen.insert((display_path.clone(), line_u32, char_u32)) {
                parsed.push((display_path, uri.to_string(), line_u32, char_u32));
            }
        }
    }

    parsed.sort_by(|a, b| a.0.cmp(&b.0).then(a.2.cmp(&b.2)).then(a.3.cmp(&b.3)));

    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for (display_path, _, _, _) in &parsed {
        *counts.entry(display_path.clone()).or_insert(0) += 1;
    }

    let mut per_file_counts: Vec<FileReferenceCount> = counts
        .into_iter()
        .map(|(path, count)| FileReferenceCount { path, count })
        .collect();
    per_file_counts.sort_by(|a, b| b.count.cmp(&a.count).then(a.path.cmp(&b.path)));

    let total_count = parsed.len();
    let limit = cap.min(MAX_IMPACT_REFERENCES);
    let truncated_count = total_count.saturating_sub(limit);

    let mut source = SourceLines::default();
    let references: Vec<ImpactReference> = parsed
        .into_iter()
        .take(limit)
        .map(|(path, uri, line0, char0)| {
            let snippet = uri_to_path(&uri)
                .ok()
                .and_then(|disk_path| source.read_line_snippet(&disk_path, line0, 100));
            ImpactReference {
                uri,
                path,
                line: line0 + 1,
                column: char0 + 1,
                snippet,
            }
        })
        .collect();

    let overflow_notice = if truncated_count > 0 {
        let top_files: Vec<String> = per_file_counts
            .iter()
            .take(8)
            .map(|fc| format!("{}: {}", fc.path, fc.count))
            .collect();
        let more_files = if per_file_counts.len() > 8 {
            format!(", +{} more files", per_file_counts.len() - 8)
        } else {
            String::new()
        };
        Some(format!(
            "...and {truncated_count} more across {} files ({}{more_files})",
            per_file_counts.len(),
            top_files.join(", ")
        ))
    } else {
        None
    };

    ImpactSummary {
        symbol: symbol.to_string(),
        origin_uri,
        origin_position,
        total_count,
        shown_count: references.len(),
        truncated_count,
        references,
        per_file_counts,
        overflow_notice,
    }
}

/// Formats `ImpactSummary` into a compact, deterministic text report.
pub fn format_impact_text(summary: &ImpactSummary) -> String {
    if summary.total_count == 0 {
        return format!("No references found for '{}'.", summary.symbol);
    }

    let mut lines = Vec::with_capacity(summary.references.len() + 2);
    lines.push(format!(
        "References for '{}' ({} total across {} files):",
        summary.symbol,
        summary.total_count,
        summary.per_file_counts.len()
    ));
    for r in &summary.references {
        match &r.snippet {
            Some(snip) => lines.push(format!("  {}:{}:{}  {snip}", r.path, r.line, r.column)),
            None => lines.push(format!("  {}:{}:{}", r.path, r.line, r.column)),
        }
    }
    if let Some(notice) = &summary.overflow_notice {
        lines.push(notice.clone());
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_impact_references_at_30_with_per_file_summary() {
        let mut raw = Vec::new();
        for i in 0..45u32 {
            let file = if i < 25 {
                "file:///repo/src/a.rs"
            } else {
                "file:///repo/src/b.rs"
            };
            raw.push(json!({
                "uri": file,
                "range": {
                    "start": { "line": i, "character": 4 },
                    "end": { "line": i, "character": 10 }
                }
            }));
        }

        let summary = summarize_impact(
            "compute",
            "file:///repo/src/a.rs".to_string(),
            Position {
                line: 0,
                character: 4,
            },
            &Value::Array(raw),
            None,
            MAX_IMPACT_REFERENCES,
        );

        assert_eq!(summary.total_count, 45);
        assert_eq!(summary.shown_count, 30);
        assert_eq!(summary.truncated_count, 15);
        assert_eq!(summary.references.len(), 30);
        assert_eq!(summary.per_file_counts.len(), 2);
        assert_eq!(summary.per_file_counts[0].count, 25);
        assert_eq!(summary.per_file_counts[1].count, 20);
        let notice = summary.overflow_notice.as_deref().unwrap();
        assert!(notice.contains("...and 15 more across 2 files"));
        assert!(notice.contains("25"));
        assert!(notice.contains("20"));
    }
}
