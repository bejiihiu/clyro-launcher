//! HTTP boundary for downloads.
//!
//! Production code uses one [`reqwest::Client`] for the whole process: pooled
//! connections, native TLS, a launcher User-Agent, bounded redirects, a connect
//! timeout and a per-read timeout (a total request timeout would kill a large
//! legitimate download). Bodies are streamed, never buffered.
//!
//! [`Transport`] exists so tests can drive a scripted local server; nothing above
//! this module knows whether the bytes came from reqwest or a socket in a test.

use std::num::NonZeroU32;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use futures::stream::BoxStream;
use governor::clock::DefaultClock;
use governor::state::keyed::DefaultKeyedStateStore;
use governor::{Quota, RateLimiter};
use reqwest::header::{
    ACCEPT_RANGES, CONTENT_RANGE, HeaderMap, HeaderName, HeaderValue, RANGE, RETRY_AFTER,
};
use reqwest::redirect;
use thiserror::Error;
use url::Url;

/// Default User-Agent. Some repositories reject the default reqwest agent.
pub const USER_AGENT: &str = concat!(
    "ClyroLauncher/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/bejiihiu/clyro-launcher)"
);

/// Client-wide HTTP configuration.
#[derive(Debug, Clone)]
pub struct HttpConfig {
    /// Value of the `User-Agent` header.
    pub user_agent: String,
    /// TCP/TLS connect timeout.
    pub connect_timeout: Duration,
    /// Maximum quiet period between two body reads.
    pub read_timeout: Duration,
    /// Redirects followed before the request fails.
    pub max_redirects: usize,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            user_agent: USER_AGENT.to_owned(),
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(30),
            max_redirects: 5,
        }
    }
}

/// One GET request. A `range_start` of `Some(n)` asks for `bytes=n-`.
#[derive(Debug, Clone)]
pub struct HttpRequest {
    /// Absolute URL.
    pub url: Url,
    /// Extra headers. Never logged.
    pub headers: Vec<(String, String)>,
    /// Resume offset, if any.
    pub range_start: Option<u64>,
}

impl HttpRequest {
    /// A request without a range.
    pub fn new(url: Url) -> Self {
        Self {
            url,
            headers: Vec::new(),
            range_start: None,
        }
    }

    /// Ask for the tail of the file starting at `start`.
    #[must_use]
    pub const fn with_range(mut self, start: u64) -> Self {
        self.range_start = Some(start);
        self
    }

    /// Attach extra headers.
    #[must_use]
    pub fn with_headers(mut self, headers: &[(String, String)]) -> Self {
        self.headers.extend_from_slice(headers);
        self
    }
}

/// Parsed `Content-Range: bytes start-end/total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentRange {
    /// First byte in this response.
    pub start: u64,
    /// Last byte in this response, inclusive.
    pub end: u64,
    /// Full representation length when the server knows it.
    pub total: Option<u64>,
}

/// Response stream type used by the transfer loop.
pub type BodyStream = BoxStream<'static, Result<Bytes, TransportError>>;

/// A response head plus a streaming body.
pub struct HttpResponse {
    /// HTTP status.
    pub status: u16,
    /// `Content-Length`, when present.
    pub content_length: Option<u64>,
    /// Parsed `Content-Range`, when present.
    pub content_range: Option<ContentRange>,
    /// Parsed `Retry-After`, when present.
    pub retry_after: Option<Duration>,
    /// Whether the server advertises byte ranges.
    pub accept_ranges: bool,
    /// Body chunks.
    pub body: BodyStream,
}

impl std::fmt::Debug for HttpResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpResponse")
            .field("status", &self.status)
            .field("content_length", &self.content_length)
            .field("content_range", &self.content_range)
            .field("retry_after", &self.retry_after)
            .field("accept_ranges", &self.accept_ranges)
            .finish_non_exhaustive()
    }
}

/// Transport-level failure. Status handling belongs to the caller.
#[derive(Debug, Error)]
pub enum TransportError {
    /// Connection reset, DNS, TLS, or a truncated body.
    #[error("network error: {message}")]
    Network {
        /// Error text with the request URL removed.
        message: String,
    },
    /// Connect or read timeout.
    #[error("request timed out")]
    Timeout,
    /// Redirect budget exhausted.
    #[error("too many redirects")]
    RedirectLimit,
    /// A header name or value was rejected before sending.
    #[error("invalid request: {reason}")]
    InvalidRequest {
        /// Why the request could not be built.
        reason: String,
    },
    /// The client could not be constructed.
    #[error("http client error: {message}")]
    Client {
        /// Error text.
        message: String,
    },
}

impl TransportError {
    pub(crate) fn from_reqwest(error: reqwest::Error) -> Self {
        if error.is_timeout() {
            return Self::Timeout;
        }
        if error.is_redirect() {
            return Self::RedirectLimit;
        }
        Self::Network {
            // without_url keeps signed query strings out of logs and events
            message: error.without_url().to_string(),
        }
    }
}

/// The HTTP seam. Implementations must never log header values.
#[async_trait]
pub trait Transport: Send + Sync {
    /// Send a GET request and return the streaming response.
    async fn get(&self, request: HttpRequest) -> Result<HttpResponse, TransportError>;
}

