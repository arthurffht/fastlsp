use serde_json::Value;

use crate::daemon::root::Language;
use crate::lsp::encoding::{split_lines_crlf_safe, utf8_byte_col_to_utf16, Position};
use crate::lsp::masking::{is_script, mask_non_code};

/// Longest parameter list that is read to tell a method declaration from a call.
const MAX_SIGNATURE_LEN: usize = 8 * 1024;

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

impl SymbolMatch {
    pub fn position(self) -> Position {
        Position {
            line: self.line,
            character: self.utf16_col,
        }
    }
}

/// Symbol found by [`resolve_symbol`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSymbol {
    /// Name as written in the document, which may differ in case from the requested one.
    pub name: String,
    pub at: SymbolMatch,
}

/// One occurrence of an identifier in a document.
#[derive(Debug, Clone, Copy)]
struct Occurrence {
    at: SymbolMatch,
    /// Neither in a comment nor in a string.
    in_code: bool,
    is_declaration: bool,
}

/// Finds out which identifier of a document `symbol` stands for.
///
/// `document_symbols` is the response of the language server to
/// `textDocument/documentSymbol`, or null. In order of preference, this returns
///
/// 1. the occurrence in the line `line_hint` (zero-based), because it was asked for explicitly,
/// 2. a symbol of the server with exactly this name,
/// 3. a symbol of the server whose qualified name ends with it, such as `(*Router).Match`,
/// 4. any other occurrence in the code, see [`locate_symbol`],
/// 5. a symbol of the server that only differs in case.
///
/// Among several symbols of the server, the one nearest to `line_hint` wins, or else the
/// outermost one.
pub fn resolve_symbol(
    content: &str,
    symbol: &str,
    line_hint: Option<u32>,
    language: Language,
    document_symbols: &Value,
) -> Option<ResolvedSymbol> {
    if symbol.is_empty() {
        return None;
    }
    let source = Source::new(content, language);
    let occurrences = source.occurrences(symbol);
    let found = |at: SymbolMatch| {
        Some(ResolvedSymbol {
            name: symbol.to_string(),
            at,
        })
    };
    let mut declared = Vec::new();
    collect_declared(document_symbols, 0, &mut declared);

    let exact = nearest_declared(&declared, line_hint, |declared| {
        (declared.name == symbol).then_some(occurrences.as_slice())
    });
    if let Some(hint) = line_hint {
        let hinted = exact.filter(|at| at.line == hint).or_else(|| {
            let in_line = occurrences.iter().filter(|o| o.at.line == hint);
            best_occurrence(in_line, line_hint)
        });
        if let Some(at) = hinted {
            return found(at);
        }
    }
    if let Some(at) = exact {
        return found(at);
    }
    let qualified = nearest_declared(&declared, line_hint, |declared| {
        let start = declared.name.len().checked_sub(symbol.len())?;
        let is_suffix = declared.name.ends_with(symbol)
            && has_word_boundaries(declared.name, start, declared.name.len(), symbol);
        is_suffix.then_some(occurrences.as_slice())
    });
    if let Some(at) = qualified.or_else(|| best_occurrence(&occurrences, line_hint)) {
        return found(at);
    }

    let lowercase = symbol.to_lowercase();
    declared.retain(|declared| declared.name.to_lowercase() == lowercase);
    declared
        .iter()
        .filter_map(|symbol| {
            let occurrences = source.occurrences(symbol.name);
            let at = symbol.find_identifier(&occurrences)?;
            Some((symbol.rank(at, line_hint), symbol.name, at))
        })
        .min_by_key(|&(rank, ..)| rank)
        .map(|(_, name, at)| ResolvedSymbol {
            name: name.to_string(),
            at,
        })
}

/// Locates `symbol` inside the code of `content` using identifier word-boundary matching and
/// optional zero-based `line_hint` proximity ranking. Comments and strings are skipped.
///
/// - When `line_hint` is `Some(hint)`, selects the occurrence nearest to `hint`
///   (breaking ties by preferring declaration-like lines, then earliest position).
/// - When `line_hint` is `None`, prefers declaration-like lines first, then earliest occurrence.
pub fn locate_symbol(
    content: &str,
    symbol: &str,
    line_hint: Option<u32>,
    language: Language,
) -> Option<SymbolMatch> {
    let occurrences = Source::new(content, language).occurrences(symbol);
    best_occurrence(&occurrences, line_hint)
}

