//! Streaming HTTP(S) byte source with Range support detection.

use crate::net_guard::{NetPolicy, check_url, guarded_bulk_client};
use crate::{ByteSource, NameHints, OpenedStream, SourceError, Validators};
use async_trait::async_trait;
use futures::StreamExt;
use reborn_core::Secret;
use reqwest::StatusCode;
use reqwest::header::{
    ACCEPT_RANGES, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG,
    LAST_MODIFIED, RANGE, RETRY_AFTER,
};

#[derive(Debug, Clone, Copy)]
pub struct HttpClientOptions {
    pub policy: NetPolicy,
}

impl Default for HttpClientOptions {
    fn default() -> Self {
        Self {
            policy: NetPolicy::STRICT,
        }
    }
}

pub const USER_AGENT: &str = concat!("reborn/", env!("CARGO_PKG_VERSION"));

/// A file reachable at an HTTP(S) URL. The URL is treated as a secret:
/// debrid download URLs are signed and grant access by themselves.
pub struct HttpByteSource {
    client: reqwest::Client,
    url: Secret,
    policy: NetPolicy,
    file_responses_only: bool,
}

impl HttpByteSource {
    pub fn new(url: Secret, opts: HttpClientOptions) -> Result<Self, SourceError> {
        let client = guarded_bulk_client(opts.policy, USER_AGENT)
            .map_err(|e| SourceError::Unexpected(e.to_string()))?;
        Ok(Self::with_client(client, url, opts.policy))
    }

    pub fn with_client(client: reqwest::Client, url: Secret, policy: NetPolicy) -> Self {
        Self {
            client,
            url,
            policy,
            file_responses_only: false,
        }
    }

    /// Reject successful responses advertised as HTML, for callers that require
    /// a direct file URL. The default source continues to accept any byte stream.
    pub fn with_file_responses_only(mut self) -> Self {
        self.file_responses_only = true;
        self
    }

    async fn open_inner(
        &self,
        offset: u64,
        end_exclusive: Option<u64>,
    ) -> Result<OpenedStream, SourceError> {
        if let Some(end) = end_exclusive
            && end <= offset
        {
            return Ok(OpenedStream {
                stream: futures::stream::empty().boxed(),
                start_offset: offset,
                validators: Validators::default(),
                range_supported: true,
                name_hints: NameHints::default(),
            });
        }
        let url = url::Url::parse(self.url.expose())
            .map_err(|_| SourceError::Unexpected("invalid URL".into()))?;
        check_url(&url, self.policy).map_err(|e| SourceError::Blocked(e.to_string()))?;
        let mut req = self.client.get(url);
        if let Some(end) = end_exclusive {
            req = req.header(RANGE, format!("bytes={offset}-{}", end - 1));
        } else if offset > 0 {
            req = req.header(RANGE, format!("bytes={offset}-"));
        }
        let resp = req.send().await.map_err(net_err)?;
        let status = resp.status();
        let h = resp.headers().clone();
        let mut validators = Validators {
            size: None,
            etag: header_str(&h, ETAG).filter(|e| !e.starts_with("W/")),
            last_modified: header_str(&h, LAST_MODIFIED),
        };
        let accept_ranges =
            header_str(&h, ACCEPT_RANGES).is_some_and(|v| v.eq_ignore_ascii_case("bytes"));
        let (start_offset, range_supported) = match status {
            StatusCode::OK => {
                validators.size = header_str(&h, CONTENT_LENGTH).and_then(|v| v.parse().ok());
                (0, accept_ranges)
            }
            StatusCode::PARTIAL_CONTENT => {
                let (a, _b, total) = header_str(&h, CONTENT_RANGE)
                    .as_deref()
                    .and_then(parse_content_range)
                    .ok_or_else(|| {
                        SourceError::Unexpected("206 without valid Content-Range".into())
                    })?;
                if a != offset {
                    return Err(SourceError::Unexpected(format!(
                        "server returned range starting at {a}, asked {offset}"
                    )));
                }
                validators.size = total;
                (a, true)
            }
            StatusCode::RANGE_NOT_SATISFIABLE => {
                return Err(SourceError::Changed);
            }
            StatusCode::UNAUTHORIZED
            | StatusCode::FORBIDDEN
            | StatusCode::NOT_FOUND
            | StatusCode::GONE => {
                return Err(SourceError::Expired);
            }
            StatusCode::TOO_MANY_REQUESTS => {
                return Err(SourceError::RateLimited {
                    retry_after_secs: retry_after_secs(&h),
                });
            }
            StatusCode::SERVICE_UNAVAILABLE => {
                return Err(SourceError::RateLimited {
                    retry_after_secs: retry_after_secs(&h),
                });
            }
            s if s.is_server_error() => {
                return Err(SourceError::Temporary(format!("HTTP {}", s.as_u16())));
            }
            s => return Err(SourceError::Unexpected(format!("HTTP {}", s.as_u16()))),
        };
        if self.file_responses_only
            && h.get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(is_html_content_type)
        {
            return Err(SourceError::Unsupported("direct_link_not_file".into()));
        }
        let name_hints = NameHints {
            content_disposition: h
                .get(CONTENT_DISPOSITION)
                .and_then(|v| content_disposition_name_bytes(v.as_bytes())),
            url_path: url_file_name(resp.url()),
        };
        let stream = resp.bytes_stream().map(|r| r.map_err(net_err)).boxed();
        Ok(OpenedStream {
            stream,
            start_offset,
            validators,
            range_supported,
            name_hints,
        })
    }
}

