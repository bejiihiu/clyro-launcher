//! Cached metadata responses with validators and expiry.

/// One cached metadata body (version manifest, version JSON, loader metadata, ...).
///
/// The key is whatever the client uses to address the document; the payload is opaque JSON.
/// `etag`/`last_modified` let the next fetch send conditional headers; `expires_at` drives
/// offline fallback and cleanup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataCacheRecord {
    /// Unique cache key (usually the full URL plus a variant suffix).
    pub cache_key: String,
    /// Source family, e.g. `mojang`, `fabric`, `forge`.
    pub source: String,
    /// Opaque JSON body.
    pub payload_json: String,
    /// HTTP `ETag`, when the server sent one.
    pub etag: Option<String>,
    /// HTTP `Last-Modified`, when the server sent one.
    pub last_modified: Option<String>,
    /// Unix seconds when the body was fetched.
    pub fetched_at: i64,
    /// Unix seconds after which the body is stale.
    pub expires_at: i64,
    /// Body size in bytes, when known.
    pub size_bytes: Option<i64>,
}
