//! The HTTP client every GitHub request goes through.
//!
//! One `reqwest` client per launcher process: pooling, `native-tls`, bounded
//! redirects, a descriptive User-Agent, two timeouts and the three GitHub
//! headers (`Authorization`, `Accept`, `X-GitHub-Api-Version`). Reads keep an
//! in-memory `ETag` cache. 429 and 5xx are retried with exponential backoff, and
//! a server `Retry-After` overrides the next delay.
//!
//! Retrying is local rather than `launcher_utils::retry_async` because a
//! response header has to change the next delay. Non-idempotent writes (release,
//! tag ref, asset upload) retry only 429: a 5xx after the host already accepted
//! the write could create a duplicate, and the caller gets a typed error instead.
//!
//! The token is read from the credential store once and cached in memory. It is
//! never put in a URL, an error, a Debug output or a log line.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use backon::{BackoffBuilder, ExponentialBuilder};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use credential_store::{CredentialId, CredentialStore, Secret};
use launcher_utils::RetryPolicy;
use repository_api::{RepositoryError, RepositoryProviderKind, RepositoryResult};
use reqwest::Method;
use reqwest::header::{
    ACCEPT, AUTHORIZATION, CONTENT_TYPE, ETAG, HeaderMap, HeaderValue, IF_NONE_MATCH, LINK,
    RETRY_AFTER,
};
use serde::de::DeserializeOwned;
use tokio::sync::Mutex as AsyncMutex;
use url::Url;

/// Production API root.
pub const DEFAULT_API_BASE: &str = "https://api.github.com/";

/// Production host for release asset uploads.
pub const DEFAULT_UPLOAD_BASE: &str = "https://uploads.github.com/";

/// GitHub's documented API version header value.
pub const API_VERSION: &str = "2026-03-10";

/// Accept media type for the JSON API.
pub const ACCEPT_JSON: &str = "application/vnd.github+json";

/// User-Agent sent on every request.
pub const USER_AGENT: &str = concat!(
    "ClyroLauncher/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/bejiihiu/clyro-launcher)"
);

/// Provider tag used in errors.
pub(crate) const PROVIDER: RepositoryProviderKind = RepositoryProviderKind::GitHub;

/// Where the token comes from.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum GitHubAuth {
    /// `api_key:github` in the credential store. The usual personal token.
    #[default]
    ApiKey,
    /// `oauth:github:{account}`. Used when the launcher completed an OAuth flow.
    OAuth {
        /// Account the token belongs to.
        account: String,
    },
    /// No `Authorization` header. Only public reads will work.
    Anonymous,
}

/// Client-wide configuration.
#[derive(Clone)]
pub struct GitHubConfig {
    /// API root. Kept as text so the default cannot fail; parsed by
    /// [`GitHubClient::new`].
    pub api_base: String,
    /// Release asset upload root.
    pub upload_base: String,
    /// `User-Agent` header.
    pub user_agent: String,
    /// TCP/TLS connect timeout.
    pub connect_timeout: Duration,
    /// Whole-request timeout.
    pub request_timeout: Duration,
    /// Refuse bodies larger than this.
    pub max_body_bytes: usize,
    /// Retry budget.
    pub retry: RetryPolicy,
    /// ETag cache entries. Zero disables the cache.
    pub cache_capacity: usize,
    /// Token source.
    pub auth: GitHubAuth,
    /// Optional proxy URL (`http`, `https`, `socks5h` or `socks5`). Credentials in
    /// the URL are used for proxy authentication and never printed.
    pub proxy: Option<String>,
}

impl std::fmt::Debug for GitHubConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitHubConfig")
            .field("api_base", &self.api_base)
            .field("upload_base", &self.upload_base)
            .field("user_agent", &self.user_agent)
            .field("connect_timeout", &self.connect_timeout)
            .field("request_timeout", &self.request_timeout)
            .field("max_body_bytes", &self.max_body_bytes)
            .field("retry", &self.retry)
            .field("cache_capacity", &self.cache_capacity)
            .field("auth", &self.auth)
            .field("proxy", &self.proxy.as_deref().map(redact_proxy))
            .finish()
    }
}