fn is_html_content_type(value: &str) -> bool {
    let media_type = value.split(';').next().unwrap_or_default().trim();
    media_type.eq_ignore_ascii_case("text/html")
        || media_type.eq_ignore_ascii_case("application/xhtml+xml")
}

fn header_str(h: &reqwest::header::HeaderMap, k: reqwest::header::HeaderName) -> Option<String> {
    h.get(k).and_then(|v| v.to_str().ok()).map(str::to_string)
}

/// Parses `bytes START-END/TOTAL`.
fn parse_content_range(v: &str) -> Option<(u64, u64, Option<u64>)> {
    let rest = v.trim().strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (a, b) = range.split_once('-')?;
    let total = if total == "*" {
        None
    } else {
        Some(total.parse().ok()?)
    };
    Some((a.parse().ok()?, b.parse().ok()?, total))
}

pub fn retry_after_secs(h: &reqwest::header::HeaderMap) -> Option<u64> {
    // Only the delta-seconds form; HTTP-date is rare from APIs and ignored.
    header_str(h, RETRY_AFTER)
        .and_then(|v| v.trim().parse().ok())
        .map(|s: u64| s.min(3600))
}

fn net_err(e: reqwest::Error) -> SourceError {
    // reqwest errors may include the URL: always redact.
    SourceError::Network(reborn_core::redact(&e.without_url().to_string()))
}

#[async_trait]
impl ByteSource for HttpByteSource {
    async fn open(&self, offset: u64) -> Result<OpenedStream, SourceError> {
        self.open_inner(offset, None).await
    }

    async fn open_range(&self, start: u64, end: u64) -> Result<OpenedStream, SourceError> {
        self.open_inner(start, Some(end)).await
    }
}

/// Decodes bytes as UTF-8 when valid, falling back per invalid byte to
/// ISO-8859-1 (Latin-1) as commonly sent in HTTP `Content-Disposition` headers.
fn decode_utf8_or_latin1(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    let mut out = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        out.push_str(chunk.valid());
        for &b in chunk.invalid() {
            out.push(b as char);
        }
    }
    out
}

/// Decodes `%XX` escapes into raw bytes.
fn percent_decode_bytes(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Some(v) = s
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    out
}

/// Decodes `%XX` escapes as UTF-8 with ISO-8859-1 fallback.
fn percent_decode(s: &str) -> Option<String> {
    Some(decode_utf8_or_latin1(&percent_decode_bytes(s)))
}

fn non_empty(s: String) -> Option<String> {
    let t = s.trim().to_string();
    (!t.is_empty()).then_some(t)
}

/// File name from raw `Content-Disposition` header bytes (supports ASCII, raw
/// UTF-8, and ISO-8859-1 fallback as well as RFC 5987 `filename*=`).
pub fn content_disposition_name_bytes(v: &[u8]) -> Option<String> {
    content_disposition_name(&decode_utf8_or_latin1(v))
}

