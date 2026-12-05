//! The one HTTP client every Modrinth request goes through.
//!
//! One `reqwest` client per launcher process: connection pooling, `native-tls`,
//! gzip, a bounded redirect chain, a descriptive User-Agent and two timeouts.
//! Reads understand `ETag`/`304` and keep an in-memory validator cache. 429 and
//! 5xx are retried with exponential backoff, and a server `Retry-After` pushes
//! the next attempt further out (capped, so a broken server cannot park us).
//!
//! Retrying lives here instead of `launcher_utils::retry_async` because that
//! helper cannot change the next delay after reading a response header. The
//! backoff curve itself still comes from `backon`.

use std::collections::VecDeque;
use std::fmt;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use backon::{BackoffBuilder, ExponentialBuilder};
use governor::{DefaultDirectRateLimiter, Quota, RateLimiter};
use launcher_cache::{CacheConfig, CacheError, CacheNamespace, CachePreset, LauncherCache};
use launcher_utils::{HashAlgorithm, RetryPolicy};
use pack_core::LoaderType;
use pack_resolver::{ProjectType, SearchQuery};
use reqwest::header::{AUTHORIZATION, ETAG, HeaderMap, HeaderValue, IF_NONE_MATCH, RETRY_AFTER};
use reqwest::redirect;
use serde::de::DeserializeOwned;
use url::Url;

use crate::error::ModrinthError;
use crate::models::{Project, SearchResult, Version};

/// Production API root.
pub const DEFAULT_BASE_URL: &str = "https://api.modrinth.com/v2/";

/// User-Agent Modrinth asks for. A bare library string risks being blocked.
pub const USER_AGENT: &str = concat!(
    "ClyroLauncher/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/bejiihiu/clyro-launcher)"
);

/// Client-wide configuration.
#[derive(Clone)]
pub struct ModrinthConfig {
    /// API root. Kept as text so [`ModrinthConfig::default`] cannot fail; parsed
    /// and validated by [`ModrinthClient::new`].
    pub base_url: String,
    /// `User-Agent` sent on every request. Must identify the launcher.
    pub user_agent: String,
    /// TCP/TLS connect timeout.
    pub connect_timeout: Duration,
    /// Whole-request timeout, including the body.
    pub request_timeout: Duration,
    /// Maximum redirects before the request fails.
    pub max_redirects: usize,
    /// Refuse bodies larger than this instead of buffering them.
    pub max_body_bytes: usize,
    /// Retry budget for 429/5xx and transient transport failures.
    pub retry: RetryPolicy,
    /// Optional client-side request pacing. `None` disables the local gate.
    pub requests_per_second: Option<u32>,
    /// How many ETag entries to keep. Zero disables the cache.
    pub cache_capacity: usize,
    /// Root of the launcher cache that stores the response entries.
    ///
    /// `None` disables the cache, which is useful for short-lived clients.
    /// [`ModrinthConfig::default`] points at the shared data-root cache.
    pub cache_root: Option<PathBuf>,
    /// How long a cached body/ETag pair stays fresh. An expired entry is
    /// revalidated with a conditional GET on the next read.
    pub cache_ttl: Duration,
    /// Optional proxy URL (`http`, `https`, `socks5h` or `socks5`).
    ///
    /// A URL may carry `user:password@`; it is used for proxy authentication and
    /// never appears in `Debug`, logs or errors.
    pub proxy: Option<String>,
}

impl std::fmt::Debug for ModrinthConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModrinthConfig")
            .field("base_url", &self.base_url)
            .field("user_agent", &self.user_agent)
            .field("connect_timeout", &self.connect_timeout)
            .field("request_timeout", &self.request_timeout)
            .field("max_redirects", &self.max_redirects)
            .field("max_body_bytes", &self.max_body_bytes)
            .field("retry", &self.retry)
            .field("requests_per_second", &self.requests_per_second)
            .field("cache_capacity", &self.cache_capacity)
            .field("cache_ttl", &self.cache_ttl)
            .field("proxy", &self.proxy.as_deref().map(redact_proxy))
            .finish_non_exhaustive()
    }
}

impl Default for ModrinthConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_owned(),
            user_agent: USER_AGENT.to_owned(),
            connect_timeout: Duration::from_secs(10),
            request_timeout: Duration::from_secs(60),
            max_redirects: 5,
            max_body_bytes: 64 * 1024 * 1024,
            retry: RetryPolicy::with_max_attempts(4)
                .with_base_delay(Duration::from_millis(250))
                .with_max_delay(Duration::from_secs(10)),
            // Modrinth documents 300 requests/minute per IP. Five per second is
            // the same budget with a little headroom for bursts.
            requests_per_second: Some(5),
            cache_capacity: 256,
            cache_root: Some(CacheConfig::default().root),
            cache_ttl: Duration::from_secs(24 * 60 * 60),
            proxy: None,
        }
    }
}

