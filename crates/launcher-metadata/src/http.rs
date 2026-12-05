//! The one HTTP client every metadata request goes through.
//!
//! One `reqwest` client per launcher process: connection pooling, `native-tls`, a bounded
//! redirect chain, a launcher User-Agent and two timeouts. The client understands conditional
//! GETs (ETag / Last-Modified -> 304) and retries 429/5xx with exponential backoff, letting a
//! server's `Retry-After` push the next attempt further out (capped, because a hostile or
//! broken server must not park us for hours).
//!
//! Retrying lives here instead of in `launcher-utils::retry_async` on purpose: that helper
//! cannot change the next delay after seeing a response header. The loop below is small and
//! keeps our own typed error on the way out.

use std::time::{Duration, SystemTime};

use reqwest::header::{
    CACHE_CONTROL, ETAG, HeaderMap, IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED, RETRY_AFTER,
};
use reqwest::redirect;
use url::Url;

use crate::error::{MetadataError, Result};

/// Default User-Agent. Metadata hosts ask for an identifying agent and some block the default.
pub const USER_AGENT: &str = concat!(
    "ClyroLauncher/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/bejiihiu/clyro-launcher)"
);

/// Retry budget for transient HTTP failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryConfig {
    /// Total attempts, including the first one. Zero is clamped to one.
    pub max_attempts: u32,
    /// Delay before the second attempt; doubles each time.
    pub base_delay: Duration,
    /// Ceiling for a single delay, including a server-provided `Retry-After`.
    pub max_delay: Duration,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_attempts: 4,
            base_delay: Duration::from_millis(250),
            max_delay: Duration::from_secs(10),
        }
    }
}

impl RetryConfig {
    /// Effective attempt count after clamping zero away.
    pub const fn attempts(&self) -> u32 {
        if self.max_attempts == 0 {
            1
        } else {
            self.max_attempts
        }
    }
}

/// Client-wide HTTP configuration.
#[derive(Clone)]
pub struct HttpConfig {
    /// Value of the `User-Agent` header.
    pub user_agent: String,
    /// TCP/TLS connect timeout.
    pub connect_timeout: Duration,
    /// Whole-request timeout, including the body.
    pub request_timeout: Duration,
    /// Maximum redirects to follow before the request fails.
    pub max_redirects: usize,
    /// Refuse bodies larger than this instead of buffering them.
    pub max_body_bytes: usize,
    /// Retry behaviour for 429/5xx and transient transport failures.
    pub retry: RetryConfig,
    /// Optional proxy URL (`http`, `https`, `socks5h` or `socks5`).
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
            request_timeout: Duration::from_secs(60),
            max_redirects: 5,
            max_body_bytes: 64 * 1024 * 1024,
            retry: RetryConfig::default(),
            proxy: None,
        }
    }
}

impl std::fmt::Debug for HttpConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpConfig")
            .field("user_agent", &self.user_agent)
            .field("connect_timeout", &self.connect_timeout)
            .field("request_timeout", &self.request_timeout)
            .field("max_redirects", &self.max_redirects)
            .field("max_body_bytes", &self.max_body_bytes)
            .field("retry", &self.retry)
            .field("proxy", &self.proxy.as_deref().map(redact_proxy))
            .finish()
    }
}

/// Validate a proxy endpoint before a client is built.
pub fn validate_proxy_url(raw: &str) -> std::result::Result<Url, &'static str> {
    let url = Url::parse(raw).map_err(|_| "proxy URL is not a valid absolute URL")?;
    if !matches!(url.scheme(), "http" | "https" | "socks5h" | "socks5") {
        return Err("proxy URL must use http, https, socks5h or socks5");
    }
    if url.host().is_none() {
        return Err("proxy URL must name a host");
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("proxy URL must not contain a query or fragment");
    }
    Ok(url)
}

/// Render a proxy URL without credentials, path, query or fragment.
pub(crate) fn redact_proxy(raw: &str) -> String {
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

/// Validators from the previous response, sent back on the next request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Validators {
    /// Previous `ETag`, if the server sent one.
    pub etag: Option<String>,
    /// Previous `Last-Modified`, if the server sent one.
    pub last_modified: Option<String>,
}