/// Production reqwest client.
#[derive(Debug, Clone)]
pub struct HttpTransport {
    client: reqwest::Client,
}

impl HttpTransport {
    /// Build a client from explicit configuration.
    pub fn new(config: HttpConfig) -> Result<Self, TransportError> {
        let client = reqwest::Client::builder()
            .user_agent(&config.user_agent)
            .connect_timeout(config.connect_timeout)
            .read_timeout(config.read_timeout)
            .redirect(redirect::Policy::limited(config.max_redirects))
            .build()
            .map_err(|error| TransportError::Client {
                message: error.without_url().to_string(),
            })?;
        Ok(Self { client })
    }

    /// Build a client with the launcher defaults.
    pub fn with_defaults() -> Result<Self, TransportError> {
        Self::new(HttpConfig::default())
    }
}

#[async_trait]
impl Transport for HttpTransport {
    async fn get(&self, request: HttpRequest) -> Result<HttpResponse, TransportError> {
        let mut builder = self.client.get(request.url);
        if let Some(start) = request.range_start {
            builder = builder.header(RANGE, format!("bytes={start}-"));
        }
        for (name, value) in &request.headers {
            let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
                TransportError::InvalidRequest {
                    reason: "invalid header name".to_owned(),
                }
            })?;
            let value =
                HeaderValue::from_str(value).map_err(|_| TransportError::InvalidRequest {
                    reason: "invalid header value".to_owned(),
                })?;
            builder = builder.header(name, value);
        }

        let response = builder.send().await.map_err(TransportError::from_reqwest)?;
        let status = response.status().as_u16();
        let headers = response.headers();
        let content_length = response.content_length();
        let content_range = header_string(headers, CONTENT_RANGE)
            .as_deref()
            .and_then(parse_content_range);
        let retry_after = parse_retry_after(headers);
        let accept_ranges = header_string(headers, ACCEPT_RANGES)
            .is_some_and(|value| value.eq_ignore_ascii_case("bytes"));
        let body = response
            .bytes_stream()
            .map(|chunk| chunk.map_err(TransportError::from_reqwest))
            .boxed();

        Ok(HttpResponse {
            status,
            content_length,
            content_range,
            retry_after,
            accept_ranges,
            body,
        })
    }
}

/// Per-host request-start rate limiter.
///
/// The scheduler already caps how many transfers run per host; this additionally
/// spaces out request starts (including retries) so a burst of small files does
/// not hammer one origin.
pub struct RateGate {
    limiter: Option<RateLimiter<String, DefaultKeyedStateStore<String>, DefaultClock>>,
}

impl RateGate {
    /// `None` means unlimited; otherwise at most `rate` request starts per second per host.
    pub fn new(rate_per_second: Option<NonZeroU32>) -> Self {
        Self {
            limiter: rate_per_second.map(|rate| RateLimiter::keyed(Quota::per_second(rate))),
        }
    }

    /// Wait until one request for `host` may start.
    pub async fn acquire(&self, host: &str) {
        if let Some(limiter) = &self.limiter {
            limiter.until_key_ready(&host.to_owned()).await;
        }
    }
}

impl std::fmt::Debug for RateGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RateGate")
            .field("limited", &self.limiter.is_some())
            .finish()
    }
}

fn header_string(headers: &HeaderMap, name: reqwest::header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

/// Parse `Retry-After` in delta-seconds or HTTP-date form.
pub(crate) fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let raw = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(seconds) = raw.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let date = httpdate::parse_http_date(raw).ok()?;
    Some(
        date.duration_since(SystemTime::now())
            .unwrap_or(Duration::ZERO),
    )
}

/// Parse `bytes <start>-<end>/<total-or-*>`.
pub(crate) fn parse_content_range(value: &str) -> Option<ContentRange> {
    let rest = value.trim().strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start = start.trim().parse::<u64>().ok()?;
    let end = end.trim().parse::<u64>().ok()?;
    if end < start {
        return None;
    }
    let total = match total.trim() {
        "*" => None,
        other => Some(other.parse::<u64>().ok()?),
    };
    Some(ContentRange { start, end, total })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_range_parses_known_and_unknown_totals() {
        assert_eq!(
            parse_content_range("bytes 100-199/1000"),
            Some(ContentRange {
                start: 100,
                end: 199,
                total: Some(1000)
            })
        );
        assert_eq!(
            parse_content_range("bytes 0-9/*"),
            Some(ContentRange {
                start: 0,
                end: 9,
                total: None
            })
        );
        assert_eq!(parse_content_range("bytes 9-1/10"), None);
        assert_eq!(parse_content_range("items 0-1/2"), None);
    }

    #[test]
    fn retry_after_accepts_seconds_and_dates() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, "7".parse().expect("header"));
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(7)));

        headers.insert(
            RETRY_AFTER,
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().expect("header"),
        );
        assert_eq!(parse_retry_after(&headers), Some(Duration::ZERO));
    }

    #[tokio::test]
    async fn rate_gate_without_limit_never_waits() {
        let gate = RateGate::new(None);
        gate.acquire("example.com").await;
    }
}