/// Sort order for a search page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SearchIndex {
    /// Best text match first.
    #[default]
    Relevance,
    /// Most downloaded first.
    Downloads,
    /// Most followed first.
    Follows,
    /// Newest first.
    Newest,
    /// Recently updated first.
    Updated,
}

impl SearchIndex {
    /// Wire token.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Relevance => "relevance",
            Self::Downloads => "downloads",
            Self::Follows => "follows",
            Self::Newest => "newest",
            Self::Updated => "updated",
        }
    }
}

/// Offset/limit/sort for one search page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchPage {
    /// Results to skip.
    pub offset: usize,
    /// Results to return. Clamped to `1..=100` by the API.
    pub limit: usize,
    /// Sort order.
    pub index: SearchIndex,
}

impl Default for SearchPage {
    fn default() -> Self {
        Self {
            offset: 0,
            limit: 10,
            index: SearchIndex::Relevance,
        }
    }
}

/// Server-side filters for a project's version list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VersionFilters {
    /// Only versions for this Minecraft version.
    pub game_version: Option<String>,
    /// Only versions for this loader.
    pub loader: Option<LoaderType>,
}

/// Shared HTTP client for Modrinth.
#[derive(Clone)]
pub struct ModrinthClient {
    inner: Arc<Inner>,
}

struct Inner {
    client: reqwest::Client,
    base: Url,
    retry: RetryPolicy,
    max_body_bytes: usize,
    limiter: Option<DefaultDirectRateLimiter>,
    cache: Option<CacheNamespace>,
    cache_ttl: Duration,
    cache_capacity: usize,
    cache_order: Mutex<VecDeque<String>>,
}

impl fmt::Debug for ModrinthClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ModrinthClient")
            .field("base_url", &self.inner.base)
            .finish_non_exhaustive()
    }
}

impl ModrinthClient {
    /// Builds the client from explicit configuration.
    pub fn new(config: ModrinthConfig) -> Result<Self, ModrinthError> {
        if config.user_agent.trim().is_empty() {
            return Err(ModrinthError::InvalidRequest {
                detail: "the Modrinth User-Agent must identify the launcher".to_owned(),
            });
        }
        if config.user_agent.contains(['\r', '\n']) {
            return Err(ModrinthError::InvalidRequest {
                detail: "the Modrinth User-Agent must be a single header line".to_owned(),
            });
        }
        if config.max_body_bytes == 0 {
            return Err(ModrinthError::InvalidRequest {
                detail: "max_body_bytes must be greater than zero".to_owned(),
            });
        }

        let mut base =
            Url::parse(&config.base_url).map_err(|error| ModrinthError::InvalidRequest {
                detail: format!("invalid Modrinth base URL: {error}"),
            })?;
        if !matches!(base.scheme(), "http" | "https") {
            return Err(ModrinthError::InvalidRequest {
                detail: "the Modrinth base URL must use http or https".to_owned(),
            });
        }
        if !base.path().ends_with('/') {
            let path = format!("{}/", base.path());
            base.set_path(&path);
        }

        let limiter = match config.requests_per_second {
            Some(0) => {
                return Err(ModrinthError::InvalidRequest {
                    detail: "requests_per_second must be greater than zero or omitted".to_owned(),
                });
            }
            Some(rate) => {
                let rate = NonZeroU32::new(rate).ok_or_else(|| ModrinthError::InvalidRequest {
                    detail: "requests_per_second must be greater than zero".to_owned(),
                })?;
                Some(RateLimiter::direct(Quota::per_second(rate)))
            }
            None => None,
        };

        let mut builder = reqwest::Client::builder()
            .user_agent(&config.user_agent)
            .connect_timeout(config.connect_timeout)
            .timeout(config.request_timeout)
            .redirect(redirect::Policy::limited(config.max_redirects))
            .gzip(true);
        if let Some(proxy) = build_proxy(&config.proxy)? {
            builder = builder.proxy(proxy);
        }
        let client = builder
            .build()
            .map_err(|error| ModrinthError::InvalidRequest {
                detail: format!("could not build the Modrinth HTTP client: {error}"),
            })?;

        let cache = open_cache(config.cache_root.as_deref(), config.cache_capacity);

        Ok(Self {
            inner: Arc::new(Inner {
                client,
                base,
                retry: config.retry,
                max_body_bytes: config.max_body_bytes,
                limiter,
                cache,
                cache_ttl: config.cache_ttl,
                cache_capacity: config.cache_capacity,
                cache_order: Mutex::new(VecDeque::new()),
            }),
        })
    }

