//! Resource fetching for page and stylesheet loading.
//!
//! Supports `http`/`https` (via `reqwest`), `file` (local filesystem), and
//! `data:` URLs. Resources are fetched whole and decoded to text using a
//! best-effort charset detection (HTTP `Content-Type` charset → in-band
//! `<meta charset>` / `@charset` sniff → UTF-8), which keeps the streaming
//! HTML/CSS parsers fed without worrying about multibyte chunk boundaries.
//!
//! HTTP requests go through a single shared [`reqwest::Client`] that mimics a
//! real browser closely enough to get past the most common first-byte blockers
//! on live sites: it advertises a desktop Chrome `User-Agent`, negotiates
//! `gzip`/`brotli`/`deflate`/`zstd` response compression (reqwest decompresses
//! transparently), keeps a cookie jar, and follows redirects. This is the
//! Tier 1 networking foundation: enough to point the engine at a real URL and
//! pull in its external stylesheets.

mod charset;

use anyhow::{Context as _, Result, anyhow};
use reqwest::Client;
use reqwest::header::{
    ACCEPT, ACCEPT_LANGUAGE, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue,
    UPGRADE_INSECURE_REQUESTS,
};
use std::sync::OnceLock;
use std::time::Duration;
use tokio::fs::read as read_file;
use url::Url;

/// Desktop Chrome `User-Agent`.
///
/// Many sites serve a degraded page (or a bot wall) to unknown agents;
/// presenting a mainstream browser string gets the real HTML. Kept reasonably
/// current — the exact build rarely matters.
const USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) \
AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";

/// `Accept` header value sent for document/resource requests, matching what a
/// browser advertises for a top-level navigation.
const ACCEPT_VALUE: &str =
    "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8";

/// Request headers a real Chrome sends on every request.
///
/// These don't vary by fetch destination, so they're safe as client-wide
/// defaults — unlike the navigation-vs-subresource–specific `Sec-Fetch-*` set,
/// which is deliberately omitted. Advertising a language and the UA client
/// hints makes the spoofed Chrome `User-Agent` consistent with what a genuine
/// Chrome request carries, getting past header-consistency bot checks that a UA
/// string alone does not.
fn default_browser_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT_LANGUAGE, HeaderValue::from_static("en-US,en;q=0.9"));
    headers.insert(UPGRADE_INSECURE_REQUESTS, HeaderValue::from_static("1"));
    headers.insert(
        HeaderName::from_static("sec-ch-ua"),
        HeaderValue::from_static(
            "\"Chromium\";v=\"126\", \"Google Chrome\";v=\"126\", \"Not;A=Brand\";v=\"24\"",
        ),
    );
    headers.insert(
        HeaderName::from_static("sec-ch-ua-mobile"),
        HeaderValue::from_static("?0"),
    );
    headers.insert(
        HeaderName::from_static("sec-ch-ua-platform"),
        HeaderValue::from_static("\"macOS\""),
    );
    headers
}

/// Shared HTTP client, built once on first use.
///
/// Carries a real-browser `User-Agent`, language + UA-client-hint headers,
/// transparent response decompression, a cookie jar (some sites redirect-loop
/// without one), redirect following, and a request timeout so a hung server
/// can't stall a benchmark run forever.
fn client() -> &'static Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        Client::builder()
            .user_agent(USER_AGENT)
            .default_headers(default_browser_headers())
            .cookie_store(true)
            .timeout(Duration::from_secs(30))
            .build()
            // A builder failure means a broken TLS backend; fall back to the
            // default client, which is the most sensible thing still possible.
            .unwrap_or_else(|_| Client::new())
    })
}