impl Validators {
    /// Whether there is anything to send. An empty validator set makes the request unconditional.
    pub fn is_empty(&self) -> bool {
        self.etag.is_none() && self.last_modified.is_none()
    }
}

/// A fresh 2xx body plus its cache hints.
#[derive(Debug, Clone)]
pub struct FetchedBody {
    /// Response body as UTF-8.
    pub body: String,
    /// `ETag` from the response.
    pub etag: Option<String>,
    /// `Last-Modified` from the response.
    pub last_modified: Option<String>,
    /// `Cache-Control: max-age`, `no-cache` mapped to zero.
    pub max_age: Option<Duration>,
    /// HTTP status, always in `200..300`.
    pub status: u16,
}

/// A 304 response: the cached body is still current.
#[derive(Debug, Clone)]
pub struct NotModified {
    /// `ETag` from the 304, if the server repeated or refreshed it.
    pub etag: Option<String>,
    /// `Last-Modified` from the 304, if present.
    pub last_modified: Option<String>,
    /// Freshness hint from the 304.
    pub max_age: Option<Duration>,
}

/// What a conditional GET produced.
#[derive(Debug, Clone)]
pub enum FetchResult {
    /// A 2xx body.
    Body(FetchedBody),
    /// A 304; keep the cached body.
    NotModified(NotModified),
}

#[derive(Debug)]
enum Attempt {
    Done(FetchResult),
    Retry {
        error: MetadataError,
        retry_after: Option<Duration>,
    },
    Fail(MetadataError),
}

/// Shared HTTP client for Mojang/loader metadata.
#[derive(Debug, Clone)]
pub struct MetadataHttp {
    client: reqwest::Client,
    retry: RetryConfig,
    max_body_bytes: usize,
}

impl MetadataHttp {
    /// Build a client from explicit configuration.
    pub fn new(config: HttpConfig) -> Result<Self> {
        let mut builder = reqwest::Client::builder()
            .user_agent(&config.user_agent)
            .connect_timeout(config.connect_timeout)
            .timeout(config.request_timeout)
            .redirect(redirect::Policy::limited(config.max_redirects));
        if let Some(raw) = &config.proxy {
            let url = validate_proxy_url(raw).map_err(|reason| MetadataError::InvalidProxy {
                reason: reason.to_owned(),
            })?;
            let proxy = reqwest::Proxy::all(url.as_str())
                .map_err(|source| MetadataError::Client { source })?;
            builder = builder.proxy(proxy);
        }
        let client = builder
            .build()
            .map_err(|source| MetadataError::Client { source })?;
        Ok(Self {
            client,
            retry: config.retry,
            max_body_bytes: config.max_body_bytes,
        })
    }

    /// Build a client with the launcher defaults.
    pub fn with_defaults() -> Result<Self> {
        Self::new(HttpConfig::default())
    }

    /// GET a document, conditionally when validators are available.
    ///
    /// 429 and 5xx are retried up to the configured budget, honouring `Retry-After`.
    /// Everything else is returned on the first attempt.
    pub async fn get(&self, url: &Url, validators: Option<&Validators>) -> Result<FetchResult> {
        let budget = self.retry.attempts();
        let mut attempt = 1;
        loop {
            match self.attempt(url, validators).await {
                Attempt::Done(result) => return Ok(result),
                Attempt::Fail(error) => return Err(error),
                Attempt::Retry { error, retry_after } => {
                    if attempt >= budget {
                        return Err(error);
                    }
                    let delay = self.delay(attempt, retry_after);
                    tracing::warn!(
                        url = %url,
                        attempt,
                        delay_ms = delay.as_millis(),
                        transient = error.is_transient(),
                        "metadata request failed, retrying"
                    );
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                }
            }
        }
    }