/// Returns whether `symbol` occurs anywhere in `content`, regardless of case and context.
/// If not, there is no need to ask a language server for it.
pub fn is_mentioned(content: &str, symbol: &str) -> bool {
    !symbol.is_empty()
        && (content.contains(symbol) || content.to_lowercase().contains(&symbol.to_lowercase()))
}

fn best_occurrence<'a>(
    occurrences: impl IntoIterator<Item = &'a Occurrence>,
    line_hint: Option<u32>,
) -> Option<SymbolMatch> {
    occurrences
        .into_iter()
        .filter(|occurrence| occurrence.in_code)
        .min_by_key(
            |Occurrence {
                 at, is_declaration, ..
             }| {
                let distance = line_hint.map_or(0, |hint| at.line.abs_diff(hint));
                (distance, !is_declaration, at.line, at.utf16_col)
            },
        )
        .map(|occurrence| occurrence.at)
}

/// Symbol reported by a language server.
struct DeclaredSymbol<'a> {
    name: &'a str,
    /// Nesting level.
    depth: usize,
    /// Range of the identifier, or of the whole declaration if the server tells no more.
    range: std::ops::Range<(u32, u32)>,
}

impl DeclaredSymbol<'_> {
    /// Returns the identifier among `occurrences`. There is none if the symbol only has a
    /// made-up name, like callbacks and default exports.
    fn find_identifier(&self, occurrences: &[Occurrence]) -> Option<SymbolMatch> {
        occurrences
            .iter()
            .filter(|o| self.range.contains(&(o.at.line, o.at.utf16_col)))
            .min_by_key(|o| (!o.in_code, !o.is_declaration, o.at.line, o.at.utf16_col))
            .map(|occurrence| occurrence.at)
    }

    fn rank(&self, at: SymbolMatch, line_hint: Option<u32>) -> (u32, usize, u32, u32) {
        let distance = line_hint.map_or(0, |hint| at.line.abs_diff(hint));
        (distance, self.depth, at.line, at.utf16_col)
    }
}

/// Returns the best position among the symbols for which `matching` returns occurrences.
fn nearest_declared<'a>(
    declared: &[DeclaredSymbol],
    line_hint: Option<u32>,
    matching: impl Fn(&DeclaredSymbol) -> Option<&'a [Occurrence]>,
) -> Option<SymbolMatch> {
    declared
        .iter()
        .filter_map(|symbol| {
            let at = symbol.find_identifier(matching(symbol)?)?;
            Some((symbol.rank(at, line_hint), at))
        })
        .min_by_key(|&(rank, _)| rank)
        .map(|(_, at)| at)
}

/// Flattens either hierarchical `DocumentSymbol[]` or flat `SymbolInformation[]`.
fn collect_declared<'a>(symbols: &'a Value, depth: usize, out: &mut Vec<DeclaredSymbol<'a>>) {
    let point = |range: &Value, end: &str| {
        let number = |name: &str| u32::try_from(range[end][name].as_u64()?).ok();
        Some((number("line")?, number("character")?))
    };
    for symbol in symbols.as_array().into_iter().flatten() {
        let range = ["/selectionRange", "/location/range", "/range"]
            .iter()
            .find_map(|path| symbol.pointer(path));
        if let (Some(name), Some(range)) = (symbol["name"].as_str(), range) {
            if let (Some(start), Some(end)) = (point(range, "start"), point(range, "end")) {
                out.push(DeclaredSymbol {
                    // Property names may be quoted.
                    name: name.trim_matches(['"', '\'', '`']),
                    depth,
                    range: start..end,
                });
            }
        }
        collect_declared(&symbol["children"], depth + 1, out);
    }
}

/// Document prepared for searching identifiers.
struct Source<'a> {
    lines: Vec<&'a str>,
    /// The document without comments and strings, with the same offsets.
    code: String,
    language: Language,
}

impl<'a> Source<'a> {
    fn new(content: &'a str, language: Language) -> Self {
        Self {
            lines: split_lines_crlf_safe(content),
            code: mask_non_code(content, language),
            language,
        }
    }

