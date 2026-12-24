use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::Result;
use crate::tools::{
    confine_to_current_workspace, finish_report, format_uri_display, is_indexing, ToolBackend,
};

/// Hard cap on returned symbols, so that generated or very large files stay compact.
pub const MAX_OUTLINE_SYMBOLS: usize = 200;

/// Compact outline item normalized from LSP `DocumentSymbol` or `SymbolInformation`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutlineSymbol {
    pub name: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// 1-based start line.
    pub start_line: u32,
    /// 1-based end line.
    pub end_line: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<OutlineSymbol>,
}

/// Compact file outline returned by `fastlsp outline` and MCP `outline`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutlineSummary {
    pub uri: String,
    pub path: String,
    pub symbols: Vec<OutlineSymbol>,
    /// Number of symbols in the file, including nested ones.
    #[serde(default)]
    pub total_count: usize,
    #[serde(default)]
    pub truncated_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overflow_notice: Option<String>,
    /// The server had not loaded the project yet.
    #[serde(default)]
    pub indexing: bool,
}

/// Executes `outline` against the warm daemon (or sandbox fallback).
pub async fn execute_outline(backend: &ToolBackend, file: &Path) -> Result<OutlineSummary> {
    let (abs, workspace_root) = confine_to_current_workspace(file)?;
    let resp = backend
        .request(
            "lsp/outline",
            json!({
                "file": abs.display().to_string(),
                "workspace_root": workspace_root.display().to_string()
            }),
            true,
        )
        .await?;

    let cwd = std::env::current_dir().ok();
    let uri = resp
        .get("uri")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let path = format_uri_display(&uri, cwd.as_deref());
    let symbols = parse_document_symbols(resp.get("symbols").unwrap_or(&Value::Null));
    Ok(OutlineSummary {
        indexing: is_indexing(&resp),
        ..summarize_outline(uri, path, symbols, MAX_OUTLINE_SYMBOLS)
    })
}

/// Caps `symbols` at `cap` entries in total.
///
/// Outer symbols matter more than the ones nested in them, so whole nesting levels are
/// kept from the top while they fit, followed by the first symbols of the next level.
pub fn summarize_outline(
    uri: String,
    path: String,
    mut symbols: Vec<OutlineSymbol>,
    cap: usize,
) -> OutlineSummary {
    let mut level_sizes = Vec::new();
    count_levels(&symbols, 0, &mut level_sizes);
    let total_count: usize = level_sizes.iter().sum();
    let truncated_count = total_count.saturating_sub(cap);

    let overflow_notice = (truncated_count > 0).then(|| {
        let mut remaining = cap;
        let mut full_levels = 0;
        while level_sizes[full_levels] <= remaining {
            remaining -= level_sizes[full_levels];
            full_levels += 1;
        }
        truncate_level(&mut symbols, full_levels, &mut remaining);
        format!("...and {truncated_count} more of {total_count} symbols (innermost omitted first)")
    });

    OutlineSummary {
        uri,
        path,
        symbols,
        total_count,
        truncated_count,
        overflow_notice,
        indexing: false,
    }
}

/// Adds the number of symbols at each nesting level to `sizes`.
fn count_levels(symbols: &[OutlineSymbol], level: usize, sizes: &mut Vec<usize>) {
    if symbols.is_empty() {
        return;
    }
    if sizes.len() == level {
        sizes.push(0);
    }
    sizes[level] += symbols.len();
    for symbol in symbols {
        count_levels(&symbol.children, level + 1, sizes);
    }
}

/// Keeps `remaining` symbols of the level `depth` steps further down and nothing below it.
fn truncate_level(symbols: &mut Vec<OutlineSymbol>, depth: usize, remaining: &mut usize) {
    if depth > 0 {
        for symbol in symbols {
            truncate_level(&mut symbol.children, depth - 1, remaining);
        }
        return;
    }
    symbols.truncate(*remaining);
    *remaining -= symbols.len();
    for symbol in symbols {
        symbol.children.clear();
    }
}

/// Parses either hierarchical `DocumentSymbol[]` or flat `SymbolInformation[]`.
pub fn parse_document_symbols(raw: &Value) -> Vec<OutlineSymbol> {
    let Some(arr) = raw.as_array() else {
        return Vec::new();
    };
    arr.iter().filter_map(parse_symbol_entry).collect()
}

fn parse_symbol_entry(val: &Value) -> Option<OutlineSymbol> {
    let name = val.get("name")?.as_str()?.to_string();
    let kind_num = val.get("kind").and_then(Value::as_u64).unwrap_or(0);
    let kind = symbol_kind_label(kind_num).to_string();
    let detail = val
        .get("detail")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let range = val
        .get("range")
        .or_else(|| val.get("location").and_then(|l| l.get("range")))?;
    let start_line = range
        .get("start")
        .and_then(|s| s.get("line"))
        .and_then(Value::as_u64)
        .unwrap_or(0) as u32
        + 1;
    let end_line = range
        .get("end")
        .and_then(|e| e.get("line"))
        .and_then(Value::as_u64)
        .unwrap_or(start_line.saturating_sub(1) as u64) as u32
        + 1;

    let children = val
        .get("children")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_symbol_entry).collect())
        .unwrap_or_default();

    Some(OutlineSymbol {
        name,
        kind,
        detail,
        start_line,
        end_line,
        children,
    })
}