    async fn attempt(&self, url: &Url, validators: Option<&Validators>) -> Attempt {
        let mut request = self.client.get(url.clone());
        if let Some(validators) = validators {
            if let Some(etag) = &validators.etag {
                request = request.header(IF_NONE_MATCH, etag);
            }
            if let Some(last_modified) = &validators.last_modified {
                request = request.header(IF_MODIFIED_SINCE, last_modified);
            }
        }

        let mut response = match request.send().await {
            Ok(response) => response,
            Err(source) => {
                let retryable = is_transport_error(&source);
                let error = MetadataError::Network {
                    url: url.to_string(),
                    source,
                };
                return if retryable {
                    Attempt::Retry {
                        error,
                        retry_after: None,
                    }
                } else {
                    Attempt::Fail(error)
                };
            }
        };

        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let max_age = cache_max_age(&headers);
        let etag = header_string(&headers, ETAG);
        let last_modified = header_string(&headers, LAST_MODIFIED);

        match status {
            200..=299 => {
                if let Some(length) = response.content_length()
                    && length > self.max_body_bytes as u64
                {
                    return Attempt::Fail(MetadataError::BodyTooLarge {
                        url: url.to_string(),
                        size: usize::try_from(length).unwrap_or(usize::MAX),
                        limit: self.max_body_bytes,
                    });
                }
                let mut bytes = Vec::new();
                loop {
                    match response.chunk().await {
                        Ok(Some(chunk)) => {
                            let size = bytes.len().saturating_add(chunk.len());
                            if size > self.max_body_bytes {
                                return Attempt::Fail(MetadataError::BodyTooLarge {
                                    url: url.to_string(),
                                    size,
                                    limit: self.max_body_bytes,
                                });
                            }
                            bytes.extend_from_slice(&chunk);
                        }
                        Ok(None) => break,
                        Err(source) => {
                            let retryable = is_transport_error(&source);
                            let error = MetadataError::Network {
                                url: url.to_string(),
                                source,
                            };
                            return if retryable {
                                Attempt::Retry {
                                    error,
                                    retry_after: None,
                                }
                            } else {
                                Attempt::Fail(error)
                            };
                        }
                    }
                }
                let body = match String::from_utf8(bytes) {
                    Ok(body) => body,
                    Err(_) => {
                        return Attempt::Fail(MetadataError::BodyNotUtf8 {
                            url: url.to_string(),
                        });
                    }
                };
                Attempt::Done(FetchResult::Body(FetchedBody {
                    body,
                    etag,
                    last_modified,
                    max_age,
                    status,
                }))
            }
            304 => Attempt::Done(FetchResult::NotModified(NotModified {
                etag,
                last_modified,
                max_age,
            })),
            404 => Attempt::Fail(MetadataError::NotFound {
                url: url.to_string(),
            }),
            429 => {
                let retry_after = parse_retry_after(&headers);
                Attempt::Retry {
                    error: MetadataError::RateLimited {
                        url: url.to_string(),
                        retry_after,
                    },
                    retry_after,
                }
            }
            status if status >= 500 => Attempt::Retry {
                error: MetadataError::HttpStatus {
                    url: url.to_string(),
                    status,
                },
                retry_after: parse_retry_after(&headers),
            },
            status => Attempt::Fail(MetadataError::HttpStatus {
                url: url.to_string(),
                status,
            }),
        }
    }

    fn delay(&self, attempt: u32, retry_after: Option<Duration>) -> Duration {
        let factor = 2u32.saturating_pow(attempt.saturating_sub(1));
        let backoff = self
            .retry
            .base_delay
            .saturating_mul(factor)
            .min(self.retry.max_delay);
        match retry_after {
            Some(server_delay) => server_delay.max(backoff).min(self.retry.max_delay),
            None => backoff,
        }
    }
}

fn is_transport_error(error: &reqwest::Error) -> bool {
    error.is_timeout() || error.is_connect() || error.is_body()
}