impl Default for GitHubConfig {
    fn default() -> Self {
        Self {
            api_base: DEFAULT_API_BASE.to_owned(),
            upload_base: DEFAULT_UPLOAD_BASE.to_owned(),
            user_agent: USER_AGENT.to_owned(),
            connect_timeout: Duration::from_secs(10),
            request_timeout: Duration::from_secs(120),
            max_body_bytes: 64 * 1024 * 1024,
            retry: RetryPolicy::with_max_attempts(4)
                .with_base_delay(Duration::from_millis(250))
                .with_max_delay(Duration::from_secs(15)),
            cache_capacity: 256,
            auth: GitHubAuth::ApiKey,
            proxy: None,
        }
    }
}

/// Shared GitHub HTTP client.
#[derive(Clone)]
pub struct GitHubClient {
    inner: Arc<Inner>,
}

struct Inner {
    http: reqwest::Client,
    api_base: Url,
    upload_base: Url,
    retry: RetryPolicy,
    max_body_bytes: usize,
    auth: GitHubAuth,
    store: Arc<dyn CredentialStore>,
    token: AsyncMutex<TokenState>,
    cache: Mutex<ValidatorCache>,
}

enum TokenState {
    Unread,
    Missing,
    Present(Secret),
}

impl fmt::Debug for GitHubClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GitHubClient")
            .field("api_base", &self.inner.api_base.as_str())
            .field("auth", &self.inner.auth)
            .finish_non_exhaustive()
    }
}

impl GitHubClient {
    /// Builds the client from explicit configuration and a credential store.
    pub fn new(config: GitHubConfig, store: Arc<dyn CredentialStore>) -> RepositoryResult<Self> {
        if config.user_agent.trim().is_empty() {
            return Err(RepositoryError::validation(
                "the GitHub User-Agent must identify the launcher",
            ));
        }
        if config.user_agent.contains(['\r', '\n']) {
            return Err(RepositoryError::validation(
                "the GitHub User-Agent must be a single header line",
            ));
        }
        if config.max_body_bytes == 0 {
            return Err(RepositoryError::validation(
                "max_body_bytes must be greater than zero",
            ));
        }

        let api_base = parse_base(&config.api_base, "GitHub API")?;
        let upload_base = parse_base(&config.upload_base, "GitHub upload")?;

        let mut builder = reqwest::Client::builder()
            .user_agent(&config.user_agent)
            .connect_timeout(config.connect_timeout)
            .timeout(config.request_timeout)
            .redirect(reqwest::redirect::Policy::limited(5));
        if let Some(proxy) = build_proxy(&config.proxy)? {
            builder = builder.proxy(proxy);
        }
        let http = builder.build().map_err(|error| {
            RepositoryError::validation(format!("could not build the GitHub HTTP client: {error}"))
        })?;

        Ok(Self {
            inner: Arc::new(Inner {
                http,
                api_base,
                upload_base,
                retry: config.retry,
                max_body_bytes: config.max_body_bytes,
                auth: config.auth,
                store,
                token: AsyncMutex::new(TokenState::Unread),
                cache: Mutex::new(ValidatorCache::new(config.cache_capacity)),
            }),
        })
    }

    /// API root actually in use.
    pub fn api_base(&self) -> &Url {
        &self.inner.api_base
    }

    /// Builds `https://api.github.com/{segments}`.
    pub(crate) fn api(&self, segments: &[&str]) -> RepositoryResult<Url> {
        append_segments(&self.inner.api_base, segments)
    }

    /// Builds `https://uploads.github.com/{segments}`.
    pub(crate) fn upload_endpoint(&self, segments: &[&str]) -> RepositoryResult<Url> {
        append_segments(&self.inner.upload_base, segments)
    }

    /// One JSON request, parsed.
    pub(crate) async fn json<T>(
        &self,
        method: Method,
        url: Url,
        operation: &str,
        resource: Resource<'_>,
        body: Option<&serde_json::Value>,
        options: SendOptions,
    ) -> RepositoryResult<T>
    where
        T: DeserializeOwned,
    {
        let response = self
            .request(method, url, operation, resource, Body::Json(body), options)
            .await?;
        serde_json::from_slice(&response.bytes).map_err(|error| {
            RepositoryError::parse(PROVIDER, response.url, format!("invalid JSON: {error}"))
        })
    }

    /// A GET of one object.
    pub(crate) async fn get_json<T>(
        &self,
        url: Url,
        operation: &str,
        resource: Resource<'_>,
    ) -> RepositoryResult<T>
    where
        T: DeserializeOwned,
    {
        self.json(
            Method::GET,
            url,
            operation,
            resource,
            None,
            SendOptions {
                idempotent: true,
                cache: true,
                conflict_on_422: false,
            },
        )
        .await
    }

