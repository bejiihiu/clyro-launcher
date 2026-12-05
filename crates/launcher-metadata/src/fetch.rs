//! Cached document fetching shared by the loader metadata clients.
//!
//! Fabric and Quilt differ in base URL, freshness and document shapes, not in how a document is
//! fetched. This is the same policy the Mojang client uses: a fresh row answers without a
//! request, a stale row is revalidated with a conditional GET, a transient failure serves the
//! stale body, and offline mode never touches the network.
//!
//! The source name is part of the cache key (`fabric|https://...`), so the two providers cannot
//! collide even if they ever serve the same path.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use launcher_db::Database;
use url::Url;

use crate::cache::MetadataCache;
use crate::error::{MetadataError, Result, parse_url, schema};
use crate::http::{FetchResult, HttpConfig, MetadataHttp, Validators};

/// Validate a provider base URL. It must be an absolute http(s) URL that can be joined.
pub(crate) fn api_base(value: &str, document: &'static str) -> Result<Url> {
    let url = parse_url(value)?;
    if url.cannot_be_a_base() {
        return Err(schema(
            document,
            format!("base URL `{value}` cannot be used as a base"),
        ));
    }
    if !matches!(url.scheme(), "http" | "https") {
        return Err(schema(
            document,
            format!("base URL `{value}` is not http(s)"),
        ));
    }
    Ok(url)
}

/// Build an endpoint from path segments, percent-encoding each segment.
///
/// `path_segments_mut().push` is what keeps `1.14 Pre-Release 5` a valid path instead of letting
/// a raw game id break the URL.
pub(crate) fn endpoint(base: &Url, segments: &[&str], document: &'static str) -> Result<Url> {
    let mut url = base.clone();
    {
        let mut path = url
            .path_segments_mut()
            .map_err(|_| schema(document, "base URL cannot be used as a base"))?;
        path.clear();
        for segment in segments {
            path.push(segment);
        }
    }
    Ok(url)
}

/// One cached document fetcher bound to a source family and a default TTL.
#[derive(Debug)]
pub(crate) struct DocumentFetcher {
    http: MetadataHttp,
    cache: MetadataCache,
    default_ttl: Duration,
    offline: AtomicBool,
}

impl DocumentFetcher {
    /// Build the fetcher. `source` is the cache namespace (`fabric`, `quilt`).
    pub(crate) fn new(
        db: Database,
        source: &'static str,
        default_ttl: Duration,
        http: HttpConfig,
        offline: bool,
    ) -> Result<Self> {
        Ok(Self {
            http: MetadataHttp::new(http)?,
            cache: MetadataCache::new(db, source, default_ttl),
            default_ttl,
            offline: AtomicBool::new(offline),
        })
    }

    /// Whether offline mode is on.
    pub(crate) fn offline(&self) -> bool {
        self.offline.load(Ordering::Relaxed)
    }

    /// Switch offline mode at runtime.
    pub(crate) fn set_offline(&self, offline: bool) {
        self.offline.store(offline, Ordering::Relaxed);
    }

    /// Fetch and parse a document, dropping a cached body that no longer parses.
    pub(crate) async fn fetch_parsed<T>(
        &self,
        url: &Url,
        parse: fn(&str) -> Result<T>,
    ) -> Result<T> {
        let key = self.cache.key_for(url);
        let body = self.fetch_document(url).await?;
        match parse(&body) {
            Ok(value) => Ok(value),
            Err(error) => {
                // a cached document that stopped parsing must not keep answering for the TTL
                if let Err(cache_error) = self.cache.delete(&key).await {
                    tracing::warn!(
                        url = %url,
                        error = %cache_error,
                        "failed to drop an unparsable cached document"
                    );
                }
                Err(error)
            }
        }
    }

    async fn fetch_document(&self, url: &Url) -> Result<String> {
        let key = self.cache.key_for(url);

        if !self.offline()
            && let Some(fresh) = self.cache.get_fresh(&key).await?
        {
            return Ok(fresh.body);
        }

        let cached = self.cache.get(&key).await?;

        if self.offline() {
            return cached
                .map(|entry| entry.body)
                .ok_or_else(|| MetadataError::Offline {
                    url: url.to_string(),
                });
        }

        let validators = cached
            .as_ref()
            .map(|entry| Validators {
                etag: entry.etag.clone(),
                last_modified: entry.last_modified.clone(),
            })
            .filter(|validators| !validators.is_empty());

        match self.http.get(url, validators.as_ref()).await {
            Ok(FetchResult::Body(body)) => {
                let ttl = self.effective_ttl(body.max_age);
                self.cache
                    .store(&key, &body.body, body.etag, body.last_modified, ttl)
                    .await?;
                Ok(body.body)
            }
            Ok(FetchResult::NotModified(not_modified)) => {
                let Some(entry) = cached else {
                    tracing::warn!(
                        url = %url,
                        "server returned 304 without a cached body, refetching unconditionally"
                    );
                    return self.fetch_unconditional(url, &key).await;
                };
                let ttl = self.effective_ttl(not_modified.max_age);
                let etag = not_modified.etag.or(entry.etag);
                let last_modified = not_modified.last_modified.or(entry.last_modified);
                self.cache
                    .store(&key, &entry.body, etag, last_modified, ttl)
                    .await?;
                Ok(entry.body)
            }
            Err(error) if error.is_transient() => {
                if let Some(entry) = cached {
                    tracing::warn!(
                        url = %url,
                        error = %error,
                        "metadata request failed, serving the stale cached copy"
                    );
                    Ok(entry.body)
                } else {
                    Err(error)
                }
            }
            Err(error) => Err(error),
        }
    }

    async fn fetch_unconditional(&self, url: &Url, key: &str) -> Result<String> {
        match self.http.get(url, None).await? {
            FetchResult::Body(body) => {
                let ttl = self.effective_ttl(body.max_age);
                self.cache
                    .store(key, &body.body, body.etag, body.last_modified, ttl)
                    .await?;
                Ok(body.body)
            }
            FetchResult::NotModified(_) => Err(MetadataError::HttpStatus {
                url: url.to_string(),
                status: 304,
            }),
        }
    }

    fn effective_ttl(&self, hint: Option<Duration>) -> Duration {
        hint.unwrap_or(self.default_ttl)
    }
}
