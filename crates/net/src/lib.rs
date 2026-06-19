//! Resource fetching for page and stylesheet loading.
//!
//! Supports `http`/`https` (via `reqwest`), `file` (local filesystem), and
//! `data:` URLs. Resources are fetched whole and decoded as UTF-8 (lossily),
//! which keeps the streaming HTML/CSS parsers fed without worrying about
//! multibyte chunk boundaries. This is the Tier 1 networking foundation:
//! enough to point the engine at a real URL and pull in its external
//! stylesheets.

use anyhow::{Context as _, anyhow};
use url::Url;

/// Parse a string into an absolute [`Url`].
///
/// Bare filesystem paths (no scheme) are interpreted as `file:` URLs so callers
/// can pass either `https://example.com` or `/tmp/page.html`.
///
/// # Errors
/// Returns an error if the input is neither a valid absolute URL nor an
/// absolute filesystem path.
pub fn parse_base_url(input: &str) -> anyhow::Result<Url> {
    if let Ok(url) = Url::parse(input) {
        return Ok(url);
    }
    Url::from_file_path(input)
        .map_err(|()| anyhow!("not a valid URL or absolute file path: {input}"))
}

/// Resolve a possibly-relative href against a base URL.
///
/// # Errors
/// Returns an error if `href` cannot be resolved against `base`.
pub fn resolve(base: &Url, href: &str) -> anyhow::Result<Url> {
    base.join(href)
        .with_context(|| format!("failed to resolve {href} against {base}"))
}

/// Parse `url` (absolute URL or filesystem path) and fetch it as text.
///
/// Convenience for callers that hold a string (e.g. JS `fetch`).
///
/// # Errors
/// Returns an error if the URL is invalid or the fetch fails.
pub async fn fetch_str(url: &str) -> anyhow::Result<String> {
    let parsed = parse_base_url(url)?;
    fetch_text(&parsed).await
}

/// Fetch a resource and decode it as UTF-8 (lossily).
///
/// # Errors
/// Returns an error for unsupported schemes, network failures, non-success HTTP
/// status codes, or unreadable files.
pub async fn fetch_text(url: &Url) -> anyhow::Result<String> {
    match url.scheme() {
        "http" | "https" => {
            let response = reqwest::get(url.clone())
                .await
                .with_context(|| format!("failed to fetch {url}"))?;
            let status = response.status();
            if !status.is_success() {
                return Err(anyhow!("fetch of {url} returned status {status}"));
            }
            let bytes = response
                .bytes()
                .await
                .with_context(|| format!("failed to read body of {url}"))?;
            Ok(String::from_utf8_lossy(&bytes).into_owned())
        }
        "file" => {
            let path = url
                .to_file_path()
                .map_err(|()| anyhow!("invalid file path in url: {url}"))?;
            let bytes = tokio::fs::read(&path)
                .await
                .with_context(|| format!("failed to read {}", path.display()))?;
            Ok(String::from_utf8_lossy(&bytes).into_owned())
        }
        "data" => decode_data_url(url),
        scheme => Err(anyhow!("unsupported url scheme: {scheme}")),
    }
}

/// Decode a `data:` URL into text.
///
/// Handles `data:[<mediatype>][;base64],<data>`. Non-base64 payloads are
/// percent-decoded; base64 payloads are decoded from standard base64.
fn decode_data_url(url: &Url) -> anyhow::Result<String> {
    let full = url.as_str();
    let comma = full
        .find(',')
        .ok_or_else(|| anyhow!("malformed data url (no comma): {url}"))?;
    let meta = &full["data:".len()..comma];
    let payload = &full[comma + 1..];

    if meta.rsplit(';').any(|part| part.eq_ignore_ascii_case("base64")) {
        let decoded = base64_decode(payload)
            .ok_or_else(|| anyhow!("malformed base64 in data url"))?;
        Ok(String::from_utf8_lossy(&decoded).into_owned())
    } else {
        let decoded = percent_decode(payload);
        Ok(String::from_utf8_lossy(&decoded).into_owned())
    }
}

/// Percent-decode a string into bytes.
fn percent_decode(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%' && idx + 2 < bytes.len() {
            if let (Some(high), Some(low)) =
                (hex_val(bytes[idx + 1]), hex_val(bytes[idx + 2]))
            {
                out.push((high << 4) | low);
                idx += 3;
                continue;
            }
        }
        out.push(bytes[idx]);
        idx += 1;
    }
    out
}

/// Decode a single hex digit.
fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Minimal standard-alphabet base64 decoder (ignores whitespace).
fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let mut buffer = 0u32;
    let mut bits = 0u32;
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    for byte in input.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            b'\r' | b'\n' | b' ' | b'\t' => continue,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    Some(out)
}
