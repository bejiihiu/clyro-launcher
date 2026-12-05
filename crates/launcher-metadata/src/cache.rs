//! Persistent metadata cache on top of `launcher-db`.
//!
//! Every document is keyed by `<source>|<url>` and stored with its ETag, Last-Modified and an
//! expiry. A fresh row answers without touching the network; a stale row is revalidated with a
//! conditional GET; when the network fails, the stale body is served with a warning instead of
//! breaking the launcher. Writes go through one SQLite statement, which is atomic, so a crash
//! cannot leave half a document.

use std::time::Duration;

use launcher_db::{Database, MetadataCacheRecord};
use launcher_utils::now_unix;
use url::Url;

use crate::error::{MetadataError, Result};

/// A cached document plus the validators needed to revalidate it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedDocument {
    /// Raw JSON body.
    pub body: String,
    /// HTTP `ETag` from the last successful fetch.
    pub etag: Option<String>,
    /// HTTP `Last-Modified` from the last successful fetch.
    pub last_modified: Option<String>,
    /// Unix seconds when the body was fetched.
    pub fetched_at: i64,
    /// Unix seconds after which the body is stale.
    pub expires_at: i64,
}

/// Read/write facade over the `metadata_cache` table.
#[derive(Debug, Clone)]
pub struct MetadataCache {
    db: Database,
    source: String,
    default_ttl: Duration,
}

impl MetadataCache {
    /// Bind the cache to one source family (`mojang`, `fabric`, ...).
    pub fn new(db: Database, source: impl Into<String>, default_ttl: Duration) -> Self {
        Self {
            db,
            source: source.into(),
            default_ttl,
        }
    }

    /// Default freshness when the server sends no `Cache-Control`.
    pub const fn default_ttl(&self) -> Duration {
        self.default_ttl
    }

    /// Namespaced key for a URL. The source prefix keeps two providers from colliding if they
    /// ever serve the same URL path.
    pub fn key_for(&self, url: &Url) -> String {
        format!("{}|{}", self.source, url.as_str())
    }

    /// Read a row only if it has not expired yet.
    pub async fn get_fresh(&self, key: &str) -> Result<Option<CachedDocument>> {
        let now = now_unix();
        let record = self
            .db
            .metadata_cache()
            .get_fresh(key, now)
            .await
            .map_err(cache_error)?;
        Ok(record.map(into_document))
    }

    /// Read a row regardless of expiry. Used for conditional revalidation and offline fallback.
    pub async fn get(&self, key: &str) -> Result<Option<CachedDocument>> {
        let record = self
            .db
            .metadata_cache()
            .get(key)
            .await
            .map_err(cache_error)?;
        Ok(record.map(into_document))
    }

    /// Insert or replace a document.
    pub async fn store(
        &self,
        key: &str,
        body: &str,
        etag: Option<String>,
        last_modified: Option<String>,
        ttl: Duration,
    ) -> Result<()> {
        let now = now_unix();
        let record = MetadataCacheRecord {
            cache_key: key.to_owned(),
            source: self.source.clone(),
            payload_json: body.to_owned(),
            etag,
            last_modified,
            fetched_at: now,
            expires_at: now.saturating_add(ttl_seconds(ttl)),
            size_bytes: i64::try_from(body.len()).ok(),
        };
        self.db
            .metadata_cache()
            .put(&record)
            .await
            .map_err(cache_error)
    }

    /// Refresh a 304 response without rewriting the body.
    pub async fn refresh(&self, key: &str, document: &CachedDocument, ttl: Duration) -> Result<()> {
        self.store(
            key,
            &document.body,
            document.etag.clone(),
            document.last_modified.clone(),
            ttl,
        )
        .await
    }

    /// Delete one cached document. Used when a cached body no longer parses.
    pub async fn delete(&self, key: &str) -> Result<bool> {
        self.db
            .metadata_cache()
            .delete(key)
            .await
            .map_err(cache_error)
    }

    /// Number of cached documents, for diagnostics.
    pub async fn count(&self) -> Result<i64> {
        self.db.metadata_cache().count().await.map_err(cache_error)
    }
}

impl CachedDocument {
    /// Whether the body is still inside its freshness window.
    pub fn is_fresh(&self, now: i64) -> bool {
        self.expires_at > now
    }
}

fn ttl_seconds(ttl: Duration) -> i64 {
    let seconds = ttl.as_secs();
    i64::try_from(seconds).unwrap_or(i64::MAX)
}

fn cache_error(source: launcher_db::DbError) -> MetadataError {
    MetadataError::Cache { source }
}

fn into_document(record: MetadataCacheRecord) -> CachedDocument {
    CachedDocument {
        body: record.payload_json,
        etag: record.etag,
        last_modified: record.last_modified,
        fetched_at: record.fetched_at,
        expires_at: record.expires_at,
    }
}
