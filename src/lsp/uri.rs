use std::path::{Path, PathBuf};

use crate::error::{FastLspError, Result};

/// Strips Windows extended-length path prefixes (`\\?\` and `\\?\UNC\`).
pub fn strip_windows_verbatim_prefix(raw: &str) -> String {
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.to_string()
    }
}

/// Formats `path` for users, who do not expect the prefix of canonical Windows paths.
pub fn display_path(path: &Path) -> String {
    strip_windows_verbatim_prefix(&path.to_string_lossy())
}

/// Removes the prefixes that [`strip_windows_verbatim_prefix`] strips from every path in `text`.
pub fn strip_verbatim_prefixes(text: &str) -> String {
    text.replace(r"\\?\UNC\", r"\\").replace(r"\\?\", "")
}

/// Converts a filesystem path into a canonical `file://` URI.
///
/// Guarantees:
/// - Strips Windows `\\?\` and `\\?\UNC\` extended prefixes.
/// - Normalizes path separators to `/`.
/// - Uppercases Windows drive letters (`c:\...` -> `file:///C:/...`).
/// - Applies RFC 3986 percent-encoding to non-unreserved bytes in each segment.
pub fn path_to_uri(path: &Path) -> Result<String> {
    let raw = path
        .to_str()
        .ok_or_else(|| FastLspError::Protocol("path contains invalid UTF-8".to_string()))?;
    path_str_to_uri(raw)
}

/// Converts a raw path string (Windows or Unix style) into a canonical `file://` URI.
pub fn path_str_to_uri(raw: &str) -> Result<String> {
    if raw.is_empty() {
        return Err(FastLspError::Protocol(
            "cannot convert empty path to URI".to_string(),
        ));
    }

    let stripped = strip_windows_verbatim_prefix(raw);
    let normalized = stripped.replace('\\', "/");

    // UNC path: //server/share/path -> file://server/share/path
    if let Some(unc_rest) = normalized.strip_prefix("//") {
        let mut parts = unc_rest.splitn(2, '/');
        let host = parts.next().unwrap_or("");
        if host.is_empty() {
            return Err(FastLspError::Protocol(format!("invalid UNC path: {raw}")));
        }
        let remainder = parts.next().unwrap_or("");
        let encoded_rest = encode_path_segments(remainder);
        if encoded_rest.is_empty() {
            return Ok(format!("file://{host}/"));
        }
        return Ok(format!("file://{host}/{encoded_rest}"));
    }

    // Windows drive path: C:/foo/bar or c:/foo/bar
    if let Some((drive, rest)) = split_windows_drive(&normalized) {
        let upper_drive = drive.to_ascii_uppercase();
        let trimmed = rest.trim_start_matches('/');
        if trimmed.is_empty() {
            return Ok(format!("file:///{upper_drive}:/"));
        }
        let encoded_rest = encode_path_segments(trimmed);
        return Ok(format!("file:///{upper_drive}:/{encoded_rest}"));
    }

    // Standard POSIX absolute path
    if normalized.starts_with('/') {
        let trimmed = normalized.trim_start_matches('/');
        if trimmed.is_empty() {
            return Ok("file:///".to_string());
        }
        let encoded_rest = encode_path_segments(trimmed);
        return Ok(format!("file:///{encoded_rest}"));
    }

    Err(FastLspError::Protocol(format!(
        "path must be absolute to convert to file:// URI: {raw}"
    )))
}

/// Normalizes an existing `file://` URI into canonical `fastlsp` form.
pub fn normalize_uri(uri: &str) -> Result<String> {
    let path = uri_to_canonical_string(uri)?;
    path_str_to_uri(&path)
}

/// Converts a `file://` URI back into a platform `PathBuf`.
pub fn uri_to_path(uri: &str) -> Result<PathBuf> {
    let canonical = uri_to_canonical_string(uri)?;
    #[cfg(windows)]
    {
        Ok(PathBuf::from(canonical.replace('/', "\\")))
    }
    #[cfg(not(windows))]
    {
        Ok(PathBuf::from(canonical))
    }
}

/// Decodes a `file://` URI to a forward-slash canonical path string (platform-independent).
pub fn uri_to_canonical_string(uri: &str) -> Result<String> {
    let rest = uri
        .strip_prefix("file://")
        .ok_or_else(|| FastLspError::Protocol(format!("expected file:// URI, got: {uri}")))?;

    // Handle file://localhost/...
    let rest = if let Some(after_local) = rest.strip_prefix("localhost/") {
        format!("/{after_local}")
    } else {
        rest.to_string()
    };

    if let Some(after_slash) = rest.strip_prefix('/') {
        let decoded = percent_decode(after_slash)?;
        let decoded = strip_windows_verbatim_prefix(&decoded).replace('\\', "/");
        let decoded_trimmed = decoded.trim_start_matches('/');

        if let Some((drive, tail)) = split_windows_drive(decoded_trimmed) {
            let upper = drive.to_ascii_uppercase();
            let tail_clean = tail.trim_start_matches('/');
            if tail_clean.is_empty() {
                return Ok(format!("{upper}:/"));
            }
            return Ok(format!("{upper}:/{tail_clean}"));
        }

        if decoded_trimmed.is_empty() {
            return Ok("/".to_string());
        }
        return Ok(format!("/{decoded_trimmed}"));
    }

    // UNC URI: file://host/share/path
    let decoded = percent_decode(&rest)?;
    Ok(format!("//{decoded}"))
}

fn split_windows_drive(s: &str) -> Option<(char, &str)> {
    let bytes = s.as_bytes();
    if bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || bytes[2] == b'/')
    {
        return Some((bytes[0] as char, &s[2..]));
    }
    None
}

