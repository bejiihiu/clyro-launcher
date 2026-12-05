//! The HTTP client every GitLab request goes through.
//!
//! One `reqwest` client per launcher process: pooling, `native-tls`, bounded
//! redirects, a descriptive User-Agent, two timeouts and the project path
//! percent-encoded exactly as GitLab expects (`acme/pack` becomes `acme%2Fpack`
//! in the path). 429 and 5xx are retried with exponential backoff and a server
//! `Retry-After` overrides the next delay.
//!
//! The token is read from the credential store once and cached in memory. A
//! personal token goes in the `PRIVATE-TOKEN` header; an OAuth token goes in
//! `Authorization: Bearer`. Neither ever appears in a URL, error, Debug output or
//! log line.

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use backon::{BackoffBuilder, ExponentialBuilder};
use credential_store::{CredentialId, CredentialStore, Secret};
use launcher_utils::RetryPolicy;
use repository_api::{RepositoryError, RepositoryProviderKind, RepositoryResult};
use reqwest::Method;
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderValue, LINK, RETRY_AFTER};
use serde::de::DeserializeOwned;
use tokio::sync::Mutex as AsyncMutex;
use url::Url;

/// Production API root.
pub const DEFAULT_API_BASE: &str = "https://gitlab.com/api/v4/";

/// User-Agent sent on every request.
pub const USER_AGENT: &str = concat!(
    "ClyroLauncher/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/bejiihiu/clyro-launcher)"
);

/// Provider tag used in errors.
pub(crate) const PROVIDER: RepositoryProviderKind = RepositoryProviderKind::GitLab;

/// Where the token comes from and which header carries it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum GitLabAuth {
    /// `api_key:gitlab`, sent as `PRIVATE-TOKEN`.
    #[default]
    PrivateToken,
    /// `oauth:gitlab:{account}`, sent as `Authorization: Bearer`.
    OAuth {
        /// Account the token belongs to.
        account: String,
    },
    /// No credential header. Only public reads will work.
    Anonymous,
}

/// Client-wide configuration.
#[derive(Clone)]
pub struct GitLabConfig {
    /// API root, usually ending in `/api/v4/`.
    pub api_base: String,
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
    /// Token source.
    pub auth: GitLabAuth,
    /// Optional proxy URL (`http`, `https`, `socks5h` or `socks5`). Credentials in
    /// the URL are used for proxy authentication and never printed.
    pub proxy: Option<String>,
}

impl std::fmt::Debug for GitLabConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitLabConfig")
            .field("api_base", &self.api_base)
            .field("user_agent", &self.user_agent)
            .field("connect_timeout", &self.connect_timeout)
            .field("request_timeout", &self.request_timeout)
            .field("max_body_bytes", &self.max_body_bytes)
            .field("retry", &self.retry)
            .field("auth", &self.auth)
            .field("proxy", &self.proxy.as_deref().map(redact_proxy))
            .finish()
    }
}

impl Default for GitLabConfig {
    fn default() -> Self {
        Self {
            api_base: DEFAULT_API_BASE.to_owned(),
            user_agent: USER_AGENT.to_owned(),
            connect_timeout: Duration::from_secs(10),
            request_timeout: Duration::from_secs(120),
            max_body_bytes: 64 * 1024 * 1024,
            retry: RetryPolicy::with_max_attempts(4)
                .with_base_delay(Duration::from_millis(250))
                .with_max_delay(Duration::from_secs(15)),
            auth: GitLabAuth::PrivateToken,
            proxy: None,
        }
    }
}

/// Shared GitLab HTTP client.
#[derive(Clone)]
pub struct GitLabClient {
    inner: Arc<Inner>,
}

struct Inner {
    http: reqwest::Client,
    api_base: Url,
    retry: RetryPolicy,
    max_body_bytes: usize,
    auth: GitLabAuth,
    store: Arc<dyn CredentialStore>,
    token: AsyncMutex<TokenState>,
}

enum TokenState {
    Unread,
    Missing,
    Present(Secret),
}