    /// Returns all occurrences of the identifier `symbol`, including those in comments.
    fn occurrences(&self, symbol: &str) -> Vec<Occurrence> {
        let mut found = Vec::new();
        if symbol.is_empty() {
            return found;
        }
        let mut line_start = 0;
        for ((idx, line), code_line) in self.lines.iter().enumerate().zip(self.code.split('\n')) {
            for (byte_col, _) in line.match_indices(symbol) {
                let end_col = byte_col + symbol.len();
                if !has_word_boundaries(line, byte_col, end_col, symbol) {
                    continue;
                }
                let in_code = code_line.get(byte_col..end_col) == Some(symbol);
                found.push(Occurrence {
                    at: SymbolMatch {
                        line: idx as u32,
                        utf16_col: utf8_byte_col_to_utf16(line, byte_col),
                        byte_col,
                    },
                    in_code,
                    is_declaration: in_code
                        && (looks_like_declaration(code_line, byte_col)
                            || is_script(self.language)
                                && looks_like_member(
                                    &self.code,
                                    line_start + byte_col,
                                    line_start + end_col,
                                )),
                });
            }
            line_start += code_line.len() + 1;
        }
        found
    }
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
    // The `*` belongs to a generator function.
    let prefix = line[..byte_col].trim_end().trim_end_matches('*');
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

/// Returns true if the identifier at `start..end` of the masked TypeScript or JavaScript
/// `code` looks like a member declared by a class, interface or object literal:
///
/// - `match(path: string): Result` or `match(path) {`, where a call has neither a type nor a
///   body after its arguments,
/// - `async match(`, `get match(`, `readonly match:` and others with a modifier.
fn looks_like_member(code: &str, start: usize, end: usize) -> bool {
    const MODIFIERS: &[&str] = &[
        "public",
        "private",
        "protected",
        "static",
        "readonly",
        "abstract",
        "override",
        "accessor",
        "async",
        "get",
        "set",
    ];
    let before = &code[..start];
    let statement = before.rfind(['\n', '{', '}', ';']).map_or(0, |at| at + 1);
    // Generators and private names have a sigil in front of the name.
    let prefix = before[statement..].trim_end_matches(['*', '#', ' ', '\t']);
    if !prefix.split_whitespace().all(|w| MODIFIERS.contains(&w)) {
        return false;
    }
    let has_modifier = !prefix.trim().is_empty();

    let after = &code[end..];
    let after = after.strip_prefix(['?', '!']).unwrap_or(after);
    // Unlike a method, the condition of `match ? (a) : b` is followed by a space.
    if after.len() == code[end..].len() || !after.starts_with(char::is_whitespace) {
        let rest = after.trim_start();
        let rest = if rest.starts_with('<') {
            after_group(rest, b'<', b'>')
                .unwrap_or_default()
                .trim_start()
        } else {
            rest
        };
        if rest.starts_with('(') {
            return has_modifier
                || after_group(rest, b'(', b')')
                    .is_some_and(|rest| rest.trim_start().starts_with([':', '{']));
        }
    }
    has_modifier
        && after
            .trim_start_matches([' ', '\t'])
            .starts_with([':', '=', ';', '\r', '\n'])
}

/// Returns what follows the group that `text` starts with.
fn after_group(text: &str, open: u8, close: u8) -> Option<&str> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    for (i, &byte) in bytes.iter().enumerate().take(MAX_SIGNATURE_LEN) {
        if byte == open {
            depth += 1;
        } else if byte == close && !(close == b'>' && bytes[i - 1] == b'=') {
            depth -= 1;
            if depth == 0 {
                return Some(&text[i + 1..]);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Shortened copy of an interface whose method name also occurs in its documentation.
    const ROUTER: &str = "\
/**
 * Decides which routes match a request.
 */
export interface Router<T> {
  name: string // match

  /**
   * Finds the handlers.
   *
   * @returns The result of the match.
   */
  match(method: string, path: string): Result<T>
}

const log = 'no match'
export const run = (router: Router<any>) => {
  router.match('GET', '/')
}
";

    /// One-based line and column of the text fallback.
    fn locate(code: &str, symbol: &str, language: Language) -> Option<(u32, u32)> {
        let at = locate_symbol(code, symbol, None, language)?;
        Some((at.line + 1, at.utf16_col + 1))
    }

    /// One-based line and column found with the help of a server.
    fn resolve(code: &str, symbol: &str, hint: Option<u32>, symbols: &Value) -> (String, u32, u32) {
        let hint = hint.map(|line| line - 1);
        let found = resolve_symbol(code, symbol, hint, Language::TypeScript, symbols).unwrap();
        (found.name, found.at.line + 1, found.at.utf16_col + 1)
    }

    /// `DocumentSymbol` whose identifier is at the one-based `line` and `column`.
    fn declared(name: &str, line: u32, column: u32, children: Value) -> Value {
        let len = name.len() as u32;
        json!({
            "name": name,
            "kind": 6,
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 99, "character": 0 }
            },
            "selectionRange": {
                "start": { "line": line - 1, "character": column - 1 },
                "end": { "line": line - 1, "character": column - 1 + len }
            },
            "children": children
        })
    }

    #[test]
    fn word_boundary_ignores_substrings() {
        let code = "let render_all = 1;\nfn render() {}\nlet pre_render = 2;\n";
        let m = locate_symbol(code, "render", None, Language::TypeScript).unwrap();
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
        let exact = locate_symbol(code, "compute", Some(4), Language::TypeScript).unwrap();
        assert_eq!(exact.line, 4);
        assert_eq!(exact.utf16_col, 8);

        // Off-by-2 hint (line 8 -> nearest is line 5)
        let off_by = locate_symbol(code, "compute", Some(8), Language::TypeScript).unwrap();
        assert_eq!(off_by.line, 5);
    }

    #[test]
    fn no_hint_prefers_declaration_over_earlier_usage() {
        let code = "\
const first = greet();
function greet() { return 'hi'; }
";
        let m = locate_symbol(code, "greet", None, Language::TypeScript).unwrap();
        assert_eq!(m.line, 1);
        assert_eq!(m.utf16_col, 9);
    }

    #[test]
    fn utf16_column_with_emoji_before_symbol() {
        let code = "const label = \"🚀\"; const target = 1;\n";
        let m = locate_symbol(code, "target", None, Language::TypeScript).unwrap();
        assert_eq!(m.line, 0);
        // "const label = \"" (15) + "🚀" (2 UTF-16) + "\"; const " (9) = 26
        assert_eq!(m.utf16_col, 26);
    }

    #[test]
    fn multiple_occurrences_in_the_hinted_line() {
        let code = "let x = foo(foo(1));\nlet y = foo(2);\nlet z = foo(3);\n";
        let m = locate_symbol(code, "foo", Some(1), Language::Rust).unwrap();
        assert_eq!(m.line, 1);
        assert_eq!(m.utf16_col, 8);
    }

    #[test]
    fn documentation_is_not_a_declaration() {
        assert_eq!(locate(ROUTER, "match", Language::TypeScript), Some((12, 3)));
        // Not even when the hint is inside of it.
        let near = |hint| locate_symbol(ROUTER, "match", Some(hint), Language::TypeScript);
        assert_eq!(near(1).unwrap().line, 11);
        assert_eq!(near(9).unwrap().line, 11);
        assert_eq!(near(16).unwrap().line, 16);
    }

    #[test]
    fn comments_and_strings_are_skipped_in_all_languages() {
        for (language, code, expected) in [
            (Language::TypeScript, "// run\nrun()", Some((2, 1))),
            (Language::TypeScript, "/* run\n run */ run()", Some((2, 9))),
            (
                Language::JavaScript,
                "a('run', \"run\", `run`, run)",
                Some((1, 24)),
            ),
            (Language::JavaScript, "a(`run ${run}`)", Some((1, 10))),
            (Language::Rust, "/// fn run\n//! run\nrun();", Some((3, 1))),
            (Language::Rust, "a(\"fn run\");\nrun();", Some((2, 1))),
            (Language::Go, "// run does it.\nrun()", Some((2, 1))),
            (Language::Python, "# def run\nrun()", Some((2, 1))),
            (
                Language::Python,
                "\"\"\"\ndef run\n\"\"\"\nrun()",
                Some((4, 1)),
            ),
            // A symbol that is only written about cannot be located.
            (Language::TypeScript, "// run\n'run'", None),
        ] {
            assert_eq!(locate(code, "run", language), expected, "{code}");
        }
    }

    #[test]
    fn script_members_are_declarations() {
        for member in [
            "match(method: string, path: string): Result<T>",
            "match(\n    method: string,\n    path = f(1)\n  ): Result<T>",
            "match<T extends () => void>(a: T): T",
            "match?(a: string): void",
            "match(a) {",
            "match() { return 1 }",
            "async match(a)",
            "async *match(a)",
            "* match(a) {",
            "#match(a) {",
            "public static override match(a)",
            "readonly match: string",
            "private readonly match?: string",
            "static match = 1",
            "private match;",
            "get match()",
            "set match(value)",
        ] {
            let code = format!("a.match(1)\nmatch(2)\nclass A {{\n  {member}\n}}\n");
            let (line, _) = locate(&code, "match", Language::TypeScript).unwrap();
            assert_eq!(line, 4, "{member}");
        }
        let one_line = "match(1); class A { match(a) { } }";
        assert_eq!(
            locate(one_line, "match", Language::JavaScript),
            Some((1, 21))
        );
    }

    #[test]
    fn script_calls_are_not_declarations() {
        for call in [
            "x.match(a) {",
            "match(a, b)",
            "match(a);",
            "await match(a)",
            "return match(a)",
            "if (match(a)) {",
            "a ? match(a) : b",
            "match ? (a) : b",
            "match = 1",
            "match(",
            "a?.match(b)",
        ] {
            // Otherwise the declaration would not be preferred to the earlier line.
            let code = format!("{call}\nfunction match() {{}}\n");
            assert_eq!(
                locate(&code, "match", Language::TypeScript),
                Some((2, 10)),
                "{call}"
            );
        }
    }

    #[test]
    fn symbols_of_the_server_come_first() {
        let code = "\
function outer() { const find = 1 }
class Finder {
  // find
  find = () => 2
}
find()
";
        let symbols = json!([
            declared("outer", 1, 10, json!([declared("find", 1, 26, json!([]))])),
            declared("Finder", 2, 7, json!([declared("find", 4, 3, json!([]))])),
        ]);
        let at = |symbol, hint| resolve(code, symbol, hint, &symbols);
        assert_eq!(at("find", None), ("find".to_string(), 1, 26));
        // The hinted line itself wins, and otherwise the nearest symbol.
        assert_eq!(at("find", Some(6)), ("find".to_string(), 6, 1));
        assert_eq!(at("find", Some(4)), ("find".to_string(), 4, 3));
        assert_eq!(at("find", Some(3)), ("find".to_string(), 4, 3));
        assert_eq!(at("Finder", Some(1)), ("Finder".to_string(), 2, 7));
        assert_eq!(at("finder", None), ("Finder".to_string(), 2, 7));

        // The outermost symbol is the most likely one.
        let code = "class A { run() {} }\nfunction run() {}\n";
        let symbols = json!([
            declared("A", 1, 7, json!([declared("run", 1, 11, json!([]))])),
            declared("run", 2, 10, json!([])),
        ]);
        assert_eq!(resolve(code, "run", None, &symbols).1, 2);
    }

    #[test]
    fn exact_code_beats_symbols_that_differ_in_case() {
        let code = "import { request } from 'lib'\nclass Request {}\n";
        let symbols = json!([declared("Request", 2, 7, json!([]))]);
        assert_eq!(resolve(code, "request", None, &symbols).1, 1);
        assert_eq!(
            resolve(code, "REQUEST", None, &symbols),
            ("Request".to_string(), 2, 7)
        );
    }

    #[test]
    fn qualified_and_quoted_names_match() {
        let code = "x.Match()\nfunc (r *Router) Match() {}\n";
        let mut method = declared("(*Router).Match", 2, 18, json!([]));
        assert_eq!(resolve(code, "Match", None, &json!([method])).1, 2);
        method["name"] = json!("(*Router).ReMatch");
        assert_eq!(resolve(code, "Match", None, &json!([method])).1, 1);

        let code = "a.size\ninterface A { 'size': 1 }\n";
        let symbols = json!([declared("'size'", 2, 15, json!([]))]);
        assert_eq!(
            resolve(code, "size", None, &symbols),
            ("size".to_string(), 2, 16)
        );
    }

    #[test]
    fn flat_and_unusable_symbols_are_handled() {
        // `SymbolInformation` covers the whole declaration, including its documentation.
        let flat = json!([{
            "name": "match",
            "kind": 6,
            "location": {
                "uri": "file:///router.ts",
                "range": {
                    "start": { "line": 6, "character": 2 },
                    "end": { "line": 11, "character": 48 }
                }
            }
        }]);
        assert_eq!(resolve(ROUTER, "match", None, &flat).1, 12);
        // The range of a made-up name does not contain it, so only the text is left.
        let made_up = json!([declared("match", 4, 8, json!([])), { "name": "match" }, 1]);
        assert_eq!(resolve(ROUTER, "match", None, &made_up).1, 12);
        assert_eq!(resolve(ROUTER, "match", Some(17), &Value::Null).1, 17);
        for symbol in ["", "missing"] {
            assert_eq!(
                resolve_symbol(ROUTER, symbol, None, Language::TypeScript, &flat),
                None
            );
        }
        assert!(is_mentioned("fn Run() {}", "run") && !is_mentioned("fn", ""));
    }
}