/// File name from a `Content-Disposition` header value.
pub fn content_disposition_name(v: &str) -> Option<String> {
    let mut plain = None;
    for part in v.split(';').map(str::trim) {
        let Some((k, val)) = part.split_once('=') else {
            continue;
        };
        let k = k.trim().to_ascii_lowercase();
        let val = val.trim();
        if k == "filename*" {
            // RFC 5987: charset'lang'percent-encoded
            if let Some((charset, rest)) = val.split_once('\'')
                && let Some((_, enc)) = rest.split_once('\'')
            {
                let decoded = if charset.eq_ignore_ascii_case("utf-8") {
                    percent_decode(enc)
                } else if charset.eq_ignore_ascii_case("iso-8859-1")
                    || charset.eq_ignore_ascii_case("latin1")
                    || charset.eq_ignore_ascii_case("latin-1")
                    || charset.eq_ignore_ascii_case("windows-1252")
                {
                    let raw = percent_decode_bytes(enc);
                    Some(raw.into_iter().map(|b| b as char).collect())
                } else {
                    None
                };
                if let Some(n) = decoded.and_then(non_empty) {
                    return Some(n);
                }
            }
        } else if k == "filename" {
            plain = non_empty(val.trim_matches('"').to_string());
        }
    }
    plain
}

