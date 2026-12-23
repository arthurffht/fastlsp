use serde::{Deserialize, Serialize};

/// LSP zero-based line and UTF-16 code unit character offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Position {
    pub line: u32,
    pub character: u32,
}

/// LSP half-open text range `[start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Range {
    pub start: Position,
    pub end: Position,
}

/// Converts a UTF-8 byte column within a single line into a UTF-16 code-unit column.
///
/// Safely ignores a trailing `\r` (CRLF) and clamps out-of-range offsets to line end.
pub fn utf8_byte_col_to_utf16(line: &str, byte_col: usize) -> u32 {
    let clean = line.strip_suffix('\r').unwrap_or(line);
    let target = byte_col.min(clean.len());
    let mut utf16 = 0u32;
    for (idx, ch) in clean.char_indices() {
        if idx >= target {
            break;
        }
        utf16 = utf16.saturating_add(ch.len_utf16() as u32);
    }
    utf16
}

/// Converts a UTF-16 code-unit column within a single line into a UTF-8 byte column.
///
/// Safely ignores a trailing `\r` (CRLF). If `utf16_col` lands in the middle of a
/// surrogate pair, returns the start byte offset of that character.
pub fn utf16_col_to_utf8_byte(line: &str, utf16_col: u32) -> usize {
    let clean = line.strip_suffix('\r').unwrap_or(line);
    let mut acc = 0u32;
    for (idx, ch) in clean.char_indices() {
        if acc >= utf16_col {
            return idx;
        }
        let width = ch.len_utf16() as u32;
        if acc + width > utf16_col {
            return idx;
        }
        acc += width;
    }
    clean.len()
}

/// Splits document content into lines without `\n` or trailing `\r`, preserving
/// empty final lines after a trailing newline.
pub fn split_lines_crlf_safe(content: &str) -> Vec<&str> {
    content
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect()
}

/// Converts a UTF-8 byte offset within `content` to an LSP `Position` (UTF-16 column).
pub fn offset_to_position(content: &str, byte_offset: usize) -> Position {
    let clamped = byte_offset.min(content.len());
    let mut line: u32 = 0;
    let mut line_start: usize = 0;

    for (idx, b) in content.as_bytes().iter().enumerate().take(clamped) {
        if *b == b'\n' {
            line = line.saturating_add(1);
            line_start = idx + 1;
        }
    }

    let line_slice = &content[line_start..];
    let line_text = line_slice.split('\n').next().unwrap_or("");
    let col_bytes = clamped.saturating_sub(line_start);
    let character = utf8_byte_col_to_utf16(line_text, col_bytes);
    Position { line, character }
}

/// Converts an LSP `Position` (0-based line, UTF-16 column) to a UTF-8 byte offset in `content`.
pub fn position_to_offset(content: &str, pos: Position) -> usize {
    let mut current_line: u32 = 0;
    let mut line_start: usize = 0;

    for segment in content.split_inclusive('\n') {
        if current_line == pos.line {
            let without_lf = segment.strip_suffix('\n').unwrap_or(segment);
            let byte_col = utf16_col_to_utf8_byte(without_lf, pos.character);
            return line_start + byte_col;
        }
        line_start += segment.len();
        current_line = current_line.saturating_add(1);
    }

    content.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emoji_surrogate_pair_conversion() {
        // "🚀" is 4 UTF-8 bytes and 2 UTF-16 code units.
        let line = "let 🚀 = 42;";
        // 'l','e','t',' ' = 4 bytes, 4 utf16
        assert_eq!(utf8_byte_col_to_utf16(line, 4), 4);
        // After '🚀' (4 + 4 = 8 bytes), UTF-16 offset is 4 + 2 = 6
        assert_eq!(utf8_byte_col_to_utf16(line, 8), 6);
        assert_eq!(utf16_col_to_utf8_byte(line, 6), 8);
        // Mid-surrogate pair safely snaps to start of emoji
        assert_eq!(utf16_col_to_utf8_byte(line, 5), 4);
    }

    #[test]
    fn accented_chars_utf8_vs_utf16() {
        // "é" is 2 UTF-8 bytes, 1 UTF-16 code unit.
        let line = "const café = 'ação';";
        let eq_byte = line.find('=').unwrap();
        let eq_utf16 = utf8_byte_col_to_utf16(line, eq_byte);
        assert_eq!(eq_utf16, 11);
        assert_eq!(utf16_col_to_utf8_byte(line, eq_utf16), eq_byte);
    }

    #[test]
    fn crlf_multiline_round_trip() {
        let doc = "fn a() {}\r\nlet 🚀 = \"café\";\r\nfn b() {}\r\n";
        let b_offset = doc.find("fn b").unwrap();
        let pos = offset_to_position(doc, b_offset);
        assert_eq!(
            pos,
            Position {
                line: 2,
                character: 0
            }
        );
        assert_eq!(position_to_offset(doc, pos), b_offset);

        let cafe_offset = doc.find("café").unwrap();
        let cafe_pos = offset_to_position(doc, cafe_offset);
        // "let " (4) + "🚀" (2) + " = \"" (4) = 10 UTF-16 units
        assert_eq!(
            cafe_pos,
            Position {
                line: 1,
                character: 10
            }
        );
        assert_eq!(position_to_offset(doc, cafe_pos), cafe_offset);
    }

    #[test]
    fn crlf_strips_carriage_return_at_line_end() {
        let line = "hello\r";
        assert_eq!(utf8_byte_col_to_utf16(line, 6), 5);
        assert_eq!(utf16_col_to_utf8_byte(line, 10), 5);
    }
}
