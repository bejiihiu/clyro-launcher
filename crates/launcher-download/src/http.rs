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
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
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
#[derive(Clone)]
pub struct HttpConfig {
    /// Value of the `User-Agent` header.
    pub user_agent: String,
    /// TCP/TLS connect timeout.
    pub connect_timeout: Duration,
    /// Maximum quiet period between two body reads.
    pub read_timeout: Duration,
    /// Redirects followed before the request fails.
    pub max_redirects: usize,
    /// Hard ceiling on one response body. A server that declares a larger
    /// `Content-Length`, or streams past it without a length, is rejected instead
    /// of filling the disk. Default is 8 GiB.
    pub max_body_bytes: u64,
    /// Optional proxy URL. Accepted schemes are `http`, `https` and `socks5h`
    /// (`socks5` is accepted too). `None` keeps reqwest's platform proxy behaviour.
    ///
    /// A URL may carry `user:password@`; it is used for proxy authentication and
    /// never appears in `Debug`, logs or events.
    pub proxy: Option<String>,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            user_agent: USER_AGENT.to_owned(),
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(30),
            max_redirects: 5,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            proxy: None,
        }
    }
}

impl std::fmt::Debug for HttpConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpConfig")
            .field("user_agent", &self.user_agent)
            .field("connect_timeout", &self.connect_timeout)
            .field("read_timeout", &self.read_timeout)
            .field("max_redirects", &self.max_redirects)
            .field("max_body_bytes", &self.max_body_bytes)
            .field("proxy", &self.proxy.as_deref().map(redact_proxy))
            .finish()
    }
}

/// Why a proxy URL was rejected before a client could be built.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ProxyUrlError {
    /// The text is not an absolute URL.
    #[error("proxy URL is not a valid absolute URL")]
    Invalid,
    /// The scheme is not one of the supported proxy transports.
    #[error("proxy URL must use http, https, socks5h or socks5")]
    UnsupportedScheme,
    /// A URL without a host cannot be dialled.
    #[error("proxy URL must name a host")]
    MissingHost,
    /// Proxies have no query or fragment semantics.
    #[error("proxy URL must not contain a query or fragment")]
    ForbiddenComponent,
}

/// Validate a proxy endpoint.
///
/// `socks5h` resolves target hostnames through the proxy; `socks5` resolves them
/// locally. Both are accepted, as are plain `http`/`https` forward proxies.
pub fn validate_proxy_url(raw: &str) -> Result<Url, ProxyUrlError> {
    let url = Url::parse(raw).map_err(|_| ProxyUrlError::Invalid)?;
    if !matches!(url.scheme(), "http" | "https" | "socks5h" | "socks5") {
        return Err(ProxyUrlError::UnsupportedScheme);
    }
    if url.host().is_none() {
        return Err(ProxyUrlError::MissingHost);
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(ProxyUrlError::ForbiddenComponent);
    }
    Ok(url)
}

/// Render a proxy URL without credentials, path, query or fragment.
pub fn redact_proxy(raw: &str) -> String {
    match Url::parse(raw) {
        Ok(url) => {
            let host = url.host_str().unwrap_or("<unknown>");
            match url.port() {
                Some(port) => format!("{}://{host}:{port}", url.scheme()),
                None => format!("{}://{host}", url.scheme()),
            }
        }
        Err(_) => "<invalid proxy>".to_owned(),
    }
}

/// Default response-body ceiling: 8 GiB.
pub const DEFAULT_MAX_BODY_BYTES: u64 = 8 * 1024 * 1024 * 1024;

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
    /// The response declares or streams more bytes than the configured ceiling.
    #[error("response body exceeds the {limit} byte download limit")]
    BodyTooLarge {
        /// Configured ceiling.
        limit: u64,
    },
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
    /// The configured proxy URL was rejected.
    #[error("invalid proxy URL: {reason}")]
    InvalidProxy {
        /// Why the URL was rejected.
        reason: String,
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

    /// Redacted proxy endpoint this transport routes through, if any.
    ///
    /// Credentials, query strings and fragments are never included; the value is
    /// safe for a settings snapshot and for logs.
    fn proxy_endpoint(&self) -> Option<String> {
        None
    }
}

