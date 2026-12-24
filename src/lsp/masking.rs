//! Blanks out comments and string literals, so that text searches only find code.
//!
//! This is a tolerant scanner and not a parser: it only knows how comments and literals of
//! the supported languages start and end, and it accepts incomplete code.

use crate::daemon::root::Language;

/// Words after which a `/` starts a regular expression instead of a division.
const REGEX_KEYWORDS: &[&str] = &[
    "return",
    "typeof",
    "case",
    "in",
    "of",
    "delete",
    "void",
    "instanceof",
    "do",
    "else",
    "yield",
    "await",
    "throw",
];

/// How code is embedded in a string literal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Interpolation {
    None,
    /// `${code}`
    Dollar,
    /// `{code}`, where `{{` is an ordinary character.
    Braces,
}

#[derive(Debug, Clone, Copy)]
struct Literal {
    quote: u8,
    /// Number of quotes at each end.
    repeat: usize,
    /// Number of `#` after the closing quote.
    hashes: usize,
    multiline: bool,
    escapes: bool,
    interpolation: Interpolation,
}

/// Offset of what follows the text of a literal.
enum TextEnd {
    /// The closing quote.
    Closed(usize),
    /// The `{` of embedded code.
    Code(usize),
    Unterminated(usize),
}

impl Literal {
    fn new(quote: u8) -> Self {
        Self {
            quote,
            repeat: 1,
            hashes: 0,
            multiline: false,
            escapes: true,
            interpolation: Interpolation::None,
        }
    }

    fn closes_at(&self, rest: &[u8]) -> bool {
        let len = self.repeat + self.hashes;
        rest.len() >= len
            && rest[..self.repeat].iter().all(|&b| b == self.quote)
            && rest[self.repeat..len].iter().all(|&b| b == b'#')
    }

    /// Finds out where the text of this literal ends, starting inside of it at `from`.
    fn scan(&self, src: &[u8], from: usize) -> TextEnd {
        let mut i = from;
        while i < src.len() {
            let rest = &src[i..];
            match rest[0] {
                b'\n' if !self.multiline => return TextEnd::Unterminated(i),
                b'\\' if self.escapes => {
                    // An escaped line break continues the literal.
                    i += if rest[1..].starts_with(b"\r\n") { 3 } else { 2 };
                    continue;
                }
                _ if self.closes_at(rest) => return TextEnd::Closed(i),
                b'$' if self.interpolation == Interpolation::Dollar => {
                    if rest[1..].starts_with(b"{") {
                        return TextEnd::Code(i + 1);
                    }
                }
                b'{' if self.interpolation == Interpolation::Braces => {
                    if !rest[1..].starts_with(b"{") {
                        return TextEnd::Code(i);
                    }
                    i += 1;
                }
                _ => {}
            }
            i += 1;
        }
        TextEnd::Unterminated(src.len())
    }
}

/// Returns `content` with the text of comments, strings and regular expressions replaced by
/// spaces. Line breaks and all byte offsets stay the same, and quotes are kept.
pub fn mask_non_code(content: &str, language: Language) -> String {
    let src = content.as_bytes();
    let mut masked = src.to_vec();
    // Literals around the current position together with the open braces in their code.
    let mut enclosing: Vec<(Literal, usize)> = Vec::new();
    let mut i = 0;
    if content.starts_with("#!") && !content.starts_with("#![") {
        i = line_end(src, 0);
        blank(&mut masked, 0, i);
    }

    while i < src.len() {
        if let Some(end) = comment_end(src, i, language) {
            blank(&mut masked, i, end);
            i = end;
            continue;
        }
        // The literal whose text goes on at the given offset.
        let mut literal = None;
        match src[i] {
            // Code in a single-line literal that is still being written.
            b'\n' => enclosing.retain(|(literal, _)| literal.multiline),
            b'{' => {
                if let Some((_, depth)) = enclosing.last_mut() {
                    *depth += 1;
                }
            }
            b'}' => match enclosing.last_mut() {
                Some((_, 0)) => literal = enclosing.pop().map(|(literal, _)| (literal, i + 1)),
                Some((_, depth)) => *depth -= 1,
                None => {}
            },
            b'\'' if language == Language::Rust && !src[i + 1..].starts_with(b"\\") => {
                // Either a character or a lifetime.
                let len = content[i + 1..].chars().next().map_or(0, char::len_utf8);
                if len > 0 && src.get(i + 1 + len) == Some(&b'\'') {
                    if word_before(src, i) == b"b" {
                        blank(&mut masked, i - 1, i);
                    }
                    blank(&mut masked, i + 1, i + 1 + len);
                    i += len + 1;
                }
            }
            b'/' if is_script(language) => {
                if let Some(end) = regex_end(src, &masked, i) {
                    blank(&mut masked, i + 1, end);
                    i = end;
                    continue;
                }
            }
            b'"' | b'\'' | b'`' => {
                let (opened, prefix) = open_literal(src, i, language);
                let text = i + opened.repeat;
                // A quote without a counterpart is most likely an apostrophe in JSX text.
                if opened.multiline || !matches!(opened.scan(src, text), TextEnd::Unterminated(_)) {
                    blank(&mut masked, i - prefix, i);
                    literal = Some((opened, text));
                }
            }
            _ => {}
        }

        let Some((literal, text)) = literal else {
            i += 1;
            continue;
        };
        i = match literal.scan(src, text) {
            TextEnd::Closed(end) => {
                blank(&mut masked, text, end);
                end + literal.repeat + literal.hashes
            }
            TextEnd::Code(brace) => {
                blank(&mut masked, text, brace);
                enclosing.push((literal, 0));
                brace + 1
            }
            TextEnd::Unterminated(end) => {
                blank(&mut masked, text, end);
                end
            }
        };
    }
    // Only whole characters are replaced, because all delimiters are ASCII.
    String::from_utf8(masked).unwrap_or_else(|_| content.to_string())
}