    /// Builds the client with launcher defaults.
    pub fn with_defaults() -> Result<Self, ModrinthError> {
        Self::new(ModrinthConfig::default())
    }

    /// API root actually in use.
    pub fn base_url(&self) -> &Url {
        &self.inner.base
    }

    /// Runs one search page.
    pub async fn search(
        &self,
        query: &SearchQuery,
        page: SearchPage,
    ) -> Result<SearchResult, ModrinthError> {
        let url = self.search_url(query, page)?;
        self.get_json(url, "search", "query").await
    }

    /// Fetches a project by id or slug.
    pub async fn project(&self, id_or_slug: &str) -> Result<Project, ModrinthError> {
        validate_lookup("project", id_or_slug)?;
        let url = self.endpoint(&["project", id_or_slug])?;
        self.get_json(url, "project", id_or_slug).await
    }

    /// Fetches the versions of a project, newest first.
    pub async fn project_versions(
        &self,
        id_or_slug: &str,
        filters: &VersionFilters,
    ) -> Result<Vec<Version>, ModrinthError> {
        validate_lookup("project", id_or_slug)?;
        let mut url = self.endpoint(&["project", id_or_slug, "version"])?;
        {
            let mut pairs = url.query_pairs_mut();
            if let Some(loader) = filters.loader {
                let encoded = encode_json_array(&[loader_facet(loader).to_owned()])?;
                pairs.append_pair("loaders", &encoded);
            }
            if let Some(version) = filters.game_version.as_deref() {
                let encoded = encode_json_array(&[version.to_owned()])?;
                pairs.append_pair("game_versions", &encoded);
            }
            pairs.append_pair("include_changelog", "false");
        }
        self.get_json(url, "project", id_or_slug).await
    }

    /// Fetches one version by id.
    pub async fn version(&self, version_id: &str) -> Result<Version, ModrinthError> {
        validate_lookup("version", version_id)?;
        let url = self.endpoint(&["version", version_id])?;
        self.get_json(url, "version", version_id).await
    }

    /// Finds the version that owns a file by its hash.
    pub async fn version_for_hash(
        &self,
        hash: &str,
        algorithm: HashAlgorithm,
    ) -> Result<Version, ModrinthError> {
        let algorithm = hash_algorithm_token(algorithm)?;
        validate_hash_lookup(hash, algorithm)?;
        let mut url = self.endpoint(&["version_file", hash])?;
        url.query_pairs_mut().append_pair("algorithm", algorithm);
        self.get_json(url, "version", hash).await
    }

    /// Single-file lookup with the API's default algorithm (SHA-1).
    ///
    /// Thin alias over [`Self::version_for_hash`] for callers that already have
    /// a SHA-1 digest from an imported pack.
    pub async fn version_file(&self, hash: &str) -> Result<Version, ModrinthError> {
        self.version_for_hash(hash, HashAlgorithm::Sha1).await
    }

    /// Maps many file hashes to their owning versions in one call.
    pub async fn versions_for_hashes(
        &self,
        hashes: &[String],
        algorithm: HashAlgorithm,
    ) -> Result<std::collections::BTreeMap<String, Version>, ModrinthError> {
        let algorithm = hash_algorithm_token(algorithm)?;
        if hashes.is_empty() {
            return Err(ModrinthError::InvalidRequest {
                detail: "hash lookup needs at least one hash".to_owned(),
            });
        }
        if hashes.len() > 1000 {
            return Err(ModrinthError::InvalidRequest {
                detail: "hash lookup accepts at most 1000 hashes".to_owned(),
            });
        }
        for hash in hashes {
            validate_hash_lookup(hash, algorithm)?;
        }
        let url = self.endpoint(&["version_files"])?;
        let body = serde_json::json!({ "hashes": hashes, "algorithm": algorithm });
        self.post_json(url, &body, "version", "hash lookup").await
    }

    /// Batch hash lookup under the endpoint's own name.
    ///
    /// Thin alias over [`Self::versions_for_hashes`].
    pub async fn version_files(
        &self,
        hashes: &[String],
        algorithm: HashAlgorithm,
    ) -> Result<std::collections::BTreeMap<String, Version>, ModrinthError> {
        self.versions_for_hashes(hashes, algorithm).await
    }