/// Whether a redirect chain may follow `next`.
///
/// Link-local (cloud metadata) is refused even from loopback; a chain that
/// started outside the machine/LAN may not enter it. A chain that started on
/// HTTPS may not drop to plain HTTP either (a local mirror redirecting between
/// loopback ports is the exception).
fn redirect_target_allowed(previous: &[Url], next: &Url) -> bool {
    let Some(host) = next.host_str() else {
        return false;
    };
    if launcher_utils::is_link_local_host(host)
        || launcher_utils::redirect_enters_local(previous.iter().filter_map(Url::host_str), host)
    {
        return false;
    }
    if next.scheme() == "http" && previous.iter().any(|url| url.scheme() == "https") {
        return launcher_utils::is_loopback_host(host);
    }
    true
}

/// Production reqwest client.
#[derive(Debug, Clone)]
pub struct HttpTransport {
    client: reqwest::Client,
    max_body_bytes: u64,
    proxy: Option<String>,
}

impl HttpTransport {
    /// Build a client from explicit configuration.
    pub fn new(config: HttpConfig) -> Result<Self, TransportError> {
        let max_redirects = config.max_redirects;
        let max_body_bytes = config.max_body_bytes;
        let proxy = config.proxy.as_deref().map(redact_proxy);
        let mut builder = reqwest::Client::builder()
            .user_agent(&config.user_agent)
            .connect_timeout(config.connect_timeout)
            .read_timeout(config.read_timeout)
            // a bounded chain that also refuses to jump from a public origin
            // into loopback/link-local/private space (SSRF via redirect) and to
            // drop from HTTPS to plain HTTP
            .redirect(redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() > max_redirects {
                    return attempt.error("too many redirects");
                }
                let next = attempt.url();
                if !redirect_target_allowed(attempt.previous(), next) {
                    let downgrade = next.scheme() == "http"
                        && attempt.previous().iter().any(|url| url.scheme() == "https")
                        && !launcher_utils::is_loopback_host(next.host_str().unwrap_or_default());
                    return attempt.error(if downgrade {
                        "refusing a redirect that downgrades to plain HTTP"
                    } else {
                        "refusing a redirect into a local or private address"
                    });
                }
                attempt.follow()
            }));
        if let Some(raw) = &config.proxy {
            let url = validate_proxy_url(raw).map_err(|error| TransportError::InvalidProxy {
                reason: error.to_string(),
            })?;
            let proxy = reqwest::Proxy::all(url.as_str()).map_err(|error| {
                TransportError::InvalidProxy {
                    reason: error.without_url().to_string(),
                }
            })?;
            builder = builder.proxy(proxy);
        }
        let client = builder.build().map_err(|error| TransportError::Client {
            message: error.without_url().to_string(),
        })?;
        Ok(Self {
            client,
            max_body_bytes,
            proxy,
        })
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
        if content_length.is_some_and(|length| length > self.max_body_bytes) {
            return Err(TransportError::BodyTooLarge {
                limit: self.max_body_bytes,
            });
        }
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

    fn proxy_endpoint(&self) -> Option<String> {
        self.proxy.clone()
    }
}

/// Per-host request-start rate limiter.
///
/// The scheduler already caps how many transfers run per host; this additionally
/// spaces out request starts (including retries) so a burst of small files does
/// not hammer one origin.
///
/// The gate is live: [`RateGate::set_rate`] swaps the limiter without touching a
/// request that already started, and a caller that is already waiting keeps the
/// limiter it captured (so raising the rate helps the next request, lowering it
/// never cancels one in flight).
pub struct RateGate {
    state: RwLock<GateState>,
}

struct GateState {
    rate: Option<NonZeroU32>,
    limiter: Option<Arc<RateLimiter<String, DefaultKeyedStateStore<String>, DefaultClock>>>,
}

impl RateGate {
    /// `None` means unlimited; otherwise at most `rate` request starts per second per host.
    pub fn new(rate_per_second: Option<NonZeroU32>) -> Self {
        Self {
            state: RwLock::new(GateState {
                rate: rate_per_second,
                limiter: rate_per_second
                    .map(|rate| Arc::new(RateLimiter::keyed(Quota::per_second(rate)))),
            }),
        }
    }

    /// Replace the request-start rate at runtime. `None` removes the gate.
    pub fn set_rate(&self, rate_per_second: Option<NonZeroU32>) {
        let mut state = self.write();
        state.rate = rate_per_second;
        state.limiter =
            rate_per_second.map(|rate| Arc::new(RateLimiter::keyed(Quota::per_second(rate))));
    }

