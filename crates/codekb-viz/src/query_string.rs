//! Tiny hand-rolled URL path/query-string helpers.
//!
//! `codekb-viz` deliberately depends on no URL-parsing crate (see the crate
//! docs' dependency list): every request this server answers is either the
//! static frontend or one of a handful of fixed `/api/*` paths with a small,
//! known set of query parameters, so a full RFC 3986 parser would be a
//! speculative abstraction. This module does exactly the two things a
//! `tiny_http::Request::url()` string needs: split off the query string, and
//! decode it into `(key, value)` pairs.

/// Splits `raw` (a request's `Request::url()`, e.g.
/// `"/api/search?q=foo%20bar"`) into its path and raw (not yet
/// percent-decoded) query string. Returns `""` for the query half when
/// `raw` has none.
pub(crate) fn split_path_and_query(raw: &str) -> (&str, &str) {
    match raw.split_once('?') {
        Some((path, query)) => (path, query),
        None => (raw, ""),
    }
}

/// Percent-decodes `input`, additionally turning `+` into a space (matching
/// `application/x-www-form-urlencoded` query strings).
///
/// A `%` not followed by two valid hex digits is passed through literally
/// rather than treated as a parse error: a malformed escape in one query
/// parameter must not prevent every other parameter (or a request to an
/// unrelated route) from being handled. Bytes that do not form valid UTF-8
/// once decoded are replaced with the Unicode replacement character (see
/// [`String::from_utf8_lossy`]).
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index: usize = 0;
    while let Some(&byte) = bytes.get(index) {
        if byte == b'+' {
            out.push(b' ');
            // `saturating_add`: `index` is bounded by `bytes.len()`, which
            // fits `usize` by construction; saturating here just means a
            // (practically unreachable) overflow stops the loop early via
            // `bytes.get` returning `None`, rather than panicking.
            index = index.saturating_add(1);
            continue;
        }
        if byte == b'%' {
            let hex = bytes.get(index.saturating_add(1)..index.saturating_add(3));
            let decoded = hex
                .and_then(|hex| std::str::from_utf8(hex).ok())
                .and_then(|hex| u8::from_str_radix(hex, 16).ok());
            if let Some(value) = decoded {
                out.push(value);
                index = index.saturating_add(3);
                continue;
            }
        }
        out.push(byte);
        index = index.saturating_add(1);
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parses a raw query string (the half after `?`, not including it) into
/// `(key, value)` pairs, percent-decoding both. A pair with no `=` decodes
/// to an empty value. Empty segments (`"a=1&&b=2"`'s middle `&&`) are
/// skipped.
pub(crate) fn parse_query(query: &str) -> Vec<(String, String)> {
    if query.is_empty() {
        return Vec::new();
    }
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((key, value)) => (percent_decode(key), percent_decode(value)),
            None => (percent_decode(pair), String::new()),
        })
        .collect()
}

/// Looks up the first pair in `pairs` whose key equals `key`.
pub(crate) fn query_param<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(candidate, _)| candidate == key)
        .map(|(_, value)| value.as_str())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    use super::{parse_query, query_param, split_path_and_query};

    #[test]
    fn splits_path_without_query() {
        assert_eq!(split_path_and_query("/api/status"), ("/api/status", ""));
    }

    #[test]
    fn splits_path_with_query() {
        assert_eq!(
            split_path_and_query("/api/search?q=foo"),
            ("/api/search", "q=foo")
        );
    }

    #[test]
    fn parses_multiple_pairs_and_decodes() {
        let pairs = parse_query("q=foo%20bar&candidates=true");
        assert_eq!(query_param(&pairs, "q"), Some("foo bar"));
        assert_eq!(query_param(&pairs, "candidates"), Some("true"));
        assert_eq!(query_param(&pairs, "missing"), None);
    }

    #[test]
    fn plus_decodes_to_space() {
        let pairs = parse_query("q=foo+bar");
        assert_eq!(query_param(&pairs, "q"), Some("foo bar"));
    }

    #[test]
    fn malformed_percent_escape_is_passed_through() {
        let pairs = parse_query("q=100%zz");
        assert_eq!(query_param(&pairs, "q"), Some("100%zz"));
    }

    #[test]
    fn empty_query_has_no_pairs() {
        assert_eq!(parse_query(""), Vec::new());
    }

    #[test]
    fn key_with_no_value_decodes_to_empty_string() {
        let pairs = parse_query("flag");
        assert_eq!(query_param(&pairs, "flag"), Some(""));
    }
}