    /// A GET of a paginated collection, following `Link: rel="next"` up to a
    /// bounded number of pages.
    pub(crate) async fn get_collection<T>(
        &self,
        mut url: Url,
        operation: &str,
        resource: Resource<'_>,
    ) -> RepositoryResult<Vec<T>>
    where
        T: DeserializeOwned,
    {
        const MAX_PAGES: usize = 10;
        let mut items = Vec::new();
        for _ in 0..MAX_PAGES {
            let response = self
                .request(
                    Method::GET,
                    url,
                    operation,
                    resource,
                    Body::Json(None),
                    SendOptions {
                        idempotent: true,
                        // a 304 carries no Link header, so caching a paginated page
                        // would silently truncate the collection
                        cache: false,
                        conflict_on_422: false,
                    },
                )
                .await?;
            let mut page: Vec<T> = serde_json::from_slice(&response.bytes).map_err(|error| {
                RepositoryError::parse(
                    PROVIDER,
                    response.url.clone(),
                    format!("invalid JSON: {error}"),
                )
            })?;
            items.append(&mut page);
            match next_link(&response.headers) {
                Some(next) => url = next,
                None => return Ok(items),
            }
        }
        Ok(items)
    }

    /// Uploads one release asset as raw bytes.
    pub(crate) async fn upload_asset(
        &self,
        url: Url,
        content_type: &str,
        bytes: &[u8],
    ) -> RepositoryResult<Vec<u8>> {
        let response = self
            .request(
                Method::POST,
                url,
                "upload a release asset",
                Resource {
                    kind: "release asset",
                    id: "upload",
                },
                Body::Raw {
                    content_type,
                    bytes,
                },
                SendOptions {
                    idempotent: false,
                    cache: false,
                    conflict_on_422: false,
                },
            )
            .await?;
        Ok(response.bytes)
    }

    /// The single retry/response loop.
    async fn request(
        &self,
        method: Method,
        url: Url,
        operation: &str,
        resource: Resource<'_>,
        body: Body<'_>,
        options: SendOptions,
    ) -> RepositoryResult<ResponseBody> {
        let attempts = self.inner.retry.attempts();
        let mut delays = backoff(&self.inner.retry);
        let cached = if options.cache {
            self.cache_get(url.as_str())
        } else {
            None
        };
        let mut attempt: u32 = 1;

        loop {
            let authorization = self.authorization(operation).await?;
            let auth_sent = authorization.is_some();
            let mut builder = self.inner.http.request(method.clone(), url.clone());
            builder = builder.header(ACCEPT, ACCEPT_JSON);
            builder = builder.header("X-GitHub-Api-Version", API_VERSION);
            if let Some(value) = &authorization {
                builder = builder.header(AUTHORIZATION, value.clone());
            }
            if let Some(entry) = &cached {
                builder = builder.header(IF_NONE_MATCH, &entry.etag);
            }
            builder = match &body {
                Body::Json(Some(value)) => builder.json(value),
                Body::Json(None) => builder,
                Body::Raw {
                    content_type,
                    bytes,
                } => builder
                    .header(CONTENT_TYPE, *content_type)
                    .body(bytes.to_vec()),
            };

            let response = match builder.send().await {
                Ok(response) => response,
                Err(source) => {
                    let retryable = options.idempotent && is_transport_error(&source);
                    let error = RepositoryError::network(
                        PROVIDER,
                        url.as_str(),
                        source.without_url().to_string(),
                    );
                    if !retryable || attempt >= attempts {
                        return Err(error);
                    }
                    let delay = next_delay(&mut delays, &self.inner.retry, None);
                    warn_retry(&url, attempt, None, delay);
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                    continue;
                }
            };

            let status = response.status().as_u16();
            if status == 304 {
                if let Some(entry) = cached.clone() {
                    return Ok(ResponseBody {
                        bytes: entry.body,
                        headers: response.headers().clone(),
                        url: url.to_string(),
                    });
                }
                return Err(RepositoryError::parse(
                    PROVIDER,
                    url.as_str(),
                    "the server answered 304 for an uncached request",
                ));
            }

            if (200..=299).contains(&status) {
                let headers = response.headers().clone();
                let bytes = self.read_body(&url, response).await?;
                if options.cache
                    && let Some(etag) = header_string(&headers, ETAG)
                {
                    self.cache_put(url.as_str(), &etag, &bytes);
                }
                return Ok(ResponseBody {
                    bytes,
                    headers,
                    url: url.to_string(),
                });
            }

            let retry_after = parse_retry_after(response.headers());
            let message = error_message(response).await;

            if status == 429 {
                let error = RepositoryError::RateLimited {
                    provider: PROVIDER,
                    retry_after_secs: retry_after.map(|delay| delay.as_secs()),
                };
                if attempt >= attempts {
                    return Err(error);
                }
                let delay = next_delay(&mut delays, &self.inner.retry, retry_after);
                warn_retry(&url, attempt, Some(status), delay);
                tokio::time::sleep(delay).await;
                attempt += 1;
                continue;
            }

            if (500..=599).contains(&status) && options.idempotent {
                let error = RepositoryError::Network {
                    provider: PROVIDER,
                    url: url.to_string(),
                    message: format!("HTTP {status}: {message}"),
                };
                if attempt >= attempts {
                    return Err(error);
                }
                let delay = next_delay(&mut delays, &self.inner.retry, retry_after);
                warn_retry(&url, attempt, Some(status), delay);
                tokio::time::sleep(delay).await;
                attempt += 1;
                continue;
            }

            return Err(map_status(
                status,
                operation,
                &resource,
                &message,
                auth_sent,
                options.conflict_on_422,
            ));
        }
    }

