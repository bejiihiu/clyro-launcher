//! Typed failures for the launcher cache facade.
//!
//! `cachegirl` has a precise error taxonomy, but it does not know which launcher
//! operation failed or which namespace was involved. [`CacheError`] keeps the
//! original error as a `source` and adds that context, so callers and logs can
//! say "install staging temp dir failed" instead of "backend rejected".

use std::path::PathBuf;

use thiserror::Error;

/// Result alias used by every public cache operation.
pub type CacheResult<T> = Result<T, CacheError>;

/// A launcher cache failure with operation and namespace context.
#[derive(Debug, Error)]
pub enum CacheError {
    /// The configuration is invalid or the cache root cannot be prepared.
    #[error("cache configuration is invalid: {message}")]
    Config {
        /// Human-readable explanation of what is wrong.
        message: String,
    },

    /// The manager could not be opened at the configured root.
    #[error("cache at `{root}` could not be opened: {source}")]
    Open {
        /// Configured cache root.
        root: PathBuf,
        /// Underlying `cachegirl` failure.
        #[source]
        source: cachegirl::Error,
    },

    /// A resource operation failed inside `cachegirl`.
    #[error("cache {operation} failed in namespace `{namespace}`: {source}")]
    Resource {
        /// Short operation name, e.g. `create temp file`.
        operation: &'static str,
        /// Namespace the operation ran in.
        namespace: String,
        /// Underlying `cachegirl` failure.
        #[source]
        source: cachegirl::Error,
    },

    /// A quota rejected the operation.
    #[error("cache quota rejected {operation} in namespace `{namespace}`: {source}")]
    Quota {
        /// Short operation name, e.g. `cache entry put`.
        operation: &'static str,
        /// Namespace whose quota was hit.
        namespace: String,
        /// Underlying `cachegirl` failure.
        #[source]
        source: cachegirl::Error,
    },

    /// A known-size allocation would exceed the namespace or total byte quota.
    #[error(
        "cache namespace `{namespace}` would exceed its byte quota: limit {limit}, requested {requested}"
    )]
    QuotaExceeded {
        /// Namespace that would be over its limit.
        namespace: String,
        /// Byte limit that was hit.
        limit: u64,
        /// Projected usage after the allocation.
        requested: u64,
    },

    /// A cleanup pass failed.
    #[error("cache cleanup failed: {source}")]
    Cleanup {
        /// Underlying `cachegirl` failure.
        #[source]
        source: cachegirl::Error,
    },

    /// Crash recovery failed.
    #[error("cache recovery failed: {source}")]
    Recovery {
        /// Underlying `cachegirl` failure.
        #[source]
        source: cachegirl::Error,
    },

    /// A statistics snapshot could not be produced.
    #[error("cache statistics could not be read: {source}")]
    Statistics {
        /// Underlying `cachegirl` failure.
        #[source]
        source: cachegirl::Error,
    },

    /// The manager has already been shut down.
    #[error("cache manager has been shut down")]
    Closed,

    /// A lease could not be acquired on a resource.
    #[error("cache resource could not be leased: {source}")]
    Lease {
        /// Underlying `cachegirl` concurrency failure.
        #[source]
        source: cachegirl::ConcurrencyError,
    },

    /// The handle has no live entry to lease or remove yet.
    #[error("cache entry `{key}` is not present in namespace `{namespace}`")]
    NotPresent {
        /// Namespace of the entry.
        namespace: String,
        /// Cache key.
        key: String,
    },

    /// A resource path resolved outside the configured cache root.
    #[error("cache resource `{path}` escaped the cache root `{root}`")]
    Escape {
        /// Offending path.
        path: PathBuf,
        /// Canonical cache root.
        root: PathBuf,
    },

    /// A filesystem operation outside `cachegirl` failed.
    #[error("cache i/o error: {source}")]
    Io {
        /// Underlying I/O failure.
        #[source]
        source: std::io::Error,
    },
}

impl From<std::io::Error> for CacheError {
    fn from(source: std::io::Error) -> Self {
        Self::Io { source }
    }
}

impl CacheError {
    /// Build a configuration error from any displayable message.
    pub(crate) fn config(message: impl Into<String>) -> Self {
        Self::Config {
            message: message.into(),
        }
    }

    /// Map a `cachegirl` failure to a resource or quota error.
    ///
    /// A closed manager becomes [`CacheError::Closed`] so callers can stop
    /// retrying immediately after shutdown.
    pub(crate) fn operation(
        operation: &'static str,
        namespace: &str,
        source: cachegirl::Error,
    ) -> Self {
        if matches!(&source, cachegirl::Error::Quota(_)) {
            return Self::Quota {
                operation,
                namespace: namespace.to_owned(),
                source,
            };
        }
        if matches!(
            &source,
            cachegirl::Error::Concurrency(cachegirl::ConcurrencyError::ManagerClosed)
        ) {
            return Self::Closed;
        }
        Self::Resource {
            operation,
            namespace: namespace.to_owned(),
            source,
        }
    }
}