pub(super) fn is_script(language: Language) -> bool {
    matches!(language, Language::TypeScript | Language::JavaScript)
}

fn blank(masked: &mut [u8], from: usize, to: usize) {
    let to = to.min(masked.len());
    for byte in &mut masked[from.min(to)..to] {
        if !matches!(byte, b'\n' | b'\r') {
            *byte = b' ';
        }
    }
}

fn line_end(src: &[u8], from: usize) -> usize {
    let len = src[from..].iter().position(|&b| b == b'\n');
    len.map_or(src.len(), |len| from + len)
}

/// Returns the end of the comment starting at `at`, if there is one.
fn comment_end(src: &[u8], at: usize, language: Language) -> Option<usize> {
    let rest = &src[at..];
    if language == Language::Python {
        return rest.starts_with(b"#").then(|| line_end(src, at));
    }
    if rest.starts_with(b"//") {
        return Some(line_end(src, at));
    }
    if !rest.starts_with(b"/*") {
        return None;
    }
    let mut depth = 1;
    let mut i = at + 2;
    while i < src.len() {
        if src[i..].starts_with(b"*/") {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return Some(i);
            }
        } else if language == Language::Rust && src[i..].starts_with(b"/*") {
            depth += 1;
            i += 2;
        } else {
            i += 1;
        }
    }
    Some(src.len())
}

/// Describes the literal whose opening quote is at `at`, and returns the length of the
/// prefix before that quote.
fn open_literal(src: &[u8], at: usize, language: Language) -> (Literal, usize) {
    let mut literal = Literal::new(src[at]);
    match language {
        Language::TypeScript | Language::JavaScript => {
            if literal.quote == b'`' {
                literal.multiline = true;
                literal.interpolation = Interpolation::Dollar;
            }
        }
        Language::Go => {
            if literal.quote == b'`' {
                literal.multiline = true;
                literal.escapes = false;
            }
        }
        Language::Rust => {
            literal.multiline = literal.quote == b'"';
            let hashes = src[..at].iter().rev().take_while(|&&b| b == b'#').count();
            let prefix = word_before(src, at - hashes);
            if matches!(prefix, b"r" | b"br" | b"cr") {
                literal.hashes = hashes;
                literal.escapes = false;
                return (literal, prefix.len() + hashes);
            }
            if hashes == 0 && matches!(prefix, b"b" | b"c") {
                return (literal, prefix.len());
            }
        }
        Language::Python => {
            if src[at..].starts_with(&[literal.quote; 3]) {
                literal.repeat = 3;
                literal.multiline = true;
            }
            let prefix = word_before(src, at).to_ascii_lowercase();
            if prefix.len() <= 2 && prefix.iter().all(|b| b"rbuft".contains(b)) {
                if prefix.iter().any(|b| b"ft".contains(b)) {
                    literal.interpolation = Interpolation::Braces;
                }
                return (literal, prefix.len());
            }
        }
    }
    (literal, 0)
}

