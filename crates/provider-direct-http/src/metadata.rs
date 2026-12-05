//! Small parsers for the two response headers resolution actually needs.
//!
//! `Content-Disposition` is parsed locally instead of pulling a mail-oriented
//! parser into the build: we only want `filename`/`filename*`, and a hostile
//! header must produce `None`, never a panic. `Content-Range` gives the total
//! size of a ranged probe.

use percent_encoding::percent_decode_str;

/// Extracts a file name from a `Content-Disposition` header value.
///
/// Prefers the RFC 5987 `filename*` parameter over the plain `filename`.
/// Returns `None` for an empty value, a malformed extended value, or a header
/// that does not name a file.
pub fn content_disposition_filename(value: &str) -> Option<String> {
    let mut plain = None;
    let mut extended = None;
    for part in split_parameters(value) {
        let Some((key, raw_value)) = part.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let raw_value = raw_value.trim();
        match key.as_str() {
            "filename" => {
                if let Some(name) = unquote(raw_value).filter(|name| !name.is_empty()) {
                    plain = Some(name);
                }
            }
            "filename*" => {
                if let Some(name) = decode_extended(raw_value).filter(|name| !name.is_empty()) {
                    extended = Some(name);
                }
            }
            _ => {}
        }
    }
    extended.or(plain)
}

/// Total size from a `Content-Range` header such as `bytes 0-0/1234`.
///
/// Returns `None` for `*` or a malformed value. The caller keeps the size
/// unknown instead of guessing.
pub fn content_range_size(value: &str) -> Option<u64> {
    let (_, total) = value.trim().rsplit_once('/')?;
    let total = total.trim();
    if total == "*" || total.is_empty() {
        return None;
    }
    total.parse::<u64>().ok()
}

fn split_parameters(value: &str) -> Vec<&str> {
    let bytes = value.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_quotes = false;
    let mut escaped = false;
    for (index, byte) in bytes.iter().enumerate() {
        match *byte {
            b'"' if !escaped => in_quotes = !in_quotes,
            b'\\' if in_quotes && !escaped => {
                escaped = true;
                continue;
            }
            b';' if !in_quotes && !escaped => {
                parts.push(&value[start..index]);
                start = index + 1;
            }
            _ => {}
        }
        escaped = false;
    }
    parts.push(&value[start..]);
    parts
}

fn unquote(value: &str) -> Option<String> {
    let value = value.trim();
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        let inner = &value[1..value.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            } else {
                out.push(ch);
            }
        }
        Some(out)
    } else if value.is_empty() {
        None
    } else {
        Some(value.to_owned())
    }
}

fn decode_extended(value: &str) -> Option<String> {
    let mut parts = value.splitn(3, '\'');
    let charset = parts.next()?.trim();
    let _language = parts.next()?;
    let encoded = parts.next()?;
    if !charset.eq_ignore_ascii_case("utf-8") && !charset.eq_ignore_ascii_case("us-ascii") {
        return None;
    }
    percent_decode_str(encoded)
        .decode_utf8()
        .ok()
        .map(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_and_quoted_filenames() {
        assert_eq!(
            content_disposition_filename("attachment; filename=\"my mod.jar\"").as_deref(),
            Some("my mod.jar")
        );
        assert_eq!(
            content_disposition_filename("inline; filename=mod.jar").as_deref(),
            Some("mod.jar")
        );
        assert_eq!(
            content_disposition_filename("attachment; filename=\"a;b.jar\"").as_deref(),
            Some("a;b.jar")
        );
        assert!(content_disposition_filename("attachment").is_none());
        assert!(content_disposition_filename("").is_none());
    }

    #[test]
    fn extended_filename_wins_and_is_percent_decoded() {
        let header = "attachment; filename=\"fallback.jar\"; filename*=UTF-8''caf%C3%A9.jar";
        assert_eq!(
            content_disposition_filename(header).as_deref(),
            Some("café.jar")
        );
        assert!(
            content_disposition_filename("attachment; filename*=Shift_JIS''x").is_none(),
            "an unsupported charset is ignored instead of guessed"
        );
    }

    #[test]
    fn content_range_total_is_parsed_only_when_known() {
        assert_eq!(content_range_size("bytes 0-0/1234"), Some(1234));
        assert_eq!(content_range_size("bytes 0-0/*"), None);
        assert_eq!(content_range_size("nonsense"), None);
        assert_eq!(content_range_size("bytes 0-0/not-a-number"), None);
    }

    #[test]
    fn escaped_quotes_do_not_split_parameters() {
        let parts = split_parameters("attachment; filename=\"a\\\";b.jar\"; x=1");
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[1].trim(), "filename=\"a\\\";b.jar\"");
    }
}
