//! Repository for the metadata response cache.

use rusqlite::{Row, params};

use crate::Database;
use crate::DbError;
use crate::model::MetadataCacheRecord;
use crate::repo::{query_all, query_optional, row};

impl Database {
    /// Repository for cached metadata bodies.
    pub fn metadata_cache(&self) -> MetadataCache<'_> {
        MetadataCache::new(self)
    }
}

/// Get/put/expire operations for `metadata_cache`.
pub struct MetadataCache<'a> {
    db: &'a Database,
}

impl<'a> MetadataCache<'a> {
    pub(crate) fn new(db: &'a Database) -> Self {
        Self { db }
    }

    /// Inserts or replaces a cached body by key.
    pub async fn put(&self, record: &MetadataCacheRecord) -> Result<(), DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO metadata_cache (cache_key, source, payload_json, etag, last_modified, fetched_at, expires_at, size_bytes) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT (cache_key) DO UPDATE SET
                        source = excluded.source,
                        payload_json = excluded.payload_json,
                        etag = excluded.etag,
                        last_modified = excluded.last_modified,
                        fetched_at = excluded.fetched_at,
                        expires_at = excluded.expires_at,
                        size_bytes = excluded.size_bytes",
                    params![
                        record.cache_key,
                        record.source,
                        record.payload_json,
                        record.etag,
                        record.last_modified,
                        record.fetched_at,
                        record.expires_at,
                        record.size_bytes,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// Fetches a body regardless of expiry (offline fallback).
    pub async fn get(&self, cache_key: &str) -> Result<Option<MetadataCacheRecord>, DbError> {
        let cache_key = cache_key.to_owned();
        self.db
            .call(move |conn| {
                query_optional(
                    conn,
                    "SELECT cache_key, source, payload_json, etag, last_modified, fetched_at, expires_at, size_bytes FROM metadata_cache WHERE cache_key = ?1",
                    params![cache_key],
                    map_cache,
                )
            })
            .await
    }

    /// Fetches a body only when it has not expired yet.
    pub async fn get_fresh(
        &self,
        cache_key: &str,
        now: i64,
    ) -> Result<Option<MetadataCacheRecord>, DbError> {
        let cache_key = cache_key.to_owned();
        self.db
            .call(move |conn| {
                query_optional(
                    conn,
                    "SELECT cache_key, source, payload_json, etag, last_modified, fetched_at, expires_at, size_bytes FROM metadata_cache WHERE cache_key = ?1 AND expires_at > ?2",
                    params![cache_key, now],
                    map_cache,
                )
            })
            .await
    }

    /// Lists expired bodies, oldest first.
    pub async fn list_expired(
        &self,
        now: i64,
        limit: i64,
    ) -> Result<Vec<MetadataCacheRecord>, DbError> {
        self.db
            .call(move |conn| {
                query_all(
                    conn,
                    "SELECT cache_key, source, payload_json, etag, last_modified, fetched_at, expires_at, size_bytes FROM metadata_cache WHERE expires_at <= ?1 ORDER BY expires_at LIMIT ?2",
                    params![now, limit],
                    map_cache,
                )
            })
            .await
    }

    /// Deletes one entry.
    pub async fn delete(&self, cache_key: &str) -> Result<bool, DbError> {
        let cache_key = cache_key.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "DELETE FROM metadata_cache WHERE cache_key = ?1",
                    params![cache_key],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Deletes every expired body and returns how many rows went away.
    pub async fn purge_expired(&self, now: i64) -> Result<usize, DbError> {
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "DELETE FROM metadata_cache WHERE expires_at <= ?1",
                    params![now],
                )?;
                Ok(changed)
            })
            .await
    }

    /// Number of cached bodies.
    pub async fn count(&self) -> Result<i64, DbError> {
        self.db
            .call(|conn| {
                Ok(conn.query_row("SELECT COUNT(*) FROM metadata_cache", [], |row| row.get(0))?)
            })
            .await
    }
}

fn map_cache(row: &Row<'_>) -> Result<MetadataCacheRecord, DbError> {
    Ok(MetadataCacheRecord {
        cache_key: row::text(row, 0)?,
        source: row::text(row, 1)?,
        payload_json: row::text(row, 2)?,
        etag: row::opt_text(row, 3)?,
        last_modified: row::opt_text(row, 4)?,
        fetched_at: row::int(row, 5)?,
        expires_at: row::int(row, 6)?,
        size_bytes: row::opt_int(row, 7)?,
    })
}