    /// Fetches JSON with a conditional GET and the in-memory ETag cache.
    pub(crate) async fn get_json<T>(
        &self,
        url: Url,
        kind: &'static str,
        id: &str,
    ) -> Result<T, ModrinthError>
    where
        T: DeserializeOwned,
    {
        // cachegirl resource names cannot carry a URL's slashes and colons, so
        // the stable cache key is the SHA-256 of the request URL
        let cache_key = launcher_utils::hash_reader(HashAlgorithm::Sha256, url.as_str().as_bytes())
            .unwrap_or_else(|_| url.as_str().to_owned());
        let cached = self.cache_get(&cache_key);
        let etag = cached.as_ref().map(|entry| entry.etag.clone());
        let build = || {
            let mut request = self.inner.client.get(url.clone());
            if let Some(etag) = etag.as_deref()
                && let Ok(value) = HeaderValue::from_str(etag)
            {
                request = request.header(IF_NONE_MATCH, value);
            }
            request
        };
        let fetched = self
            .execute(&url, Resource { kind, id }, true, build)
            .await?;
        let (body, fresh_etag) = match fetched {
            Fetched::Body { body, etag } => (body, etag),
            Fetched::NotModified => match cached {
                Some(entry) => (entry.body, Some(entry.etag)),
                None => {
                    return Err(ModrinthError::Api {
                        status: 304,
                        message: "server sent 304 for an uncached request".to_owned(),
                    });
                }
            },
        };

        let parsed = serde_json::from_slice(&body).map_err(|source| ModrinthError::Parse {
            url: url.to_string(),
            source,
        })?;
        if let Some(etag) = fresh_etag {
            self.cache_put(&cache_key, &etag, &body);
        } else {
            self.cache_remove(&cache_key);
        }
        Ok(parsed)
    }

    /// POSTs JSON and parses the response. Used for read-only hash lookups.
    async fn post_json<T>(
        &self,
        url: Url,
        body: &serde_json::Value,
        kind: &'static str,
        id: &str,
    ) -> Result<T, ModrinthError>
    where
        T: DeserializeOwned,
    {
        let build = || self.inner.client.post(url.clone()).json(body);
        let fetched = self
            .execute(&url, Resource { kind, id }, true, build)
            .await?;
        match fetched {
            Fetched::Body { body, .. } => {
                serde_json::from_slice(&body).map_err(|source| ModrinthError::Parse {
                    url: url.to_string(),
                    source,
                })
            }
            Fetched::NotModified => Err(ModrinthError::Api {
                status: 304,
                message: "a POST answered 304".to_owned(),
            }),
        }
    }

    /// POSTs a multipart body with an explicit `Authorization` value.
    ///
    /// `build_form` runs again on every retry, because a multipart body is
    /// consumed by the first attempt. Only 429 is retried: a 5xx after a create
    /// could mean the version already exists.
    pub(crate) async fn post_multipart<T, F>(
        &self,
        url: Url,
        kind: &'static str,
        id: &str,
        authorization: HeaderValue,
        build_form: F,
    ) -> Result<T, ModrinthError>
    where
        T: DeserializeOwned,
        F: Fn() -> reqwest::multipart::Form,
    {
        let build = || {
            self.inner
                .client
                .post(url.clone())
                .header(AUTHORIZATION, authorization.clone())
                .multipart(build_form())
        };
        let fetched = self
            .execute(&url, Resource { kind, id }, false, build)
            .await?;
        match fetched {
            Fetched::Body { body, .. } => {
                serde_json::from_slice(&body).map_err(|source| ModrinthError::Parse {
                    url: url.to_string(),
                    source,
                })
            }
            Fetched::NotModified => Err(ModrinthError::Api {
                status: 304,
                message: "a multipart POST answered 304".to_owned(),
            }),
        }
    }

    /// Builds an absolute URL below the API root.
    pub(crate) fn endpoint(&self, segments: &[&str]) -> Result<Url, ModrinthError> {
        let mut url = self.inner.base.clone();
        {
            let mut path = url
                .path_segments_mut()
                .map_err(|_| ModrinthError::InvalidRequest {
                    detail: "the Modrinth base URL cannot be appended to".to_owned(),
                })?;
            // a base ending in `/` has an empty trailing segment; drop it so
            // joins do not produce `//`
            path.pop_if_empty();
            for segment in segments {
                path.push(segment);
            }
        }
        Ok(url)
    }