/// Parse a string into an absolute [`Url`].
///
/// Bare filesystem paths (no scheme) are interpreted as `file:` URLs so callers
/// can pass either `https://example.com` or `/tmp/page.html`.
///
/// # Errors
/// Returns an error if the input is neither a valid absolute URL nor an
/// absolute filesystem path.
pub fn parse_base_url(input: &str) -> Result<Url> {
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
pub fn resolve(base: &Url, href: &str) -> Result<Url> {
    base.join(href)
        .with_context(|| format!("failed to resolve {href} against {base}"))
}

/// Parse `url` (absolute URL or filesystem path) and fetch it as text.
///
/// Convenience for callers that hold a string (e.g. JS `fetch`).
///
/// # Errors
/// Returns an error if the URL is invalid or the fetch fails.
pub async fn fetch_str(url: &str) -> Result<String> {
    let parsed = parse_base_url(url)?;
    fetch_text(&parsed).await
}

/// Fetch a resource and decode it to text.
///
/// Decoding uses, in priority order: the charset from the HTTP `Content-Type`
/// header, an in-band declaration (`<meta charset>` for HTML, `@charset` for
/// CSS), then UTF-8. Bytes that don't map cleanly in the chosen encoding are
/// replaced rather than erroring, so a slightly malformed document still loads.
///
/// # Errors
/// Returns an error for unsupported schemes, network failures, non-success HTTP
/// status codes, or unreadable files.
pub async fn fetch_text(url: &Url) -> Result<String> {
    match url.scheme() {
        "http" | "https" => {
            let response = client()
                .get(url.clone())
                .header(ACCEPT, ACCEPT_VALUE)
                .send()
                .await
                .with_context(|| format!("failed to fetch {url}"))?;
            let status = response.status();
            if !status.is_success() {
                return Err(anyhow!("fetch of {url} returned status {status}"));
            }
            // The charset declared in the response headers (if any) wins over an
            // in-band declaration, per the HTML encoding sniffing algorithm.
            let header_charset = response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .and_then(charset::from_content_type);
            let bytes = response
                .bytes()
                .await
                .with_context(|| format!("failed to read body of {url}"))?;
            Ok(charset::decode(&bytes, header_charset))
        }
        "file" => {
            let path = url
                .to_file_path()
                .map_err(|()| anyhow!("invalid file path in url: {url}"))?;
            let bytes = read_file(&path)
                .await
                .with_context(|| format!("failed to read {}", path.display()))?;
            Ok(charset::decode(&bytes, None))
        }
        "data" => decode_data_url(url),
        scheme => Err(anyhow!("unsupported url scheme: {scheme}")),
    }
}

/// Fetch a resource as raw bytes (for binary subresources like images).
///
/// Supports `http(s)`, `file`, and base64/`data:` URLs. Unlike [`fetch_text`]
/// this performs no charset decoding.
///
/// # Errors
/// Returns an error for unsupported schemes, network failures, non-success HTTP
/// status codes, unreadable files, or malformed data URLs.
pub async fn fetch_bytes(url: &Url) -> Result<Vec<u8>> {
    match url.scheme() {
        "http" | "https" => {
            let response = client()
                .get(url.clone())
                .header(ACCEPT, "*/*")
                .send()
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
            Ok(bytes.to_vec())
        }
        "file" => {
            let path = url
                .to_file_path()
                .map_err(|()| anyhow!("invalid file path in url: {url}"))?;
            read_file(&path)
                .await
                .with_context(|| format!("failed to read {}", path.display()))
        }
        "data" => decode_data_url_bytes(url),
        scheme => Err(anyhow!("unsupported url scheme: {scheme}")),
    }
}

/// Decode a `data:` URL into raw bytes (base64 or percent-encoded payload).
fn decode_data_url_bytes(url: &Url) -> Result<Vec<u8>> {
    let full = url.as_str();
    let comma = full
        .find(',')
        .ok_or_else(|| anyhow!("malformed data url (no comma): {url}"))?;
    let meta = &full["data:".len()..comma];
    let payload = &full[comma + 1..];
    if meta
        .rsplit(';')
        .any(|part| part.eq_ignore_ascii_case("base64"))
    {
        base64_decode(payload).ok_or_else(|| anyhow!("malformed base64 in data url"))
    } else {
        Ok(percent_decode(payload))
    }
}

/// Decode a `data:` URL into text.
///
/// Handles `data:[<mediatype>][;base64],<data>`. Non-base64 payloads are
/// percent-decoded; base64 payloads are decoded from standard base64.
///
/// # Errors
/// Returns an error if the URL has no comma separator or carries malformed
/// base64.
fn decode_data_url(url: &Url) -> Result<String> {
    let full = url.as_str();
    let comma = full
        .find(',')
        .ok_or_else(|| anyhow!("malformed data url (no comma): {url}"))?;
    let meta = &full["data:".len()..comma];
    let payload = &full[comma + 1..];

    // The mediatype may carry an explicit charset (e.g.
    // `data:text/html;charset=iso-8859-1,...`); honor it when decoding.
    let declared = charset::from_content_type(meta);

    if meta
        .rsplit(';')
        .any(|part| part.eq_ignore_ascii_case("base64"))
    {
        let decoded =
            base64_decode(payload).ok_or_else(|| anyhow!("malformed base64 in data url"))?;
        Ok(charset::decode(&decoded, declared))
    } else {
        let decoded = percent_decode(payload);
        Ok(charset::decode(&decoded, declared))
    }
}

/// Percent-decode a string into bytes.
fn percent_decode(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%'
            && idx + 2 < bytes.len()
            && let (Some(high), Some(low)) = (hex_val(bytes[idx + 1]), hex_val(bytes[idx + 2]))
        {
            out.push((high << 4) | low);
            idx += 3;
            continue;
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