impl fmt::Debug for GitLabClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GitLabClient")
            .field("api_base", &self.inner.api_base.as_str())
            .field("auth", &self.inner.auth)
            .finish_non_exhaustive()
    }
}

impl GitLabClient {
    /// Builds the client from explicit configuration and a credential store.
    pub fn new(config: GitLabConfig, store: Arc<dyn CredentialStore>) -> RepositoryResult<Self> {
        if config.user_agent.trim().is_empty() {
            return Err(RepositoryError::validation(
                "the GitLab User-Agent must identify the launcher",
            ));
        }
        if config.user_agent.contains(['\r', '\n']) {
            return Err(RepositoryError::validation(
                "the GitLab User-Agent must be a single header line",
            ));
        }
        if config.max_body_bytes == 0 {
            return Err(RepositoryError::validation(
                "max_body_bytes must be greater than zero",
            ));
        }

        let mut api_base = Url::parse(&config.api_base).map_err(|error| {
            RepositoryError::validation(format!("invalid GitLab API base URL: {error}"))
        })?;
        if !matches!(api_base.scheme(), "http" | "https") {
            return Err(RepositoryError::validation(
                "the GitLab API base URL must use http or https",
            ));
        }
        if !api_base.path().ends_with('/') {
            let path = format!("{}/", api_base.path());
            api_base.set_path(&path);
        }

        let mut builder = reqwest::Client::builder()
            .user_agent(&config.user_agent)
            .connect_timeout(config.connect_timeout)
            .timeout(config.request_timeout)
            .redirect(reqwest::redirect::Policy::limited(5));
        if let Some(proxy) = build_proxy(&config.proxy)? {
            builder = builder.proxy(proxy);
        }
        let http = builder.build().map_err(|error| {
            RepositoryError::validation(format!("could not build the GitLab HTTP client: {error}"))
        })?;

        Ok(Self {
            inner: Arc::new(Inner {
                http,
                api_base,
                retry: config.retry,
                max_body_bytes: config.max_body_bytes,
                auth: config.auth,
                store,
                token: AsyncMutex::new(TokenState::Unread),
            }),
        })
    }

    /// API root actually in use.
    pub fn api_base(&self) -> &Url {
        &self.inner.api_base
    }

    /// Percent-encodes one path segment, including `/`.
    ///
    /// GitLab takes the whole project path (`group/subgroup/project`) and the
    /// whole file path as a single URL segment.
    pub fn encode_project(path: &str) -> String {
        encode_segment(path)
    }

