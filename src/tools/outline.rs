use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::Result;
use crate::tools::{confine_to_current_workspace, format_uri_display, ToolBackend};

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

    Ok(OutlineSummary { uri, path, symbols })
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
        return format!("{}: (no symbols)", summary.path);
    }

    let mut lines = vec![format!("{}:", summary.path)];
    for sym in &summary.symbols {
        render_symbol(sym, 1, &mut lines);
    }
    lines.join("\n")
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

        let summary = OutlineSummary {
            uri: "file:///repo/src/lib.rs".to_string(),
            path: "src/lib.rs".to_string(),
            symbols: parse_document_symbols(&raw),
        };
        let text = format_outline_text(&summary);
        assert!(text.contains("struct Server (L10-L25)"));
        assert!(text.contains("  method start (L13-L19)"));
    }
}
