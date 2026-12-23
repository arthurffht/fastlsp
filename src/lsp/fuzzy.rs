use crate::lsp::encoding::{split_lines_crlf_safe, utf8_byte_col_to_utf16};

/// Exact resolved location of an identifier within a text document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SymbolMatch {
    /// Zero-based LSP line number.
    pub line: u32,
    /// Zero-based UTF-16 code-unit column.
    pub utf16_col: u32,
    /// Zero-based UTF-8 byte column within the line.
    pub byte_col: usize,
}

/// Locates `symbol` inside `content` using identifier word-boundary matching and
/// optional zero-based `line_hint` proximity ranking.
///
/// - When `line_hint` is `Some(hint)`, selects the occurrence nearest to `hint`
///   (breaking ties by preferring declaration-like lines, then earliest position).
/// - When `line_hint` is `None`, prefers declaration-like lines first, then earliest occurrence.
pub fn locate_symbol(content: &str, symbol: &str, line_hint: Option<u32>) -> Option<SymbolMatch> {
    if symbol.is_empty() {
        return None;
    }

    let lines = split_lines_crlf_safe(content);
    let mut candidates: Vec<(SymbolMatch, bool)> = Vec::new();

    for (idx, line_text) in lines.iter().enumerate() {
        let mut search_from = 0usize;
        while let Some(rel) = line_text[search_from..].find(symbol) {
            let byte_col = search_from + rel;
            let end_col = byte_col + symbol.len();

            if has_word_boundaries(line_text, byte_col, end_col, symbol) {
                let utf16_col = utf8_byte_col_to_utf16(line_text, byte_col);
                let is_decl = looks_like_declaration(line_text, byte_col);
                candidates.push((
                    SymbolMatch {
                        line: idx as u32,
                        utf16_col,
                        byte_col,
                    },
                    is_decl,
                ));
            }

            // Advance by at least one UTF-8 character to avoid infinite loops.
            let next_step = line_text[byte_col..]
                .chars()
                .next()
                .map_or(1, char::len_utf8);
            search_from = byte_col + next_step;
            if search_from >= line_text.len() {
                break;
            }
        }
    }

    if candidates.is_empty() {
        return None;
    }

    candidates.sort_by_key(|(m, is_decl)| match line_hint {
        Some(hint) => {
            let distance = m.line.abs_diff(hint);
            (distance, u8::from(!*is_decl), m.line, m.utf16_col)
        }
        None => (0u32, u8::from(!*is_decl), m.line, m.utf16_col),
    });

    candidates.first().map(|(m, _)| *m)
}

/// Convenience wrapper accepting a 1-based human line hint (e.g., from CLI flags).
pub fn locate_symbol_1based(
    content: &str,
    symbol: &str,
    line_hint_1based: Option<u32>,
) -> Option<SymbolMatch> {
    let hint = line_hint_1based.map(|l| l.saturating_sub(1));
    locate_symbol(content, symbol, hint)
}

fn has_word_boundaries(line: &str, start: usize, end: usize, symbol: &str) -> bool {
    let starts_with_ident = symbol.chars().next().is_some_and(is_ident_char);
    let ends_with_ident = symbol.chars().next_back().is_some_and(is_ident_char);

    if starts_with_ident {
        if let Some(prev) = line[..start].chars().next_back() {
            if is_ident_char(prev) {
                return false;
            }
        }
    }

    if ends_with_ident {
        if let Some(next) = line[end..].chars().next() {
            if is_ident_char(next) {
                return false;
            }
        }
    }

    true
}

fn is_ident_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || ch == '$'
}

fn looks_like_declaration(line: &str, byte_col: usize) -> bool {
    let prefix = line[..byte_col].trim_end();
    const DECL_KEYWORDS: &[&str] = &[
        "fn",
        "struct",
        "enum",
        "trait",
        "type",
        "const",
        "static",
        "mod",
        "def",
        "class",
        "function",
        "interface",
        "let",
        "var",
        "func",
        "export",
        "async",
    ];

    prefix
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .next_back()
        .is_some_and(|tok| DECL_KEYWORDS.contains(&tok))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_boundary_ignores_substrings() {
        let code = "let render_all = 1;\nfn render() {}\nlet pre_render = 2;\n";
        let m = locate_symbol(code, "render", None).unwrap();
        assert_eq!(m.line, 1);
        assert_eq!(m.utf16_col, 3);
    }

    #[test]
    fn off_by_n_line_hint_picks_nearest_occurrence() {
        let code = "\
fn compute(x: i32) -> i32 { x }
let a = compute(1);
let b = compute(2);
let c = compute(3);
let d = compute(4);
let e = compute(5);
";
        // Hint line 4 (0-based) is exact match for `let d = compute(4);`
        let exact = locate_symbol(code, "compute", Some(4)).unwrap();
        assert_eq!(exact.line, 4);
        assert_eq!(exact.utf16_col, 8);

        // Off-by-2 hint (line 8 -> nearest is line 5)
        let off_by = locate_symbol(code, "compute", Some(8)).unwrap();
        assert_eq!(off_by.line, 5);
    }

    #[test]
    fn no_hint_prefers_declaration_over_earlier_usage() {
        let code = "\
const first = greet();
function greet() { return 'hi'; }
";
        let m = locate_symbol(code, "greet", None).unwrap();
        assert_eq!(m.line, 1);
        assert_eq!(m.utf16_col, 9);
    }

    #[test]
    fn utf16_column_with_emoji_before_symbol() {
        let code = "const label = \"🚀\"; const target = 1;\n";
        let m = locate_symbol(code, "target", None).unwrap();
        assert_eq!(m.line, 0);
        // "const label = \"" (15) + "🚀" (2 UTF-16) + "\"; const " (9) = 26
        assert_eq!(m.utf16_col, 26);
    }

    #[test]
    fn multiple_occurrences_and_one_based_hint() {
        let code = "let x = foo(foo(1));\nlet y = foo(2);\nlet z = foo(3);\n";
        let m = locate_symbol_1based(code, "foo", Some(2)).unwrap();
        assert_eq!(m.line, 1);
        assert_eq!(m.utf16_col, 8);
    }
}