    fn search_url(&self, query: &SearchQuery, page: SearchPage) -> Result<Url, ModrinthError> {
        let mut url = self.endpoint(&["search"])?;
        let facets = build_facets(query);
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("query", &query.text);
            if !facets.is_empty() {
                let encoded = serde_json::to_string(&facets).map_err(|error| {
                    ModrinthError::InvalidRequest {
                        detail: format!("could not encode search facets: {error}"),
                    }
                })?;
                pairs.append_pair("facets", &encoded);
            }
            pairs.append_pair("index", page.index.as_str());
            pairs.append_pair("offset", &page.offset.to_string());
            pairs.append_pair("limit", &page.limit.clamp(1, 100).to_string());
        }
        Ok(url)
    }

    async fn execute<F>(
        &self,
        url: &Url,
        resource: Resource<'_>,
        retry_server_errors: bool,
        mut build: F,
    ) -> Result<Fetched, ModrinthError>
    where
        F: FnMut() -> reqwest::RequestBuilder,
    {
        let attempts = self.inner.retry.attempts();
        let mut delays = backoff(&self.inner.retry);
        let mut attempt: u32 = 1;
        loop {
            self.acquire().await;
            let response = match build().send().await {
                Ok(response) => response,
                Err(source) => {
                    let retryable = is_transport_error(&source);
                    let error = ModrinthError::Network {
                        url: url.to_string(),
                        source,
                    };
                    if !retryable || attempt >= attempts {
                        return Err(error);
                    }
                    let delay = next_delay(&mut delays, &self.inner.retry, None);
                    tracing::warn!(
                        url = %url,
                        attempt,
                        delay_ms = delay.as_millis(),
                        "modrinth request failed, retrying"
                    );
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                    continue;
                }
            };

            let status = response.status().as_u16();
            match status {
                200..=299 => return self.read_body(url, response).await,
                304 => return Ok(Fetched::NotModified),
                401 => {
                    return Err(ModrinthError::AuthRequired {
                        operation: resource.operation(),
                    });
                }
                404 => {
                    return Err(ModrinthError::NotFound {
                        kind: resource.kind,
                        id: resource.id.to_owned(),
                    });
                }
                429 => {
                    let retry_after = parse_retry_after(response.headers());
                    let error = ModrinthError::RateLimited {
                        retry_after_secs: retry_after.map(|delay| delay.as_secs()),
                    };
                    if attempt >= attempts {
                        return Err(error);
                    }
                    let delay = next_delay(&mut delays, &self.inner.retry, retry_after);
                    tracing::warn!(
                        url = %url,
                        attempt,
                        delay_ms = delay.as_millis(),
                        "modrinth rate limited the request, retrying"
                    );
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                }
                status if (500..=599).contains(&status) && retry_server_errors => {
                    let retry_after = parse_retry_after(response.headers());
                    let message = read_error_body(response).await;
                    let error = ModrinthError::Api { status, message };
                    if attempt >= attempts {
                        return Err(error);
                    }
                    let delay = next_delay(&mut delays, &self.inner.retry, retry_after);
                    tracing::warn!(
                        url = %url,
                        attempt,
                        status,
                        delay_ms = delay.as_millis(),
                        "modrinth server error, retrying"
                    );
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                }
                status => {
                    let message = read_error_body(response).await;
                    return Err(ModrinthError::Api { status, message });
                }
            }
        }
    }

    async fn read_body(
        &self,
        url: &Url,
        response: reqwest::Response,
    ) -> Result<Fetched, ModrinthError> {
        if let Some(declared) = response.content_length()
            && declared > self.inner.max_body_bytes as u64
        {
            return Err(ModrinthError::BodyTooLarge {
                url: url.to_string(),
                size: declared,
                limit: self.inner.max_body_bytes,
            });
        }
        let etag = header_string(response.headers(), ETAG);
        let mut response = response;
        let mut body = Vec::new();
        loop {
            let chunk = response
                .chunk()
                .await
                .map_err(|source| ModrinthError::Network {
                    url: url.to_string(),
                    source,
                })?;
            let Some(chunk) = chunk else {
                break;
            };
            if body.len().saturating_add(chunk.len()) > self.inner.max_body_bytes {
                return Err(ModrinthError::BodyTooLarge {
                    url: url.to_string(),
                    size: (body.len() + chunk.len()) as u64,
                    limit: self.inner.max_body_bytes,
                });
            }
            body.extend_from_slice(&chunk);
        }
        Ok(Fetched::Body { body, etag })
    }

    async fn acquire(&self) {
        if let Some(limiter) = &self.inner.limiter {
            limiter.until_ready().await;
        }
    }

    fn cache_get(&self, key: &str) -> Option<CacheEntry> {
        let cache = self.inner.cache.as_ref()?;
        let handle = cache
            .cache_entry(key, Some(self.inner.cache_ttl))
            .map_err(|error| tracing::warn!(%error, "could not open the modrinth cache entry"))
            .ok()?;
        let value = handle
            .get()
            .map_err(|error| tracing::warn!(%error, "could not read the modrinth cache entry"))
            .ok()??;
        decode_entry(value)
    }

    fn cache_put(&self, key: &str, etag: &str, body: &[u8]) {
        let Some(cache) = self.inner.cache.as_ref() else {
            return;
        };
        let Some(evicted) = self.evict_for_room(key) else {
            return;
        };
        if let Some(old) = evicted {
            self.cache_remove(&old);
        }
        let Ok(handle) = cache.cache_entry(key, Some(self.inner.cache_ttl)) else {
            return;
        };
        let value = encode_entry(etag, body);
        match handle.put(value.clone()) {
            Ok(()) => {}
            Err(CacheError::Quota { .. } | CacheError::QuotaExceeded { .. }) => {
                // the namespace quota is the 256-entry bound; one sweep evicts
                // the least valuable entry, then the same put has room again
                let _ = cache.cleanup_expired();
                if let Err(error) = handle.put(value) {
                    tracing::warn!(%error, "could not store the modrinth cache entry");
                    return;
                }
            }
            Err(error) => {
                tracing::warn!(%error, "could not store the modrinth cache entry");
                return;
            }
        }
        let mut order = self.cache_order();
        if !order.iter().any(|entry| entry == key) {
            order.push_back(key.to_owned());
        }
    }

    fn cache_remove(&self, key: &str) {
        {
            let mut order = self.cache_order();
            order.retain(|entry| entry != key);
        }
        let Some(cache) = self.inner.cache.as_ref() else {
            return;
        };
        if let Ok(handle) = cache.cache_entry(key, Some(self.inner.cache_ttl))
            && let Err(error) = handle.remove()
        {
            tracing::warn!(%error, "could not remove the modrinth cache entry");
        }
    }

    /// Pop the oldest key when the client-side FIFO is full.
    ///
    /// cachegirl owns the values; this is only the stable insertion order that
    /// keeps the historical 256-entry bound deterministic.
    fn evict_for_room(&self, key: &str) -> Option<Option<String>> {
        if self.inner.cache_capacity == 0 {
            return None;
        }
        let mut order = self.cache_order();
        if order.iter().any(|entry| entry == key) || order.len() < self.inner.cache_capacity {
            return Some(None);
        }
        Some(order.pop_front())
    }

    fn cache_order(&self) -> MutexGuard<'_, VecDeque<String>> {
        match self.inner.cache_order.lock() {
            Ok(order) => order,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

/// One resource in the request log, used to build `NotFound` errors.
#[derive(Clone, Copy)]
struct Resource<'a> {
    kind: &'static str,
    id: &'a str,
}