fn encode_path_segments(path: &str) -> String {
    path.split('/')
        .map(percent_encode_segment)
        .collect::<Vec<_>>()
        .join("/")
}

/// RFC 3986 percent-encoding for a URI path segment.
/// Leaves unreserved characters (`ALPHA / DIGIT / "-" / "." / "_" / "~"`) unencoded.
fn percent_encode_segment(segment: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if is_rfc3986_unreserved(byte) {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0F) as usize] as char);
        }
    }
    out
}

fn is_rfc3986_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')
}

fn percent_decode(input: &str) -> Result<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(FastLspError::Protocol(format!(
                    "truncated percent-escape in URI: {input}"
                )));
            }
            let hi = hex_val(bytes[i + 1]).ok_or_else(|| {
                FastLspError::Protocol(format!("invalid hex digit in URI: {input}"))
            })?;
            let lo = hex_val(bytes[i + 2]).ok_or_else(|| {
                FastLspError::Protocol(format!("invalid hex digit in URI: {input}"))
            })?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out)
        .map_err(|_| FastLspError::Protocol(format!("URI decoded to invalid UTF-8: {input}")))
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_displayed_without_verbatim_prefixes() {
        for (path, expected) in [
            (r"\\?\C:\repo\app", r"C:\repo\app"),
            (r"\\?\UNC\host\share\app", r"\\host\share\app"),
            (r"C:\repo\app", r"C:\repo\app"),
            ("/repo/app", "/repo/app"),
        ] {
            assert_eq!(display_path(Path::new(path)), expected);
        }
    }

    #[test]
    fn verbatim_prefixes_are_removed_anywhere_in_a_message() {
        assert_eq!(
            strip_verbatim_prefixes(r"'\\?\C:\a b.rs' is outside \\?\UNC\host\share"),
            r"'C:\a b.rs' is outside \\host\share"
        );
        assert_eq!(strip_verbatim_prefixes("/repo/a.rs"), "/repo/a.rs");
    }

    #[test]
    fn windows_verbatim_and_drive_casing_normalized() {
        let uri = path_str_to_uri(r"\\?\c:\Users\Arthur\my project\src\main.rs").unwrap();
        assert_eq!(uri, "file:///C:/Users/Arthur/my%20project/src/main.rs");

        let back = uri_to_canonical_string(&uri).unwrap();
        assert_eq!(back, "C:/Users/Arthur/my project/src/main.rs");
    }

    #[test]
    fn unicode_and_special_chars_round_trip() {
        let raw = "/home/arthur/café/ação #1/file (test).py";
        let uri = path_str_to_uri(raw).unwrap();
        assert_eq!(
            uri,
            "file:///home/arthur/caf%C3%A9/a%C3%A7%C3%A3o%20%231/file%20%28test%29.py"
        );
        let decoded = uri_to_canonical_string(&uri).unwrap();
        assert_eq!(decoded, raw);
    }

    #[test]
    fn normalize_uri_handles_percent_encoded_drive_colon() {
        let normalized = normalize_uri("file:///c%3A/dev/fastlsp/Cargo.toml").unwrap();
        assert_eq!(normalized, "file:///C:/dev/fastlsp/Cargo.toml");
    }

    #[test]
    fn unc_verbatim_path_normalizes() {
        let uri = path_str_to_uri(r"\\?\UNC\server\share\dir\file.ts").unwrap();
        assert_eq!(uri, "file://server/share/dir/file.ts");
        let back = uri_to_canonical_string(&uri).unwrap();
        assert_eq!(back, "//server/share/dir/file.ts");
    }

    #[test]
    fn rejects_non_file_uri() {
        assert!(uri_to_path("https://example.com/foo.rs").is_err());
    }
}