fn symbol_kind_label(kind: u64) -> &'static str {
    match kind {
        1 => "file",
        2 => "mod",
        3 => "namespace",
        4 => "pkg",
        5 => "class",
        6 => "method",
        7 => "prop",
        8 => "field",
        9 => "ctor",
        10 => "enum",
        11 => "interface",
        12 => "fn",
        13 => "var",
        14 => "const",
        15 => "string",
        16 => "num",
        17 => "bool",
        18 => "array",
        19 => "object",
        20 => "key",
        21 => "null",
        22 => "variant",
        23 => "struct",
        24 => "event",
        25 => "op",
        26 => "type_param",
        _ => "sym",
    }
}

/// Formats `OutlineSummary` into a compact, indented line-range outline.
pub fn format_outline_text(summary: &OutlineSummary) -> String {
    if summary.symbols.is_empty() {
        let found = if summary.indexing {
            "(no symbols yet)"
        } else {
            "(no symbols)"
        };
        return finish_report(vec![format!("{}: {found}", summary.path)], summary.indexing);
    }

    let mut lines = vec![format!("{}:", summary.path)];
    for sym in &summary.symbols {
        render_symbol(sym, 1, &mut lines);
    }
    lines.extend(summary.overflow_notice.clone());
    finish_report(lines, summary.indexing)
}

fn render_symbol(sym: &OutlineSymbol, depth: usize, out: &mut Vec<String>) {
    let indent = "  ".repeat(depth);
    let range = if sym.start_line == sym.end_line {
        format!("L{}", sym.start_line)
    } else {
        format!("L{}-L{}", sym.start_line, sym.end_line)
    };
    out.push(format!("{indent}{} {} ({range})", sym.kind, sym.name));
    for child in &sym.children {
        render_symbol(child, depth + 1, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hierarchical_document_symbols_into_compact_outline() {
        let raw = json!([{
            "name": "Server",
            "kind": 23,
            "range": { "start": { "line": 9, "character": 0 }, "end": { "line": 24, "character": 1 } },
            "children": [{
                "name": "start",
                "kind": 6,
                "range": { "start": { "line": 12, "character": 4 }, "end": { "line": 18, "character": 5 } }
            }]
        }]);

        let summary = summarize(parse_document_symbols(&raw), MAX_OUTLINE_SYMBOLS);
        let text = format_outline_text(&summary);
        assert!(text.contains("struct Server (L10-L25)"));
        assert!(text.contains("  method start (L13-L19)"));
        assert_eq!((summary.total_count, summary.truncated_count), (2, 0));
        assert_eq!(text.lines().count(), 3, "no notice without truncation");
    }

    fn summarize(symbols: Vec<OutlineSymbol>, cap: usize) -> OutlineSummary {
        summarize_outline(
            "file:///repo/src/lib.rs".to_string(),
            "src/lib.rs".to_string(),
            symbols,
            cap,
        )
    }

    fn symbol(name: &str, children: Vec<OutlineSymbol>) -> OutlineSymbol {
        OutlineSymbol {
            name: name.to_string(),
            kind: "class".to_string(),
            detail: None,
            start_line: 1,
            end_line: 1,
            children,
        }
    }

    #[test]
    fn truncation_keeps_outer_symbols_and_reports_the_rest() {
        let leaf = |name: &str| symbol(name, Vec::new());
        let symbols = vec![
            symbol("A", vec![symbol("a1", vec![leaf("deep")]), leaf("a2")]),
            symbol("B", vec![leaf("b1"), leaf("b2")]),
            leaf("C"),
        ];
        let names = |cap| {
            let text = format_outline_text(&summarize(symbols.clone(), cap));
            text.lines()
                .skip(1)
                .map(|line| match line.trim().strip_prefix("class ") {
                    Some(symbol) => symbol.split(' ').next().unwrap().to_string(),
                    None => line.to_string(),
                })
                .collect::<Vec<_>>()
        };

        assert_eq!(names(8), ["A", "a1", "deep", "a2", "B", "b1", "b2", "C"]);
        // The deepest level goes first, then the later symbols of the next one.
        let notice =
            |hidden| format!("...and {hidden} more of 8 symbols (innermost omitted first)");
        assert_eq!(
            names(7),
            ["A", "a1", "a2", "B", "b1", "b2", "C", &notice(1)]
        );
        assert_eq!(names(6), ["A", "a1", "a2", "B", "b1", "C", &notice(2)]);
        assert_eq!(names(3), ["A", "B", "C", &notice(5)]);
        assert_eq!(names(2), ["A", "B", &notice(6)]);
    }

    #[test]
    fn flat_outline_of_a_huge_file_is_capped() {
        let symbols = (0..5_000)
            .map(|i| symbol(&format!("s{i}"), Vec::new()))
            .collect();
        let summary = summarize(symbols, MAX_OUTLINE_SYMBOLS);
        assert_eq!(summary.symbols.len(), MAX_OUTLINE_SYMBOLS);
        assert_eq!(summary.truncated_count, 5_000 - MAX_OUTLINE_SYMBOLS);
        // Path, symbols, and notice.
        let text = format_outline_text(&summary);
        assert_eq!(text.lines().count(), MAX_OUTLINE_SYMBOLS + 2);
        assert!(text.ends_with("...and 4800 more of 5000 symbols (innermost omitted first)"));
    }
}
