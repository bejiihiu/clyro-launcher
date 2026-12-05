//! One typed error for every metadata operation.
//!
//! Callers should be able to tell "the network is down" from "this id does not exist" from
//! "the server sent garbage" without parsing strings. The variants keep the URL or document
//! name that failed so a log line is actionable, and never carry credentials — metadata URLs
//! are public.

use launcher_db::DbError;
use thiserror::Error;

/// Result alias used throughout the crate.
pub type Result<T> = std::result::Result<T, MetadataError>;

/// Something failed while talking to a metadata source.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum MetadataError {
    /// The HTTP client could not be constructed.
    #[error("failed to build the HTTP client: {source}")]
    Client {
        /// Underlying reqwest error.
        #[source]
        source: reqwest::Error,
    },

    /// The configured proxy URL was rejected.
    #[error("invalid proxy URL: {reason}")]
    InvalidProxy {
        /// Why it was rejected.
        reason: String,
    },

    /// A URL from the network or configuration was not a URL.
    #[error("invalid URL `{value}`: {source}")]
    InvalidUrl {
        /// The offending value.
        value: String,
        /// Parser error.
        #[source]
        source: url::ParseError,
    },

    /// The request never produced an HTTP response.
    #[error("network error for {url}: {source}")]
    Network {
        /// Requested URL.
        url: String,
        /// Transport error.
        #[source]
        source: reqwest::Error,
    },

    /// The server answered with a non-success status we do not retry.
    #[error("HTTP {status} for {url}")]
    HttpStatus {
        /// Requested URL.
        url: String,
        /// Numeric status code.
        status: u16,
    },

    /// The resource does not exist, or the version id is not in the manifest.
    #[error("not found: {url}")]
    NotFound {
        /// Requested URL.
        url: String,
    },

    /// The retry budget ran out while the server kept asking us to slow down.
    #[error("rate limited by {url}")]
    RateLimited {
        /// Requested URL.
        url: String,
        /// Last `Retry-After` value the server sent, if any.
        retry_after: Option<std::time::Duration>,
    },

    /// The body exceeded the configured ceiling, so we refused to buffer it.
    #[error("response from {url} is {size} bytes, over the {limit} byte limit")]
    BodyTooLarge {
        /// Requested URL.
        url: String,
        /// Actual body size.
        size: usize,
        /// Configured maximum.
        limit: usize,
    },

    /// A JSON document was not valid UTF-8.
    #[error("response body from {url} is not valid UTF-8")]
    BodyNotUtf8 {
        /// Requested URL.
        url: String,
    },

    /// The document was not valid JSON for its model.
    #[error("failed to parse {document}: {source}")]
    Parse {
        /// Which document we were reading.
        document: &'static str,
        /// serde error with line/column context.
        #[source]
        source: serde_json::Error,
    },

    /// The document parsed but did not mean anything usable.
    #[error("invalid {document}: {message}")]
    Schema {
        /// Which document we were reading.
        document: &'static str,
        /// What is wrong with it.
        message: String,
    },

    /// A version id was empty or contained something that is not an id.
    #[error("invalid version id `{value}`: {reason}")]
    InvalidVersionId {
        /// The offending value.
        value: String,
        /// Why it was rejected.
        reason: &'static str,
    },

    /// The requested version is not listed by the manifest.
    #[error("unknown Minecraft version `{id}`")]
    UnknownVersion {
        /// Requested id, verbatim.
        id: String,
    },

    /// The loader provider does not list the requested game version.
    #[error("loader `{loader}` has no metadata for Minecraft `{game}`")]
    UnknownGameVersion {
        /// Loader family (`fabric`, `quilt`).
        loader: &'static str,
        /// Requested game id, verbatim.
        game: String,
    },

    /// The provider does not implement the requested metadata operation.
    #[error("{operation} is not supported by this metadata source")]
    Unsupported {
        /// Operation name.
        operation: &'static str,
    },

    /// The logical asset name is not in the index.
    #[error("asset `{logical}` is not in the index")]
    UnknownAsset {
        /// Logical path that was requested.
        logical: String,
    },

    /// An asset path in an index could not be turned into a safe relative path.
    #[error("invalid asset path `{path}`: {source}")]
    AssetPath {
        /// Logical path from the index.
        path: String,
        /// Why the shared path gate rejected it.
        #[source]
        source: launcher_utils::UtilsError,
    },

    /// An asset hash was not a SHA-1 digest.
    #[error("invalid asset hash `{hash}`")]
    InvalidAssetHash {
        /// The offending value.
        hash: String,
    },

    /// An asset index id was not a single safe directory name.
    #[error("invalid asset index id `{id}`")]
    InvalidIndexId {
        /// The offending value.
        id: String,
    },

    /// The cache database failed.
    #[error("metadata cache error: {source}")]
    Cache {
        /// Database error.
        #[source]
        source: DbError,
    },

    /// A zip/jar could not be read as an archive.
    #[error("failed to read {document} archive: {source}")]
    Zip {
        /// Which archive we were reading.
        document: &'static str,
        /// Zip layer error.
        #[source]
        source: zip::result::ZipError,
    },

    /// An archive or path inside it violated a safety rule.
    #[error("invalid {document} archive: {message}")]
    Archive {
        /// Which archive we were reading.
        document: &'static str,
        /// What failed validation.
        message: String,
    },

    /// Offline mode was requested and the cache has nothing for this URL.
    #[error("offline and no cached copy of {url}")]
    Offline {
        /// Requested URL.
        url: String,
    },
}

impl MetadataError {
    /// Whether retrying the same request later has a real chance of working.
    ///
    /// Only transport failures, 429 and 5xx qualify. A 404, a bad document or a schema
    /// violation is not going to fix itself, and stale-cache fallback must not hide it.
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Network { .. } | Self::RateLimited { .. } => true,
            Self::HttpStatus { status, .. } => *status >= 500,
            _ => false,
        }
    }
}

/// Deserialize a document and turn serde's message into our parse variant.
pub(crate) fn parse_json<T>(document: &'static str, body: &str) -> Result<T>
where
    T: serde::de::DeserializeOwned,
{
    serde_json::from_str(body).map_err(|source| MetadataError::Parse { document, source })
}

/// Build a schema error for a document that parsed but is unusable.
pub(crate) fn schema(document: &'static str, message: impl Into<String>) -> MetadataError {
    MetadataError::Schema {
        document,
        message: message.into(),
    }
}

/// Parse an externally supplied URL with context.
pub(crate) fn parse_url(value: &str) -> Result<url::Url> {
    url::Url::parse(value).map_err(|source| MetadataError::InvalidUrl {
        value: value.to_owned(),
        source,
    })
}
