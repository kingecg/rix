//! URI path decoding, normalization and root/alias mapping with traversal protection.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedPath {
    /// Always begins with `/`, never contains `.`/`..` segments.
    pub path: String,
    pub trailing_slash: bool,
}

/// Percent-decode a URI path. Returns `None` for invalid UTF-8 or NUL bytes.
pub fn decode_path(raw: &str) -> Option<String> {
    let decoded = percent_encoding::percent_decode_str(raw)
        .decode_utf8()
        .ok()?
        .into_owned();
    if decoded.contains('\0') {
        return None;
    }
    Some(decoded)
}

/// Normalize a request path (already percent-decoded). Any attempt to escape the
/// document root via `..` yields `None`.
pub fn normalize_path(p: &str) -> Option<NormalizedPath> {
    if !p.starts_with('/') {
        return None;
    }
    let trailing_slash = p.ends_with('/');
    let mut segments: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                segments.pop()?;
            }
            other => segments.push(other),
        }
    }
    let mut path = String::with_capacity(p.len());
    for seg in &segments {
        path.push('/');
        path.push_str(seg);
    }
    if path.is_empty() {
        path.push('/');
    }
    Some(NormalizedPath {
        path,
        trailing_slash,
    })
}

/// Decode + normalize in one step.
pub fn decode_and_normalize(raw: &str) -> Option<NormalizedPath> {
    let decoded = decode_path(raw)?;
    normalize_path(&decoded)
}

/// True when any path segment starts with `.` (hidden files such as `.git`).
pub fn is_hidden(path: &str) -> bool {
    path.split('/')
        .any(|seg| seg.starts_with('.') && seg != "." && seg != "..")
}

/// Join a document root with a normalized URI path.
pub fn map_root(root: &Path, normalized: &str) -> PathBuf {
    let rel = normalized.trim_start_matches('/');
    if rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    }
}

/// Join an `alias` target with the remainder of the URI (already stripped of the
/// matched location prefix).
pub fn map_alias(alias: &Path, rest: &str) -> PathBuf {
    let rel = rest.trim_start_matches('/');
    if rel.is_empty() {
        alias.to_path_buf()
    } else {
        alias.join(rel)
    }
}

/// Strip a matched location prefix from a normalized URI, returning the remainder
/// beginning with `/` when non-empty.
pub fn strip_prefix<'a>(uri: &'a str, prefix: &str) -> &'a str {
    uri.strip_prefix(prefix).unwrap_or(uri)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes() {
        let p = normalize_path("/a/b/../c").unwrap();
        assert_eq!(p.path, "/a/c");
        assert!(!p.trailing_slash);

        let p = normalize_path("/a//b/").unwrap();
        assert_eq!(p.path, "/a/b");
        assert!(p.trailing_slash);

        assert_eq!(normalize_path("/").unwrap().path, "/");
        assert!(normalize_path("/../etc/passwd").is_none());
        assert!(normalize_path("/a/../../x").is_none());
        assert!(normalize_path("relative").is_none());
    }

    #[test]
    fn decodes() {
        assert_eq!(decode_and_normalize("/a%20b").unwrap().path, "/a b");
        assert!(decode_and_normalize("/a%00b").is_none());
    }

    #[test]
    fn hidden() {
        assert!(is_hidden("/.git/config"));
        assert!(is_hidden("/a/.env"));
        assert!(!is_hidden("/a/b.c"));
    }

    #[test]
    fn alias_strip() {
        assert_eq!(strip_prefix("/static/a.js", "/static/"), "a.js");
        assert_eq!(strip_prefix("/static/a.js", "/static"), "/a.js");
        assert_eq!(
            map_alias(Path::new("/srv/"), "/a.js"),
            PathBuf::from("/srv/a.js")
        );
    }
}