    async fn read_body(&self, url: &Url, response: reqwest::Response) -> RepositoryResult<Vec<u8>> {
        if let Some(declared) = response.content_length()
            && declared > self.inner.max_body_bytes as u64
        {
            return Err(RepositoryError::parse(
                PROVIDER,
                url.as_str(),
                format!(
                    "response is {declared} bytes, over the {} byte limit",
                    self.inner.max_body_bytes
                ),
            ));
        }
        let mut response = response;
        let mut body = Vec::new();
        loop {
            let chunk = response.chunk().await.map_err(|source| {
                RepositoryError::network(PROVIDER, url.as_str(), source.without_url().to_string())
            })?;
            let Some(chunk) = chunk else {
                break;
            };
            if body.len().saturating_add(chunk.len()) > self.inner.max_body_bytes {
                return Err(RepositoryError::parse(
                    PROVIDER,
                    url.as_str(),
                    "response body is over the configured limit",
                ));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }

    /// Reads the token once and turns it into a header value.
    async fn authorization(&self, operation: &str) -> RepositoryResult<Option<HeaderValue>> {
        if self.inner.auth == GitHubAuth::Anonymous {
            return Ok(None);
        }
        let mut state = self.inner.token.lock().await;
        if matches!(*state, TokenState::Unread) {
            let id = match &self.inner.auth {
                GitHubAuth::ApiKey => CredentialId::api_key("github"),
                GitHubAuth::OAuth { account } => CredentialId::oauth("github", account),
                GitHubAuth::Anonymous => return Ok(None),
            }
            .map_err(|error| {
                RepositoryError::validation(format!("invalid GitHub credential id: {error}"))
            })?;
            match self.inner.store.get(&id).await {
                Ok(Some(secret)) => *state = TokenState::Present(secret),
                Ok(None) => *state = TokenState::Missing,
                Err(error) => {
                    // the credential error never carries the secret itself
                    tracing::debug!(error = %error, "github credential store read failed");
                    return Err(RepositoryError::AuthRequired {
                        provider: PROVIDER,
                        operation: operation.to_owned(),
                    });
                }
            }
        }
        match &*state {
            TokenState::Present(secret) => {
                let value = HeaderValue::from_str(&format!("Bearer {}", secret.expose())).map_err(
                    |_| RepositoryError::AuthRequired {
                        provider: PROVIDER,
                        operation: operation.to_owned(),
                    },
                )?;
                Ok(Some(value))
            }
            _ => Ok(None),
        }
    }

    /// Fails with `AuthRequired` before a write when no token is stored.
    ///
    /// Reads may be anonymous; a publish or a repository creation may not.
    pub(crate) async fn require_authorization(&self, operation: &str) -> RepositoryResult<()> {
        if self.authorization(operation).await?.is_some() {
            Ok(())
        } else {
            Err(RepositoryError::AuthRequired {
                provider: PROVIDER,
                operation: operation.to_owned(),
            })
        }
    }

    fn cache_get(&self, key: &str) -> Option<CacheEntry> {
        self.cache_lock().get(key)
    }

    fn cache_put(&self, key: &str, etag: &str, body: &[u8]) {
        self.cache_lock().put(key, etag, body);
    }

    fn cache_lock(&self) -> MutexGuard<'_, ValidatorCache> {
        match self.inner.cache.lock() {
            Ok(guard) => guard,
            // a panic while holding the cache must not take the client down
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

/// What a request body looks like.
enum Body<'a> {
    Json(Option<&'a serde_json::Value>),
    Raw {
        content_type: &'a str,
        bytes: &'a [u8],
    },
}

/// Per-request options.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SendOptions {
    /// Safe to retry through a 5xx or a transport failure.
    pub idempotent: bool,
    /// Use the ETag validator cache.
    pub cache: bool,
    /// Map 422 to a conflict (a refused fast-forward).
    pub conflict_on_422: bool,
}

impl SendOptions {
    /// A write that must not be retried after the host may have accepted it.
    pub(crate) const fn write_once() -> Self {
        Self {
            idempotent: false,
            cache: false,
            conflict_on_422: false,
        }
    }

    /// A content-addressed write (blob/tree): safe to retry.
    pub(crate) const fn idempotent_write() -> Self {
        Self {
            idempotent: true,
            cache: false,
            conflict_on_422: false,
        }
    }
}

/// What a failed lookup was about, for `NotFound`.
#[derive(Clone, Copy)]
pub(crate) struct Resource<'a> {
    pub kind: &'static str,
    pub id: &'a str,
}

/// One successful response.
pub(crate) struct ResponseBody {
    pub bytes: Vec<u8>,
    pub headers: HeaderMap,
    pub url: String,
}

fn parse_base(raw: &str, what: &str) -> RepositoryResult<Url> {
    let mut url = Url::parse(raw).map_err(|error| {
        RepositoryError::validation(format!("invalid {what} base URL: {error}"))
    })?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(RepositoryError::validation(format!(
            "the {what} base URL must use http or https"
        )));
    }
    if !url.path().ends_with('/') {
        let path = format!("{}/", url.path());
        url.set_path(&path);
    }
    Ok(url)
}

fn append_segments(base: &Url, segments: &[&str]) -> RepositoryResult<Url> {
    let mut url = base.clone();
    {
        let mut path = url.path_segments_mut().map_err(|_| {
            RepositoryError::validation("the GitHub base URL cannot be appended to")
        })?;
        path.pop_if_empty();
        for segment in segments {
            path.push(segment);
        }
    }
    Ok(url)
}

fn map_status(
    status: u16,
    operation: &str,
    resource: &Resource<'_>,
    message: &str,
    auth_sent: bool,
    conflict_on_422: bool,
) -> RepositoryError {
    match status {
        401 => {
            if auth_sent {
                RepositoryError::AuthDenied {
                    provider: PROVIDER,
                    operation: operation.to_owned(),
                    message: truncate(message),
                }
            } else {
                RepositoryError::AuthRequired {
                    provider: PROVIDER,
                    operation: operation.to_owned(),
                }
            }
        }
        403 => RepositoryError::AuthDenied {
            provider: PROVIDER,
            operation: operation.to_owned(),
            message: truncate(message),
        },
        404 => RepositoryError::NotFound {
            provider: PROVIDER,
            kind: resource.kind,
            id: resource.id.to_owned(),
        },
        409 => RepositoryError::Conflict {
            provider: PROVIDER,
            detail: truncate(message),
        },
        422 if conflict_on_422 => RepositoryError::Conflict {
            provider: PROVIDER,
            detail: truncate(message),
        },
        400 | 422 => RepositoryError::Validation {
            detail: truncate(message),
        },
        other => RepositoryError::Validation {
            detail: format!(
                "the GitHub API answered HTTP {other}: {}",
                truncate(message)
            ),
        },
    }
}

async fn error_message(mut response: reqwest::Response) -> String {
    let mut buffer = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        let remaining = 1024usize.saturating_sub(buffer.len());
        if remaining == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
        if buffer.len() >= 1024 {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buffer);
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text)
        && let Some(message) = value.get("message").and_then(serde_json::Value::as_str)
    {
        return message.trim().to_owned();
    }
    let text = text.trim();
    if text.is_empty() {
        "request failed".to_owned()
    } else {
        text.to_owned()
    }
}

