//! `file://` URIs, as the Linux clipboard carries copied files.

use std::path::PathBuf;

/// Decodes `%XX` percent-escapes in a `file://` URI's path portion back
/// into raw bytes (interpreted as UTF-8): just enough of RFC 3986 for local
/// file paths, not a general-purpose URI decoder. A `%` that isn't followed
/// by two hex digits stays as it is.
pub fn percent_decode(s: &str) -> String {
    let hex = |b: Option<&u8>| b.and_then(|b| (*b as char).to_digit(16)).map(|d| d as u8);
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let (Some(high), Some(low)) = (hex(bytes.get(i + 1)), hex(bytes.get(i + 2)))
        {
            out.push(high << 4 | low);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Percent-encodes everything outside RFC 3986's unreserved set, except
/// `/`, for building a `file://` URI.
pub fn percent_encode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for b in path.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The local paths in a `text/uri-list` blob: one URI per line, lines that
/// start with `#` are comments (RFC 2483). Anything but `file://` is left
/// out.
pub fn parse_uri_list(uri_list: &str) -> Vec<PathBuf> {
    uri_list
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .filter_map(|line| line.strip_prefix("file://"))
        .map(|path| PathBuf::from(percent_decode(path)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_survive_encoding() {
        for path in ["/home/a/100%.txt", "/a b/poročilo €.txt", "/%41", "/plain"] {
            assert_eq!(percent_decode(&percent_encode_path(path)), path);
        }
    }

    #[test]
    fn a_stray_percent_sign_is_kept() {
        // These once panicked, or read `%+1` as a number.
        for odd in ["/100%€.txt", "/100%", "/a%2", "/a%+1", "/a%zz"] {
            assert_eq!(percent_decode(odd), odd);
        }
    }

    #[test]
    fn a_uri_list_gives_its_files() {
        let list = "# a comment\r\nfile:///a%20b.txt\r\nhttps://example.com/x\r\nfile:///c\r\n";
        assert_eq!(parse_uri_list(list), [PathBuf::from("/a b.txt"), PathBuf::from("/c")]);
    }
}