impl Resource<'_> {
    fn operation(&self) -> String {
        format!("look up {}", self.kind)
    }
}

enum Fetched {
    Body { body: Vec<u8>, etag: Option<String> },
    NotModified,
}

#[derive(Clone)]
struct CacheEntry {
    etag: String,
    body: Vec<u8>,
}

/// Open the shared provider-http namespace, or `None` when caching is disabled.
///
/// The namespace quota is the old FIFO bound: a resource count limit equal to
/// `cache_capacity`. The cache is best-effort, so a root that cannot be opened
/// logs a warning instead of breaking every Modrinth read.
fn open_cache(root: Option<&Path>, capacity: usize) -> Option<CacheNamespace> {
    let root = root?;
    if capacity == 0 {
        return None;
    }
    let config = CacheConfig {
        root: root.to_path_buf(),
        ..CacheConfig::default()
    };
    let cache = match LauncherCache::open(config) {
        Ok(cache) => cache,
        Err(error) => {
            tracing::warn!(%error, root = %root.display(), "modrinth cache root could not be opened");
            return None;
        }
    };
    let namespace = match cache.preset(CachePreset::ProviderHttpCache) {
        Ok(namespace) => namespace,
        Err(error) => {
            tracing::warn!(%error, "modrinth provider-http namespace could not be opened");
            return None;
        }
    };
    let mut quota = namespace.quota();
    quota.max_resources = Some(u64::try_from(capacity).unwrap_or(u64::MAX));
    namespace.set_quota(quota);
    Some(namespace)
}