fn truncate(message: &str) -> String {
    let trimmed = message.trim();
    if trimmed.chars().count() <= 300 {
        return trimmed.to_owned();
    }
    let short: String = trimmed.chars().take(300).collect();
    format!("{short}…")
}

fn header_string(headers: &HeaderMap, name: reqwest::header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

fn next_link(headers: &HeaderMap) -> Option<Url> {
    let raw = headers.get(LINK)?.to_str().ok()?;
    for part in raw.split(',') {
        if part.contains("rel=\"next\"") {
            let start = part.find('<')? + 1;
            let end = part.find('>')?;
            return Url::parse(part.get(start..end)?.trim()).ok();
        }
    }
    None
}

/// `Retry-After` arrives as delta-seconds or an HTTP date.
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

fn is_transport_error(error: &reqwest::Error) -> bool {
    error.is_timeout() || error.is_connect() || error.is_body()
}

fn backoff(retry: &RetryPolicy) -> impl Iterator<Item = Duration> {
    let base = retry.base_delay.min(retry.max_delay);
    let builder = ExponentialBuilder::new()
        .with_factor(2.0)
        .with_min_delay(base)
        .with_max_delay(retry.max_delay)
        .with_max_times(retry.attempts().saturating_sub(1) as usize);
    let builder = if retry.jitter {
        builder.with_jitter()
    } else {
        builder
    };
    builder.build()
}

fn next_delay(
    backoff: &mut impl Iterator<Item = Duration>,
    retry: &RetryPolicy,
    retry_after: Option<Duration>,
) -> Duration {
    let base = backoff.next().unwrap_or(retry.max_delay);
    match retry_after {
        Some(server) => server.max(base).min(retry.max_delay),
        None => base.min(retry.max_delay),
    }
}

fn warn_retry(url: &Url, attempt: u32, status: Option<u16>, delay: Duration) {
    tracing::warn!(
        url = %url,
        attempt,
        status = status.unwrap_or(0),
        delay_ms = delay.as_millis(),
        "github request failed, retrying"
    );
}

#[derive(Clone)]
struct CacheEntry {
    etag: String,
    body: Vec<u8>,
}

struct ValidatorCache {
    entries: HashMap<String, CacheEntry>,
    order: VecDeque<String>,
    capacity: usize,
}

impl ValidatorCache {
    fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            capacity,
        }
    }

    fn get(&self, key: &str) -> Option<CacheEntry> {
        self.entries.get(key).cloned()
    }

    fn put(&mut self, key: &str, etag: &str, body: &[u8]) {
        if self.capacity == 0 {
            return;
        }
        let entry = CacheEntry {
            etag: etag.to_owned(),
            body: body.to_vec(),
        };
        if self.entries.insert(key.to_owned(), entry).is_some() {
            return;
        }
        self.order.push_back(key.to_owned());
        while self.order.len() > self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            }
        }
    }
}