/// Returns the identifier that ends right before `at`.
fn word_before(src: &[u8], at: usize) -> &[u8] {
    let is_word = |b: &&u8| b.is_ascii_alphanumeric() || **b == b'_' || !b.is_ascii();
    let len = src[..at].iter().rev().take_while(is_word).count();
    &src[at - len..at]
}

/// Returns the end of the regular expression starting at `at`, including its flags, or
/// `None` if the `/` is an operator or part of a JSX tag.
fn regex_end(src: &[u8], masked: &[u8], at: usize) -> Option<usize> {
    let before = masked[..at].iter().rposition(|b| !b.is_ascii_whitespace());
    if let Some(last) = before {
        let word = word_before(masked, last + 1);
        let allowed = if word.is_empty() {
            b"(,=:[!&|?{;+-*%~^>".contains(&masked[last])
        } else {
            REGEX_KEYWORDS.iter().any(|k| k.as_bytes() == word)
        };
        if !allowed {
            return None;
        }
    }
    let mut in_class = false;
    let mut i = at + 1;
    while i < src.len() {
        match src[i] {
            b'\n' => return None,
            b'\\' => i += 1,
            b'[' => in_class = true,
            b']' => in_class = false,
            b'/' if !in_class => {
                let flags = src[i + 1..].iter().take_while(|b| b.is_ascii_alphabetic());
                return Some(i + 1 + flags.count());
            }
            _ => {}
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Returns the remaining words, which must be exactly those that are code.
    fn words(content: &str, language: Language) -> String {
        let masked = mask_non_code(content, language);
        assert_eq!(masked.len(), content.len());
        assert_eq!(masked.matches('\n').count(), content.matches('\n').count());
        masked
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn script_comments_and_strings() {
        for (content, expected) in [
            ("a // b\nc", "a c"),
            ("a /* b\n * c */ d /** e **/ f", "a d f"),
            ("a 'b \\' c' d \"e // f\" g", "a d g"),
            ("a `b\n${c + `d ${e}` + { f: 1 }.f} g` h", "a c e f 1 f h"),
            ("a = \"/* b\"; c", "a c"),
            ("a /* b", "a"),
            ("a `b ünï", "a"),
            // Comment and quote characters in regular expressions.
            ("a = /['\"`/*]b\\/c/g; d", "a d"),
            ("return /`/.test(a)", "return test a"),
            ("a / b / c; '/'", "a b c"),
            ("(a) / b; `c` / d", "a b d"),
            // An apostrophe in JSX text.
            ("<b>Don't</b>\n<i a={c}/>", "b Don t b i a c"),
            ("#!/usr/bin/env node\na", "a"),
        ] {
            assert_eq!(words(content, Language::TypeScript), expected, "{content}");
        }
    }

    #[test]
    fn rust_comments_and_strings() {
        for (content, expected) in [
            ("/// a\n//! b\n#[c]\nfn d() {}", "c fn d"),
            ("a /* b /* c */ d */ e", "a e"),
            ("a<'b> 'c' d '\\'' e '\"' f", "a b d e f"),
            ("a \"b\nc \\\" d\" e", "a e"),
            ("a r#\"b \" c\\\"# d r\"\\\" e br\"f\" b'g' h", "a d e h"),
            ("r#type b\"c\" d", "r type d"),
        ] {
            assert_eq!(words(content, Language::Rust), expected, "{content}");
        }
    }

    #[test]
    fn python_comments_and_strings() {
        for (content, expected) in [
            ("a # b\nc // d", "a c d"),
            ("def a():\n    \"\"\"b \"c\"\n    d\"\"\"\n    e", "def a e"),
            ("a rb'b' f'{c} {{d}} {e[\"f\"]:>1}' g", "a c e 1 g"),
            ("f\"{a\nb 'c' d", "a b d"),
            ("a '# b' c", "a c"),
        ] {
            assert_eq!(words(content, Language::Python), expected, "{content}");
        }
    }

    #[test]
    fn go_comments_and_strings() {
        let content = "a // b\n/* c */ d `e\\` f '\"' g \"h\" i";
        assert_eq!(words(content, Language::Go), "a d f g i");
    }

    #[test]
    fn line_breaks_and_offsets_are_kept() {
        assert_eq!(
            mask_non_code("/* é\r\n */ a", Language::Go),
            "     \r\n    a"
        );
    }
}