/// Last non-empty path segment of a URL, percent-decoded.
pub fn url_file_name(url: &reqwest::Url) -> Option<String> {
    url.path_segments()?
        .rev()
        .find(|s| !s.is_empty())
        .and_then(percent_decode)
        .and_then(non_empty)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_disposition_names() {
        assert_eq!(
            content_disposition_name("attachment; filename=\"Movie.2026.mkv\"").as_deref(),
            Some("Movie.2026.mkv")
        );
        assert_eq!(
            content_disposition_name(
                "attachment; filename=\"fallback.mkv\"; filename*=UTF-8''Pel%C3%ADcula%20.mkv"
            )
            .as_deref(),
            Some("Película .mkv")
        );
        assert_eq!(content_disposition_name("inline"), None);
        assert_eq!(content_disposition_name("attachment; filename=\"\""), None);
        // Raw Latin-1 / ISO-8859-1 bytes in filename= header
        assert_eq!(
            content_disposition_name_bytes(b"attachment; filename=\"Alien Naci\xf3n (1988).mkv\"")
                .as_deref(),
            Some("Alien Nación (1988).mkv")
        );
        // Raw UTF-8 bytes in filename= header
        assert_eq!(
            content_disposition_name_bytes(
                "attachment; filename=\"Atmósfera cero (1981).mkv\"".as_bytes()
            )
            .as_deref(),
            Some("Atmósfera cero (1981).mkv")
        );
        // RFC 5987 ISO-8859-1 filename*=
        assert_eq!(
            content_disposition_name(
                "attachment; filename*=ISO-8859-1''Conan%2C%20el%20b%E1rbaro.mkv"
            )
            .as_deref(),
            Some("Conan, el bárbaro.mkv")
        );
    }

    #[test]
    fn url_file_names() {
        let u = |s: &str| reqwest::Url::parse(s).unwrap();
        assert_eq!(
            url_file_name(&u("https://a.debrid.it/dl/tok/My%20File.part1.rar")).as_deref(),
            Some("My File.part1.rar")
        );
        assert_eq!(
            url_file_name(&u("https://h.example/dir/name.bin/")).as_deref(),
            Some("name.bin")
        );
        assert_eq!(url_file_name(&u("https://h.example/")), None);
    }
    use reborn_testkit::http_origin::{FileSpec, HttpOrigin};
    use reborn_testkit::synthetic;

    async fn read_all(mut o: OpenedStream) -> Vec<u8> {
        let mut v = Vec::new();
        while let Some(c) = o.stream.next().await {
            v.extend_from_slice(&c.unwrap());
        }
        v
    }

    fn local(url: String) -> HttpByteSource {
        HttpByteSource::new(
            Secret::new(url),
            HttpClientOptions {
                policy: NetPolicy::LOCAL_TESTING,
            },
        )
        .unwrap()
    }

    #[tokio::test]
    async fn streams_full_and_ranged() {
        let o = HttpOrigin::start().await;
        let url = o.add("a.bin", FileSpec::new(300_000, 1));
        let src = local(url);
        let full = src.open(0).await.unwrap();
        assert!(full.range_supported);
        assert_eq!(full.validators.size, Some(300_000));
        assert_eq!(read_all(full).await, synthetic::bytes(1, 0, 300_000));
        let part = src.open(123_456).await.unwrap();
        assert_eq!(part.start_offset, 123_456);
        assert_eq!(part.validators.size, Some(300_000));
        assert_eq!(
            read_all(part).await,
            synthetic::bytes(1, 123_456, 300_000 - 123_456)
        );
    }

    #[tokio::test]
    async fn no_range_support_restarts_at_zero() {
        let o = HttpOrigin::start().await;
        let mut spec = FileSpec::new(10_000, 2);
        spec.range_support = false;
        let src = local(o.add("b.bin", spec));
        let s = src.open(5_000).await.unwrap();
        assert_eq!(s.start_offset, 0);
        assert!(!s.range_supported);
    }

    #[tokio::test]
    async fn strict_policy_blocks_local_targets() {
        let o = HttpOrigin::start().await;
        let url = o.add("c.bin", FileSpec::new(10, 3));
        let strict =
            HttpByteSource::new(Secret::new(url.clone()), HttpClientOptions::default()).unwrap();
        assert!(matches!(strict.open(0).await, Err(SourceError::Blocked(_))));
        let https_local = url.replace("http://", "https://");
        let strict =
            HttpByteSource::new(Secret::new(https_local), HttpClientOptions::default()).unwrap();
        assert!(matches!(strict.open(0).await, Err(SourceError::Blocked(_))));
    }

    #[tokio::test]
    async fn expired_links() {
        let o = HttpOrigin::start().await;
        let src = local(o.url("missing"));
        assert!(matches!(src.open(0).await, Err(SourceError::Expired)));
    }

    #[tokio::test]
    async fn direct_file_mode_rejects_html_but_default_remains_a_byte_source() {
        let origin = HttpOrigin::start().await;
        let body = b"<html>login</html>";
        let mut spec = FileSpec::from_bytes(body.as_slice());
        spec.content_type = "Text/HTML; charset=utf-8";
        let url = origin.add("download", spec);

        // Existing callers retain the original behavior and can stream any bytes.
        let ordinary = local(url.clone()).open(0).await.unwrap();
        assert_eq!(read_all(ordinary).await, body);

        let direct = local(url).with_file_responses_only();
        assert!(matches!(
            direct.open_range(0, 1).await,
            Err(SourceError::Unsupported(reason)) if reason == "direct_link_not_file"
        ));
    }

    #[test]
    fn content_range_parsing() {
        assert_eq!(
            parse_content_range("bytes 10-19/100"),
            Some((10, 19, Some(100)))
        );
        assert_eq!(parse_content_range("bytes 0-0/*"), Some((0, 0, None)));
        assert_eq!(parse_content_range("items 1-2/3"), None);
    }

    #[tokio::test]
    async fn open_range_fetches_exact_bounded_slice() {
        use std::sync::atomic::Ordering;

        let o = HttpOrigin::start().await;
        let url = o.add("bounded.bin", FileSpec::new(300_000, 7));
        let src = local(url);

        // Head slice from 0 still sends an explicit bounded Range header.
        let head = src.open_range(0, 65_536).await.unwrap();
        assert_eq!(head.start_offset, 0);
        assert_eq!(head.validators.size, Some(300_000));
        assert_eq!(read_all(head).await, synthetic::bytes(7, 0, 65_536));
        assert_eq!(o.state.range_requests.load(Ordering::Relaxed), 1);

        // Middle slice sends exact [start, end - 1] range.
        let mid = src.open_range(100_000, 165_536).await.unwrap();
        assert_eq!(mid.start_offset, 100_000);
        assert_eq!(read_all(mid).await, synthetic::bytes(7, 100_000, 65_536));
        assert_eq!(o.state.range_requests.load(Ordering::Relaxed), 2);

        // Empty range issues no HTTP request at all.
        let empty = src.open_range(10_000, 10_000).await.unwrap();
        assert_eq!(empty.start_offset, 10_000);
        assert!(read_all(empty).await.is_empty());
        assert_eq!(o.state.requests.load(Ordering::Relaxed), 2);
    }
}