/// Decodes GitHub's pretty-printed base64 (it inserts newlines).
pub(crate) fn decode_base64(content: &str) -> RepositoryResult<Vec<u8>> {
    let compact: String = content
        .chars()
        .filter(|character| !character.is_ascii_whitespace())
        .collect();
    BASE64.decode(compact.as_bytes()).map_err(|error| {
        RepositoryError::parse(PROVIDER, "file content", format!("bad base64: {error}"))
    })
}

/// Encodes bytes for the blob API.
pub(crate) fn encode_base64(bytes: &[u8]) -> String {
    BASE64.encode(bytes)
}

fn build_proxy(raw: &Option<String>) -> RepositoryResult<Option<reqwest::Proxy>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let url = validate_proxy_url(raw)?;
    let proxy = reqwest::Proxy::all(url.as_str()).map_err(|error| {
        RepositoryError::validation(format!(
            "could not configure the GitHub proxy: {}",
            error.without_url()
        ))
    })?;
    Ok(Some(proxy))
}

fn validate_proxy_url(raw: &str) -> RepositoryResult<Url> {
    let url = Url::parse(raw)
        .map_err(|_| RepositoryError::validation("proxy URL is not a valid absolute URL"))?;
    if !matches!(url.scheme(), "http" | "https" | "socks5h" | "socks5") {
        return Err(RepositoryError::validation(
            "proxy URL must use http, https, socks5h or socks5",
        ));
    }
    if url.host().is_none() {
        return Err(RepositoryError::validation("proxy URL must name a host"));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(RepositoryError::validation(
            "proxy URL must not contain a query or fragment",
        ));
    }
    Ok(url)
}