/// `etag\nbody` keeps the validator in the same value as the bytes it guards,
/// and an HTTP header value can never contain a newline.
fn encode_entry(etag: &str, body: &[u8]) -> Vec<u8> {
    let mut value = Vec::with_capacity(etag.len() + 1 + body.len());
    value.extend_from_slice(etag.as_bytes());
    value.push(b'\n');
    value.extend_from_slice(body);
    value
}

fn decode_entry(value: Vec<u8>) -> Option<CacheEntry> {
    let split = value.iter().position(|byte| *byte == b'\n')?;
    let etag = String::from_utf8(value[..split].to_vec()).ok()?;
    Some(CacheEntry {
        etag,
        body: value[split + 1..].to_vec(),
    })
}

fn build_facets(query: &SearchQuery) -> Vec<Vec<String>> {
    let mut facets = Vec::new();
    if let Some(project_type) = query.project_type
        && let Some(token) = project_type_facet(project_type)
    {
        facets.push(vec![format!("project_type:{token}")]);
    }
    if let Some(version) = query.game_version.as_deref() {
        facets.push(vec![format!("versions:{version}")]);
    }
    if let Some(loader) = query.loader {
        // Modrinth folds loaders into categories for search.
        facets.push(vec![format!("categories:{}", loader_facet(loader))]);
    }
    facets
}

/// Search facet token for a project type. `Other` has no documented token.
pub(crate) const fn project_type_facet(project_type: ProjectType) -> Option<&'static str> {
    match project_type {
        ProjectType::Mod => Some("mod"),
        ProjectType::ResourcePack => Some("resourcepack"),
        ProjectType::ShaderPack => Some("shader"),
        ProjectType::Datapack => Some("datapack"),
        ProjectType::Modpack => Some("modpack"),
        ProjectType::Other => None,
    }
}

/// Search/category token for a loader.
pub(crate) const fn loader_facet(loader: LoaderType) -> &'static str {
    match loader {
        LoaderType::Vanilla => "minecraft",
        LoaderType::Fabric => "fabric",
        LoaderType::Quilt => "quilt",
        LoaderType::Forge => "forge",
        LoaderType::NeoForge => "neoforge",
    }
}

fn encode_json_array(values: &[String]) -> Result<String, ModrinthError> {
    serde_json::to_string(values).map_err(|error| ModrinthError::InvalidRequest {
        detail: format!("could not encode a version filter: {error}"),
    })
}

fn hash_algorithm_token(algorithm: HashAlgorithm) -> Result<&'static str, ModrinthError> {
    match algorithm {
        HashAlgorithm::Sha1 => Ok("sha1"),
        HashAlgorithm::Sha512 => Ok("sha512"),
        other => Err(ModrinthError::InvalidRequest {
            detail: format!(
                "Modrinth hash lookup supports sha1 and sha512, not {}",
                other.as_str()
            ),
        }),
    }
}

fn validate_lookup(kind: &'static str, value: &str) -> Result<(), ModrinthError> {
    let valid = !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    if valid {
        Ok(())
    } else {
        Err(ModrinthError::InvalidRequest {
            detail: format!("`{value}` is not a valid {kind} id or slug"),
        })
    }
}

