//! Mojang metadata client and models.
//!
//! [`MojangMetadata`] is the only thing callers need: it fetches the version manifest, per-version
//! JSON and asset indexes through one HTTP client and one cache, and returns pure parsed models.
//! Parsers are exposed separately for loader code that already has a document in hand.

pub mod assets;
pub mod manifest;
pub mod rules;
pub mod version;

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use launcher_db::Database;
use url::Url;

use crate::cache::MetadataCache;
use crate::error::{MetadataError, Result, parse_url, schema};
use crate::http::{FetchResult, HttpConfig, MetadataHttp, Validators};
use crate::id::VersionId;
use crate::source::MetadataSource;

/// Default manifest URL. v2 is the one that carries per-version SHA-1 and compliance level.
pub const DEFAULT_MANIFEST_URL: &str =
    "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";

/// Cache source family written to the `metadata_cache.source` column.
pub const SOURCE_NAME: &str = "mojang";

/// Startup configuration for [`MojangMetadata`].
#[derive(Debug, Clone)]
pub struct MojangConfig {
    /// Manifest URL. Tests point this at a local server; production leaves the default.
    pub manifest_url: String,
    /// Freshness when the server sends no `Cache-Control`.
    pub cache_ttl: Duration,
    /// Start in offline mode (cache only, never the network).
    pub offline: bool,
    /// Shared HTTP configuration.
    pub http: HttpConfig,
}

impl Default for MojangConfig {
    fn default() -> Self {
        Self {
            manifest_url: DEFAULT_MANIFEST_URL.to_owned(),
            cache_ttl: Duration::from_secs(300),
            offline: false,
            http: HttpConfig::default(),
        }
    }
}

/// Mojang metadata facade.
#[derive(Debug)]
pub struct MojangMetadata {
    http: MetadataHttp,
    cache: MetadataCache,
    manifest_url: Url,
    cache_ttl: Duration,
    offline: AtomicBool,
}

impl MojangMetadata {
    /// Build the client. The database is cheap to clone and is shared with the rest of the app.
    pub fn new(db: Database, config: MojangConfig) -> Result<Self> {
        let manifest_url = parse_url(&config.manifest_url)?;
        Ok(Self {
            http: MetadataHttp::new(config.http)?,
            cache: MetadataCache::new(db, SOURCE_NAME, config.cache_ttl),
            manifest_url,
            cache_ttl: config.cache_ttl,
            offline: AtomicBool::new(config.offline),
        })
    }

    /// The manifest URL this client uses.
    pub fn manifest_url(&self) -> &Url {
        &self.manifest_url
    }

    /// Whether offline mode is on.
    pub fn offline(&self) -> bool {
        self.offline.load(Ordering::Relaxed)
    }

    /// Switch offline mode at runtime. Offline reads only the cache; a miss is an error.
    pub fn set_offline(&self, offline: bool) {
        self.offline.store(offline, Ordering::Relaxed);
    }

    /// Fetch the version manifest.
    pub async fn manifest(&self) -> Result<manifest::VersionManifest> {
        self.fetch_parsed(&self.manifest_url, manifest::VersionManifest::parse)
            .await
    }

    /// Fetch and parse one version by its opaque id.
    ///
    /// The URL comes from the manifest entry, never from string formatting, because old versions
    /// point at different hosts.
    pub async fn version(&self, id: &VersionId) -> Result<version::VersionJson> {
        let manifest = self.manifest().await?;
        let entry = manifest
            .find(id)
            .ok_or_else(|| MetadataError::UnknownVersion {
                id: id.as_str().to_owned(),
            })?;
        let url = entry.parsed_url()?;
        self.fetch_parsed(&url, version::VersionJson::parse).await
    }

    /// Fetch an asset index by the reference embedded in a version JSON.
    ///
    /// The index id alone is not enough: Mojang's index URL is not derivable, so the caller must
    /// pass the reference (or use [`Self::asset_index_for_version`]).
    pub async fn asset_index(&self, index: &version::AssetIndexRef) -> Result<assets::AssetIndex> {
        let url = index.parsed_url()?;
        self.fetch_parsed(&url, assets::AssetIndex::parse).await
    }

    /// Fetch the asset index used by a version.
    pub async fn asset_index_for_version(&self, id: &VersionId) -> Result<assets::AssetIndex> {
        let version = self.version(id).await?;
        let index = version
            .asset_index
            .ok_or_else(|| schema("version json", format!("version `{id}` has no assetIndex")))?;
        self.asset_index(&index).await
    }

    /// Compact manifest rows.
    pub async fn summaries(&self) -> Result<Vec<manifest::VersionSummary>> {
        Ok(self.manifest().await?.summaries())
    }

    async fn fetch_parsed<T>(&self, url: &Url, parse: fn(&str) -> Result<T>) -> Result<T> {
        let key = self.cache.key_for(url);
        let body = self.fetch_document(url).await?;
        match parse(&body) {
            Ok(value) => Ok(value),
            Err(error) => {
                // a cached document that no longer parses must not keep answering for the whole TTL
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
                .map(|document| document.body)
                .ok_or_else(|| MetadataError::Offline {
                    url: url.to_string(),
                });
        }

        let validators = cached
            .as_ref()
            .map(|document| Validators {
                etag: document.etag.clone(),
                last_modified: document.last_modified.clone(),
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
                let etag = not_modified.etag.or(entry.etag.clone());
                let last_modified = not_modified.last_modified.or(entry.last_modified.clone());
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
        hint.unwrap_or(self.cache_ttl)
    }
}

#[async_trait::async_trait]
impl MetadataSource for MojangMetadata {
    async fn manifest(&self) -> Result<manifest::VersionManifest> {
        MojangMetadata::manifest(self).await
    }

    async fn version(&self, id: &VersionId) -> Result<version::VersionJson> {
        MojangMetadata::version(self, id).await
    }

    async fn asset_index(&self, index: &version::AssetIndexRef) -> Result<assets::AssetIndex> {
        MojangMetadata::asset_index(self, index).await
    }
}