fn redact_proxy(raw: &str) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_urls_must_be_http_and_get_a_trailing_slash() {
        let base = parse_base("https://api.github.com", "GitHub API").expect("base");
        assert_eq!(base.as_str(), "https://api.github.com/");
        assert!(parse_base("ftp://api.github.com", "GitHub API").is_err());
        assert!(parse_base("not a url", "GitHub API").is_err());
    }

    #[test]
    fn segments_are_appended_without_double_slashes() {
        let base = parse_base("https://api.github.com/", "GitHub API").expect("base");
        let url = append_segments(&base, &["repos", "o", "r"]).expect("url");
        assert_eq!(url.as_str(), "https://api.github.com/repos/o/r");
    }

    #[test]
    fn next_link_only_takes_the_next_relation() {
        let mut headers = HeaderMap::new();
        headers.insert(
            LINK,
            "<https://api.github.com/x?page=2>; rel=\"next\", <https://api.github.com/x?page=5>; rel=\"last\""
                .parse()
                .expect("header"),
        );
        assert_eq!(
            next_link(&headers).map(|url| url.to_string()),
            Some("https://api.github.com/x?page=2".to_owned())
        );
        headers.insert(
            LINK,
            "<https://api.github.com/x?page=5>; rel=\"last\""
                .parse()
                .expect("header"),
        );
        assert!(next_link(&headers).is_none());
    }

    #[test]
    fn retry_after_accepts_seconds_and_dates() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, "9".parse().expect("header"));
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(9)));
        headers.insert(
            RETRY_AFTER,
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().expect("header"),
        );
        assert_eq!(parse_retry_after(&headers), Some(Duration::ZERO));
    }

    #[test]
    fn base64_round_trip_tolerates_newlines() {
        let encoded = "aGVs\nbG8=";
        assert_eq!(decode_base64(encoded).expect("decode"), b"hello");
        assert_eq!(encode_base64(b"hello"), "aGVsbG8=");
    }

    #[test]
    fn status_mapping_is_typed() {
        let resource = Resource {
            kind: "repository",
            id: "o/r",
        };
        assert!(matches!(
            map_status(401, "inspect", &resource, "", false, false),
            RepositoryError::AuthRequired { .. }
        ));
        assert!(matches!(
            map_status(401, "inspect", &resource, "", true, false),
            RepositoryError::AuthDenied { .. }
        ));
        assert!(matches!(
            map_status(404, "inspect", &resource, "", true, false),
            RepositoryError::NotFound { .. }
        ));
        assert!(matches!(
            map_status(422, "publish", &resource, "not a fast forward", true, true),
            RepositoryError::Conflict { .. }
        ));
        assert!(matches!(
            map_status(409, "publish", &resource, "not a fast forward", true, false),
            RepositoryError::Conflict { .. }
        ));
        assert!(matches!(
            map_status(422, "publish", &resource, "bad tree", true, false),
            RepositoryError::Validation { .. }
        ));
    }

    #[test]
    fn cache_evicts_the_oldest_entry() {
        let mut cache = ValidatorCache::new(2);
        cache.put("a", "1", b"a");
        cache.put("b", "2", b"b");
        cache.put("c", "3", b"c");
        assert!(cache.get("a").is_none());
        assert!(cache.get("c").is_some());
    }

    #[test]
    fn proxy_is_validated_and_redacted() {
        let config = GitHubConfig {
            proxy: Some("http://user:secret@proxy.example:8080".to_owned()),
            ..GitHubConfig::default()
        };
        let rendered = format!("{config:?}");
        assert!(!rendered.contains("secret"));
        assert!(rendered.contains("http://proxy.example:8080"));

        assert!(build_proxy(&Some("ftp://proxy.example".to_owned())).is_err());
        assert!(
            build_proxy(&Some("socks5h://127.0.0.1:1080".to_owned()))
                .expect("socks5h proxy")
                .is_some()
        );
    }
}