fn validate_hash_lookup(hash: &str, algorithm: &str) -> Result<(), ModrinthError> {
    let expected = match algorithm {
        "sha1" => 40,
        "sha512" => 128,
        _ => {
            return Err(ModrinthError::InvalidRequest {
                detail: "unsupported Modrinth hash algorithm".to_owned(),
            });
        }
    };
    let valid = hash.len() == expected
        && hash
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if valid {
        Ok(())
    } else {
        Err(ModrinthError::InvalidRequest {
            detail: format!("`{hash}` is not a lowercase hexadecimal {algorithm} digest"),
        })
    }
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

fn is_transport_error(error: &reqwest::Error) -> bool {
    error.is_timeout() || error.is_connect() || error.is_body()
}

fn header_string(headers: &HeaderMap, name: reqwest::header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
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

async fn read_error_body(mut response: reqwest::Response) -> String {
    // never buffer a hostile error body just to make a log line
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
    let message = String::from_utf8_lossy(&buffer).trim().to_owned();
    if message.is_empty() {
        "request failed".to_owned()
    } else {
        message
    }
}

fn build_proxy(raw: &Option<String>) -> Result<Option<reqwest::Proxy>, ModrinthError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let url = validate_proxy_url(raw)?;
    let proxy =
        reqwest::Proxy::all(url.as_str()).map_err(|error| ModrinthError::InvalidRequest {
            detail: format!(
                "could not configure the Modrinth proxy: {}",
                error.without_url()
            ),
        })?;
    Ok(Some(proxy))
}

fn validate_proxy_url(raw: &str) -> Result<Url, ModrinthError> {
    let url = Url::parse(raw).map_err(|_| ModrinthError::InvalidRequest {
        detail: "proxy URL is not a valid absolute URL".to_owned(),
    })?;
    if !matches!(url.scheme(), "http" | "https" | "socks5h" | "socks5") {
        return Err(ModrinthError::InvalidRequest {
            detail: "proxy URL must use http, https, socks5h or socks5".to_owned(),
        });
    }
    if url.host().is_none() {
        return Err(ModrinthError::InvalidRequest {
            detail: "proxy URL must name a host".to_owned(),
        });
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(ModrinthError::InvalidRequest {
            detail: "proxy URL must not contain a query or fragment".to_owned(),
        });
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
    fn facets_are_and_of_or_groups() {
        let query = SearchQuery {
            text: "sodium".into(),
            game_version: Some("1.21.1".into()),
            loader: Some(LoaderType::Fabric),
            project_type: Some(ProjectType::Mod),
            limit: 20,
        };
        assert_eq!(
            build_facets(&query),
            vec![
                vec!["project_type:mod".to_owned()],
                vec!["versions:1.21.1".to_owned()],
                vec!["categories:fabric".to_owned()],
            ]
        );
    }

    #[test]
    fn other_project_type_has_no_facet() {
        let query = SearchQuery {
            text: "x".into(),
            game_version: None,
            loader: None,
            project_type: Some(ProjectType::Other),
            limit: 10,
        };
        assert!(build_facets(&query).is_empty());
    }

    #[test]
    fn hash_algorithms_are_limited_to_published_ones() {
        assert_eq!(
            hash_algorithm_token(HashAlgorithm::Sha1).expect("sha1"),
            "sha1"
        );
        assert_eq!(
            hash_algorithm_token(HashAlgorithm::Sha512).expect("sha512"),
            "sha512"
        );
        assert!(hash_algorithm_token(HashAlgorithm::Sha256).is_err());
    }

    #[test]
    fn lookup_gate_rejects_path_characters() {
        assert!(validate_lookup("project", "sodium").is_ok());
        assert!(validate_lookup("project", "AABBCCDD").is_ok());
        assert!(validate_lookup("project", "../etc/passwd").is_err());
        assert!(validate_lookup("project", "a/b").is_err());
        assert!(validate_lookup("project", "").is_err());
    }

    #[test]
    fn retry_after_accepts_seconds_and_http_dates() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, "7".parse().expect("header"));
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(7)));
        headers.insert(
            RETRY_AFTER,
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().expect("header"),
        );
        assert_eq!(parse_retry_after(&headers), Some(Duration::ZERO));
    }

    #[test]
    fn cache_entry_codec_roundtrips_etag_and_body() {
        let value = encode_entry("\"v1\"", br#"{"id":"AABB"}"#);
        let entry = decode_entry(value).expect("entry");
        assert_eq!(entry.etag, "\"v1\"");
        assert_eq!(entry.body, br#"{"id":"AABB"}"#);
        assert!(decode_entry(b"no-newline".to_vec()).is_none());
    }

    #[test]
    fn zero_capacity_disables_the_cache() {
        assert!(open_cache(Some(Path::new("unused")), 0).is_none());
        assert!(open_cache(None, 256).is_none());
    }

    #[test]
    fn proxy_is_validated_and_redacted() {
        let config = ModrinthConfig {
            proxy: Some("http://user:secret@proxy.example:8080".to_owned()),
            ..ModrinthConfig::default()
        };
        let rendered = format!("{config:?}");
        assert!(!rendered.contains("secret"));
        assert!(rendered.contains("http://proxy.example:8080"));

        let error = ModrinthClient::new(ModrinthConfig {
            proxy: Some("ftp://proxy.example".to_owned()),
            ..ModrinthConfig::default()
        })
        .expect_err("ftp proxy must be rejected");
        assert!(matches!(error, ModrinthError::InvalidRequest { .. }));

        ModrinthClient::new(ModrinthConfig {
            proxy: Some("socks5h://127.0.0.1:1080".to_owned()),
            ..ModrinthConfig::default()
        })
        .expect("socks5h proxy is supported");
    }
}