    /// Builds an API URL. `project` is passed as one segment on purpose.
    pub(crate) fn api(&self, segments: &[&str]) -> RepositoryResult<Url> {
        let mut url = self.inner.api_base.clone();
        {
            let mut path = url.path_segments_mut().map_err(|_| {
                RepositoryError::validation("the GitLab base URL cannot be appended to")
            })?;
            path.pop_if_empty();
            for segment in segments {
                path.push(segment);
            }
        }
        Ok(url)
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
            .request(
                method,
                url,
                operation,
                resource,
                Body::Json(body.cloned()),
                options,
            )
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
            SendOptions::read(),
        )
        .await
    }

    /// A GET of a paginated collection, following `Link: rel="next"`.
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
                    SendOptions::read(),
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

    /// Multipart upload of one file. Used for project uploads.
    pub(crate) async fn upload_file(
        &self,
        url: Url,
        file_name: &str,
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
                    id: file_name,
                },
                Body::Multipart {
                    file_name: file_name.to_owned(),
                    content_type: content_type.to_owned(),
                    bytes: bytes.to_vec(),
                },
                SendOptions::write_once(),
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
        body: Body,
        options: SendOptions,
    ) -> RepositoryResult<ResponseBody> {
        let attempts = self.inner.retry.attempts();
        let mut delays = backoff(&self.inner.retry);
        let mut attempt: u32 = 1;

        loop {
            let credential = self.credential().await?;
            let auth_sent = credential.is_some();
            let mut builder = self.inner.http.request(method.clone(), url.clone());
            builder = builder.header(ACCEPT, "application/json");
            if let Some((name, value)) = &credential {
                builder = builder.header(name.clone(), value.clone());
            }
            builder = match &body {
                Body::Json(Some(value)) => builder.json(value),
                Body::Json(None) => builder,
                Body::Multipart {
                    file_name,
                    content_type,
                    bytes,
                } => {
                    // a multipart body is consumed by the first attempt, so it is
                    // rebuilt from these fields on every retry
                    let part = reqwest::multipart::Part::bytes(bytes.clone())
                        .file_name(file_name.clone())
                        .mime_str(content_type)
                        .map_err(|error| {
                            RepositoryError::validation(format!(
                                "invalid asset content type `{content_type}`: {error}"
                            ))
                        })?;
                    let form = reqwest::multipart::Form::new().part("file", part);
                    builder.multipart(form)
                }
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
            if (200..=299).contains(&status) {
                let headers = response.headers().clone();
                let bytes = self.read_body(&url, response).await?;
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
                options.conflict_on_validation,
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

    /// Reads the token once and returns the header it belongs in.
    async fn credential(
        &self,
    ) -> RepositoryResult<Option<(reqwest::header::HeaderName, HeaderValue)>> {
        if self.inner.auth == GitLabAuth::Anonymous {
            return Ok(None);
        }
        let mut state = self.inner.token.lock().await;
        if matches!(*state, TokenState::Unread) {
            let id = match &self.inner.auth {
                GitLabAuth::PrivateToken => CredentialId::api_key("gitlab"),
                GitLabAuth::OAuth { account } => CredentialId::oauth("gitlab", account),
                GitLabAuth::Anonymous => return Ok(None),
            }
            .map_err(|error| {
                RepositoryError::validation(format!("invalid GitLab credential id: {error}"))
            })?;
            match self.inner.store.get(&id).await {
                Ok(Some(secret)) => *state = TokenState::Present(secret),
                Ok(None) => *state = TokenState::Missing,
                Err(error) => {
                    tracing::debug!(error = %error, "gitlab credential store read failed");
                    return Err(RepositoryError::AuthRequired {
                        provider: PROVIDER,
                        operation: "authenticate".to_owned(),
                    });
                }
            }
        }
        let Some(secret) = (match &*state {
            TokenState::Present(secret) => Some(secret),
            _ => None,
        }) else {
            return Ok(None);
        };
        let (name, prefix): (reqwest::header::HeaderName, &str) = match self.inner.auth {
            GitLabAuth::OAuth { .. } => (AUTHORIZATION, "Bearer "),
            _ => (
                reqwest::header::HeaderName::from_static("private-token"),
                "",
            ),
        };
        let value =
            HeaderValue::from_str(&format!("{prefix}{}", secret.expose())).map_err(|_| {
                RepositoryError::AuthRequired {
                    provider: PROVIDER,
                    operation: "authenticate".to_owned(),
                }
            })?;
        Ok(Some((name, value)))
    }

    /// Fails with `AuthRequired` before a write when no token is stored.
    pub(crate) async fn require_authorization(&self, operation: &str) -> RepositoryResult<()> {
        if self.credential().await?.is_some() {
            Ok(())
        } else {
            Err(RepositoryError::AuthRequired {
                provider: PROVIDER,
                operation: operation.to_owned(),
            })
        }
    }
}

/// What a request body looks like.
enum Body {
    Json(Option<serde_json::Value>),
    Multipart {
        file_name: String,
        content_type: String,
        bytes: Vec<u8>,
    },
}

/// Per-request options.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SendOptions {
    /// Safe to retry through a 5xx or a transport failure.
    pub idempotent: bool,
    /// Map 400/409/422 to a conflict (a refused create).
    pub conflict_on_validation: bool,
}

impl SendOptions {
    /// A plain read.
    pub(crate) const fn read() -> Self {
        Self {
            idempotent: true,
            conflict_on_validation: false,
        }
    }

    /// A write that must not be retried after the host may have accepted it.
    pub(crate) const fn write_once() -> Self {
        Self {
            idempotent: false,
            conflict_on_validation: false,
        }
    }

    /// A create that should report a duplicate as a conflict.
    pub(crate) const fn create_unique() -> Self {
        Self {
            idempotent: false,
            conflict_on_validation: true,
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

fn encode_segment(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn map_status(
    status: u16,
    operation: &str,
    resource: &Resource<'_>,
    message: &str,
    auth_sent: bool,
    conflict_on_validation: bool,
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
        400 | 422 if conflict_on_validation => RepositoryError::Conflict {
            provider: PROVIDER,
            detail: truncate(message),
        },
        400 | 422 => RepositoryError::Validation {
            detail: truncate(message),
        },
        other => RepositoryError::Validation {
            detail: format!(
                "the GitLab API answered HTTP {other}: {}",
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
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
        for key in ["message", "error"] {
            if let Some(message) = value.get(key).and_then(serde_json::Value::as_str) {
                return message.trim().to_owned();
            }
        }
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
        "gitlab request failed, retrying"
    );
}

fn build_proxy(raw: &Option<String>) -> RepositoryResult<Option<reqwest::Proxy>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let url = validate_proxy_url(raw)?;
    let proxy = reqwest::Proxy::all(url.as_str()).map_err(|error| {
        RepositoryError::validation(format!(
            "could not configure the GitLab proxy: {}",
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
    fn project_paths_are_percent_encoded_as_one_segment() {
        assert_eq!(encode_segment("acme/pack"), "acme%2Fpack");
        assert_eq!(
            encode_segment("group/subgroup/pack"),
            "group%2Fsubgroup%2Fpack"
        );
        assert_eq!(encode_segment("pack"), "pack");
        assert_eq!(encode_segment("a b"), "a%20b");
    }

    #[test]
    fn project_segment_survives_url_building_without_double_encoding() {
        let client = GitLabClient::new(
            GitLabConfig {
                api_base: "https://gitlab.com/api/v4/".to_owned(),
                ..GitLabConfig::default()
            },
            Arc::new(credential_store::MemoryStore::new()),
        )
        .expect("client");
        let url = client
            .api(&["projects", "acme/pack", "repository", "branches"])
            .expect("url");
        assert_eq!(
            url.as_str(),
            "https://gitlab.com/api/v4/projects/acme%2Fpack/repository/branches"
        );
    }

    #[test]
    fn status_mapping_is_typed() {
        let resource = Resource {
            kind: "project",
            id: "acme/pack",
        };
        assert!(matches!(
            map_status(401, "inspect", &resource, "", false, false),
            RepositoryError::AuthRequired { .. }
        ));
        assert!(matches!(
            map_status(403, "inspect", &resource, "", true, false),
            RepositoryError::AuthDenied { .. }
        ));
        assert!(matches!(
            map_status(404, "inspect", &resource, "", true, false),
            RepositoryError::NotFound { .. }
        ));
        assert!(matches!(
            map_status(
                400,
                "create tag",
                &resource,
                "Tag already exists",
                true,
                true
            ),
            RepositoryError::Conflict { .. }
        ));
        assert!(matches!(
            map_status(
                409,
                "create release",
                &resource,
                "already exists",
                true,
                true
            ),
            RepositoryError::Conflict { .. }
        ));
    }

    #[test]
    fn retry_after_accepts_seconds_and_dates() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, "4".parse().expect("header"));
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(4)));
        headers.insert(
            RETRY_AFTER,
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().expect("header"),
        );
        assert_eq!(parse_retry_after(&headers), Some(Duration::ZERO));
    }

    #[test]
    fn next_link_is_bounded_to_the_next_relation() {
        let mut headers = HeaderMap::new();
        headers.insert(
            LINK,
            "<https://gitlab.com/api/v4/projects?page=2>; rel=\"next\""
                .parse()
                .expect("header"),
        );
        assert_eq!(
            next_link(&headers).map(|url| url.to_string()),
            Some("https://gitlab.com/api/v4/projects?page=2".to_owned())
        );
    }

    #[test]
    fn proxy_is_validated_and_redacted() {
        let config = GitLabConfig {
            proxy: Some("http://user:secret@proxy.example:8080".to_owned()),
            ..GitLabConfig::default()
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