fn header_string(headers: &HeaderMap, name: reqwest::header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

/// Parse `Cache-Control: max-age=N`. `no-cache`/`no-store` mean "revalidate immediately".
fn cache_max_age(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get(CACHE_CONTROL)?.to_str().ok()?;
    for directive in value.split(',') {
        let directive = directive.trim().to_ascii_lowercase();
        if directive == "no-cache" || directive == "no-store" {
            return Some(Duration::ZERO);
        }
        if let Some(seconds) = directive.strip_prefix("max-age=")
            && let Ok(seconds) = seconds.trim().parse::<u64>()
        {
            return Some(Duration::from_secs(seconds));
        }
    }
    None
}

/// Parse `Retry-After` in either form: delta-seconds or an HTTP date.
fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_attempts_is_clamped() {
        let config = RetryConfig {
            max_attempts: 0,
            ..RetryConfig::default()
        };
        assert_eq!(config.attempts(), 1);
    }

    #[test]
    fn backoff_doubles_and_is_capped() {
        let http = MetadataHttp {
            client: reqwest::Client::new(),
            retry: RetryConfig {
                max_attempts: 8,
                base_delay: Duration::from_millis(100),
                max_delay: Duration::from_millis(500),
            },
            max_body_bytes: 1024,
        };
        assert_eq!(http.delay(1, None), Duration::from_millis(100));
        assert_eq!(http.delay(2, None), Duration::from_millis(200));
        assert_eq!(http.delay(3, None), Duration::from_millis(400));
        assert_eq!(http.delay(4, None), Duration::from_millis(500));
    }

    #[test]
    fn retry_after_wins_but_stays_under_the_cap() {
        let http = MetadataHttp {
            client: reqwest::Client::new(),
            retry: RetryConfig {
                max_attempts: 4,
                base_delay: Duration::from_millis(100),
                max_delay: Duration::from_secs(5),
            },
            max_body_bytes: 1024,
        };
        assert_eq!(
            http.delay(1, Some(Duration::from_secs(2))),
            Duration::from_secs(2)
        );
        assert_eq!(
            http.delay(1, Some(Duration::from_secs(60))),
            Duration::from_secs(5)
        );
    }

    #[test]
    fn cache_control_is_case_insensitive() {
        let mut headers = HeaderMap::new();
        headers.insert(CACHE_CONTROL, "public, MAX-AGE=120".parse().unwrap());
        assert_eq!(cache_max_age(&headers), Some(Duration::from_secs(120)));

        headers.insert(CACHE_CONTROL, "no-cache".parse().unwrap());
        assert_eq!(cache_max_age(&headers), Some(Duration::ZERO));
    }

    #[test]
    fn retry_after_accepts_seconds_and_dates() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, "7".parse().unwrap());
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(7)));

        headers.insert(
            RETRY_AFTER,
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().unwrap(),
        );
        assert_eq!(parse_retry_after(&headers), Some(Duration::ZERO));
    }

    #[test]
    fn validators_know_when_empty() {
        assert!(Validators::default().is_empty());
        assert!(
            !Validators {
                etag: Some("\"x\"".to_owned()),
                last_modified: None,
            }
            .is_empty()
        );
    }

    #[test]
    fn proxy_urls_are_validated_and_redacted() {
        assert!(validate_proxy_url("http://127.0.0.1:8080").is_ok());
        assert!(validate_proxy_url("socks5h://127.0.0.1:1080").is_ok());
        assert!(validate_proxy_url("ftp://proxy.example").is_err());
        assert!(validate_proxy_url("http://proxy.example/?q=1").is_err());

        let config = HttpConfig {
            proxy: Some("http://user:secret@proxy.example:8080".to_owned()),
            ..HttpConfig::default()
        };
        let rendered = format!("{config:?}");
        assert!(!rendered.contains("secret"));
        assert!(rendered.contains("http://proxy.example:8080"));
    }

    #[test]
    fn invalid_proxy_fails_client_construction() {
        let error = MetadataHttp::new(HttpConfig {
            proxy: Some("ftp://proxy.example".to_owned()),
            ..HttpConfig::default()
        })
        .expect_err("ftp proxy must be rejected");
        assert!(matches!(error, MetadataError::InvalidProxy { .. }));

        MetadataHttp::new(HttpConfig {
            proxy: Some("socks5h://127.0.0.1:1080".to_owned()),
            ..HttpConfig::default()
        })
        .expect("socks5h proxy is supported");
    }
}
