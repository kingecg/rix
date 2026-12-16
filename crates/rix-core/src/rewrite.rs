//! nginx `rewrite` replacement expansion.

use regex::Regex;

/// Split a URI into `(path, query)`.
pub fn split_query(uri: &str) -> (&str, Option<&str>) {
    match uri.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (uri, None),
    }
}

/// Apply `regex` against `input`, expanding `$1`/`${name}` captures nginx-style.
/// Returns `None` when the pattern does not match.
pub fn expand_replacement(regex: &Regex, replacement: &str, input: &str) -> Option<String> {
    let caps = regex.captures(input)?;
    let mut out = String::with_capacity(replacement.len() + 16);
    caps.expand(replacement, &mut out);
    Some(out)
}

/// Whether the replacement produces an absolute redirect target.
pub fn is_absolute_url(target: &str) -> bool {
    target.starts_with("http://")
        || target.starts_with("https://")
        || target.starts_with("$scheme://")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expansion() {
        let re = Regex::new(r"^/old/(.*)$").unwrap();
        let out = expand_replacement(&re, "/new/$1", "/old/a/b").unwrap();
        assert_eq!(out, "/new/a/b");
        assert!(expand_replacement(&re, "/new/$1", "/nope").is_none());
    }

    #[test]
    fn query_split() {
        assert_eq!(split_query("/a?b=1"), ("/a", Some("b=1")));
        assert_eq!(split_query("/a"), ("/a", None));
    }
}
