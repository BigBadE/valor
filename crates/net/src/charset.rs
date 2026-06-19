//! Best-effort character-encoding detection and decoding.
//!
//! Real sites are not all UTF-8: legacy pages ship `Windows-1252`, `Shift_JIS`,
//! GBK, ISO-8859-* and friends, and decoding those bytes as UTF-8 yields
//! mojibake that corrupts text — and therefore text metrics and layout. This
//! module implements a pragmatic subset of the HTML standard's encoding
//! sniffing algorithm:
//!
//! 1. an explicit charset from the HTTP `Content-Type` header (handled by the
//!    caller, passed in here as `declared`);
//! 2. an in-band declaration — `<meta charset>` / `<meta http-equiv>` for HTML,
//!    or a leading `@charset` rule for CSS — sniffed from the first bytes;
//! 3. a UTF-8 / UTF-16 byte-order mark;
//! 4. UTF-8 as the default.
//!
//! Decoding is lossy (malformed sequences become U+FFFD) rather than fallible:
//! a slightly broken document should still render.

use encoding_rs::{Encoding, UTF_8, UTF_16BE, UTF_16LE};

/// Number of leading bytes scanned for an in-band `<meta charset>` / `@charset`
/// declaration. The HTML spec uses 1024; we match it.
const SNIFF_LIMIT: usize = 1024;

/// Decode `bytes` to a `String`, choosing an encoding by the sniffing order.
///
/// The order is documented at the module level. `declared` is the charset
/// extracted from the transport layer (HTTP header or data-URL mediatype), which
/// takes precedence over in-band declarations.
pub fn decode(bytes: &[u8], declared: Option<&'static Encoding>) -> String {
    let encoding = declared
        .or_else(|| bom_encoding(bytes))
        .or_else(|| sniff_meta(bytes))
        .unwrap_or(UTF_8);
    let (text, _, _) = encoding.decode(bytes);
    text.into_owned()
}

/// Map a `Content-Type`-style header value (or a data-URL mediatype) to an
/// [`Encoding`] via its `charset=` parameter. Returns `None` when no charset is
/// present or the label is unrecognized.
pub fn from_content_type(value: &str) -> Option<&'static Encoding> {
    let charset = value
        .split(';')
        .filter_map(|param| param.split_once('='))
        .find_map(|(key, val)| key.trim().eq_ignore_ascii_case("charset").then_some(val))?;
    let label = charset.trim().trim_matches('"');
    Encoding::for_label(label.as_bytes())
}

/// Detect an encoding from a leading byte-order mark.
fn bom_encoding(bytes: &[u8]) -> Option<&'static Encoding> {
    match bytes {
        [0xEF, 0xBB, 0xBF, ..] => Some(UTF_8),
        [0xFF, 0xFE, ..] => Some(UTF_16LE),
        [0xFE, 0xFF, ..] => Some(UTF_16BE),
        _ => None,
    }
}

/// Sniff an in-band charset declaration from the first [`SNIFF_LIMIT`] bytes:
/// an HTML `<meta>` (either `charset=` or `http-equiv` `content`) or a leading
/// CSS `@charset "…";` rule.
fn sniff_meta(bytes: &[u8]) -> Option<&'static Encoding> {
    let window = &bytes[..bytes.len().min(SNIFF_LIMIT)];
    // ASCII-safe scan: charset labels are ASCII, so treating the window as
    // Latin-1 for searching never corrupts the label we care about.
    let text = window.iter().map(|&byte| byte as char).collect::<String>();
    let lower = text.to_ascii_lowercase();

    if let Some(found) = sniff_css_charset(&text, &lower) {
        return Some(found);
    }
    sniff_html_meta(&text, &lower)
}

/// `@charset "label";` must be the very first thing in a stylesheet.
fn sniff_css_charset(text: &str, lower: &str) -> Option<&'static Encoding> {
    if !lower.trim_start().starts_with("@charset") {
        return None;
    }
    let open = text.find('"')?;
    let close = text[open + 1..].find('"')? + open + 1;
    Encoding::for_label(text[open + 1..close].trim().as_bytes())
}