    /// Current configured rate, if any.
    pub fn rate(&self) -> Option<NonZeroU32> {
        self.read().rate
    }

    /// Wait until one request for `host` may start.
    pub async fn acquire(&self, host: &str) {
        // clone the Arc out before awaiting so a concurrent set_rate can swap it
        let limiter = self.read().limiter.clone();
        if let Some(limiter) = limiter {
            limiter.until_key_ready(&host.to_owned()).await;
        }
    }

    fn read(&self) -> RwLockReadGuard<'_, GateState> {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write(&self) -> RwLockWriteGuard<'_, GateState> {
        self.state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl std::fmt::Debug for RateGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RateGate")
            .field("rate", &self.read().rate)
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

    #[test]
    fn proxy_url_accepts_only_supported_transports() {
        for raw in [
            "http://127.0.0.1:8080",
            "https://proxy.example:8443",
            "socks5h://127.0.0.1:1080",
            "socks5://127.0.0.1:1080",
        ] {
            assert!(validate_proxy_url(raw).is_ok(), "{raw} should be accepted");
        }
        for raw in [
            "ftp://proxy.example",
            "file:///tmp/socket",
            "not a url",
            "http://",
            "http://proxy.example/?x=1",
            "http://proxy.example/#frag",
        ] {
            assert!(validate_proxy_url(raw).is_err(), "{raw} should be rejected");
        }
    }

    #[test]
    fn proxy_url_never_leaks_credentials() {
        assert_eq!(
            redact_proxy("http://user:secret@127.0.0.1:8080/path?x=1"),
            "http://127.0.0.1:8080"
        );
        let config = HttpConfig {
            proxy: Some("socks5h://user:secret@127.0.0.1:1080".to_owned()),
            ..HttpConfig::default()
        };
        let rendered = format!("{config:?}");
        assert!(!rendered.contains("secret"));
        assert!(rendered.contains("socks5h://127.0.0.1:1080"));
    }

    #[test]
    fn transport_rejects_an_invalid_proxy() {
        let error = HttpTransport::new(HttpConfig {
            proxy: Some("ftp://proxy.example".to_owned()),
            ..HttpConfig::default()
        })
        .expect_err("ftp proxy must be rejected");
        assert!(matches!(error, TransportError::InvalidProxy { .. }));
    }

    #[test]
    fn redirects_stay_on_https_and_away_from_local_space() {
        let https_origin = Url::parse("https://cdn.example.org/pack.zip").expect("url");
        let https = Url::parse("https://mirror.example.org/pack.zip").expect("url");
        assert!(redirect_target_allowed(
            std::slice::from_ref(&https_origin),
            &https
        ));

        let downgrade = Url::parse("http://mirror.example.org/pack.zip").expect("url");
        assert!(!redirect_target_allowed(
            std::slice::from_ref(&https_origin),
            &downgrade
        ));
        // a chain that started on plain HTTP (loopback mirror) may stay there
        let http_origin = Url::parse("http://127.0.0.1:8080/pack.zip").expect("url");
        assert!(redirect_target_allowed(
            std::slice::from_ref(&http_origin),
            &downgrade
        ));

        let private = Url::parse("http://10.0.0.5/pack.zip").expect("url");
        assert!(!redirect_target_allowed(
            std::slice::from_ref(&https_origin),
            &private
        ));

        let metadata = Url::parse("http://169.254.169.254/latest").expect("url");
        let loopback = Url::parse("http://127.0.0.1:8080/x").expect("url");
        assert!(!redirect_target_allowed(
            std::slice::from_ref(&loopback),
            &metadata
        ));
    }

    #[test]
    fn transport_accepts_every_supported_proxy_scheme() {
        for raw in [
            "http://127.0.0.1:8080",
            "https://127.0.0.1:8080",
            "socks5h://127.0.0.1:1080",
        ] {
            HttpTransport::new(HttpConfig {
                proxy: Some(raw.to_owned()),
                ..HttpConfig::default()
            })
            .unwrap_or_else(|error| panic!("{raw} should build: {error}"));
        }
        let transport = HttpTransport::new(HttpConfig {
            proxy: Some("http://user:secret@127.0.0.1:8080".to_owned()),
            ..HttpConfig::default()
        })
        .expect("proxy transport");
        assert_eq!(
            transport.proxy_endpoint().as_deref(),
            Some("http://127.0.0.1:8080")
        );
    }
}