/// Find a `<meta charset=…>` or `<meta http-equiv="content-type" content="…">`
/// declaration in the sniff window.
fn sniff_html_meta(text: &str, lower: &str) -> Option<&'static Encoding> {
    let mut search = 0;
    while let Some(rel) = lower[search..].find("<meta") {
        let start = search + rel;
        let end = lower[start..]
            .find('>')
            .map_or(text.len(), |offset| start + offset);
        let tag = &text[start..end];
        let tag_lower = &lower[start..end];

        if let Some(found) = attr_value(tag, tag_lower, "charset")
            .and_then(|label| Encoding::for_label(label.trim().as_bytes()))
        {
            return Some(found);
        }
        if let Some(content) = attr_value(tag, tag_lower, "content").and_then(from_content_type) {
            return Some(content);
        }
        search = end;
    }
    None
}

/// Extract the value of `name=` from a single tag's text (quoted or bare).
/// `tag` preserves original case for the value; `tag_lower` locates the name.
fn attr_value<'tag>(tag: &'tag str, tag_lower: &str, name: &str) -> Option<&'tag str> {
    let key = tag_lower.find(name)?;
    let after = &tag[key + name.len()..];
    let after_lower = &tag_lower[key + name.len()..];
    let eq_pos = after_lower.find('=')?;
    let rest = after[eq_pos + 1..].trim_start();
    let bytes = rest.as_bytes();
    if matches!(bytes.first(), Some(b'"' | b'\'')) {
        let quote = bytes[0] as char;
        let end = rest[1..].find(quote)? + 1;
        Some(&rest[1..end])
    } else {
        let end = rest
            .find(|chr: char| chr.is_whitespace() || chr == ';')
            .unwrap_or(rest.len());
        Some(&rest[..end])
    }
}

#[cfg(test)]
#[allow(
    clippy::missing_panics_doc,
    clippy::expect_used,
    reason = "unit tests assert and may panic by design"
)]
mod tests {
    use super::*;
    use encoding_rs::SHIFT_JIS;

    #[test]
    fn header_charset_wins_and_decodes_windows_1252() {
        // 0x92 is a curly apostrophe in Windows-1252; in UTF-8 it's invalid and
        // would become U+FFFD. The header charset must drive correct decoding.
        let bytes = b"it\x92s here";
        let declared = from_content_type("text/html; charset=windows-1252");
        assert_eq!(decode(bytes, declared), "it\u{2019}s here");
        // Without the header it would not round-trip to the apostrophe.
        assert_ne!(decode(bytes, None), "it\u{2019}s here");
    }

    #[test]
    fn sniffs_meta_charset_attribute() {
        let bytes = b"<!DOCTYPE html><html><head><meta charset=\"ISO-8859-1\"></head>\
            <body>caf\xe9</body></html>";
        // 0xE9 is 'é' in ISO-8859-1.
        assert!(decode(bytes, None).contains("caf\u{e9}"));
    }

    #[test]
    fn sniffs_meta_http_equiv_content_type() {
        let bytes = b"<meta http-equiv=\"Content-Type\" content=\"text/html; charset=shift_jis\">";
        // We only assert the label resolved to Shift_JIS, not a full decode.
        let enc = sniff_meta(bytes).expect("should detect shift_jis");
        assert_eq!(enc, SHIFT_JIS);
    }

    #[test]
    fn utf8_bom_detected() {
        let bytes = b"\xEF\xBB\xBFhello";
        assert_eq!(decode(bytes, None), "hello");
    }

    #[test]
    fn css_at_charset_rule() {
        let bytes = b"@charset \"UTF-8\"; body{}";
        assert_eq!(sniff_meta(bytes), Some(UTF_8));
    }

    #[test]
    fn defaults_to_utf8_when_unlabeled() {
        let bytes = "héllo".as_bytes();
        assert_eq!(decode(bytes, None), "héllo");
    }

    #[test]
    fn unknown_charset_label_is_ignored() {
        assert_eq!(from_content_type("text/html; charset=bogus-9999"), None);
    }
}
