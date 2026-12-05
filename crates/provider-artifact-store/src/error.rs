//! Typed failures for store configuration and resolution.
//!
//! Error text never includes a credential value. Store names, object keys and
//! endpoint hosts are safe to log; tokens, secret keys and signed query strings
//! are not, so they never reach a Display implementation.

use std::io;
use std::path::PathBuf;

use pack_resolver::ProviderError;
use thiserror::Error;

/// Something that prevented an artifact-store lookup.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ArtifactStoreError {
    /// The named store is not configured.
    #[error("artifact store `{store}` is not configured")]
    UnknownStore {
        /// Store name as written in the source.
        store: String,
    },

    /// The store configuration failed validation.
    #[error("artifact store configuration is invalid: {detail}")]
    InvalidConfig {
        /// What is wrong, without any secret value.
        detail: String,
    },

    /// The object does not exist in the store.
    #[error("object `{object}` was not found in store `{store}`")]
    NotFound {
        /// Store name.
        store: String,
        /// Object key.
        object: String,
    },

    /// The store refused access to the object.
    #[error("access to `{object}` in store `{store}` was denied: {reason}")]
    Denied {
        /// Store name.
        store: String,
        /// Object key.
        object: String,
        /// Short reason from the backend, with no credentials.
        reason: String,
    },

    /// The object key itself is hostile or malformed.
    #[error("object key `{object}` is invalid: {reason}")]
    InvalidObject {
        /// Rejected key.
        object: String,
        /// Why it was rejected.
        reason: String,
    },

    /// A secret is required but missing or unusable.
    #[error("store `{store}` needs a credential that is not available: {reason}")]
    Credential {
        /// Store name.
        store: String,
        /// What is missing or malformed; never the value.
        reason: String,
    },

    /// A transport or signing operation failed.
    #[error("store `{store}` failed: {message}")]
    Network {
        /// Store name.
        store: String,
        /// Redacted backend message.
        message: String,
    },

    /// A local file could not be inspected.
    #[error("store `{store}` could not read `{path}`: {source}")]
    Io {
        /// Store name.
        store: String,
        /// Path that failed.
        path: PathBuf,
        /// Underlying OS error.
        #[source]
        source: io::Error,
    },
}

impl ArtifactStoreError {
    /// Stable machine code for events and the UI.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::UnknownStore { .. } => "artifact_store_unknown",
            Self::InvalidConfig { .. } => "artifact_store_invalid_config",
            Self::NotFound { .. } => "artifact_store_not_found",
            Self::Denied { .. } => "artifact_store_denied",
            Self::InvalidObject { .. } => "artifact_store_invalid_object",
            Self::Credential { .. } => "artifact_store_credential",
            Self::Network { .. } => "artifact_store_network",
            Self::Io { .. } => "artifact_store_io",
        }
    }
}

impl From<ArtifactStoreError> for ProviderError {
    fn from(error: ArtifactStoreError) -> Self {
        let provider = super::PROVIDER_ID.to_owned();
        match error {
            ArtifactStoreError::UnknownStore { store } => ProviderError::NotFound {
                provider,
                kind: "store",
                id: store,
            },
            ArtifactStoreError::InvalidConfig { detail } => ProviderError::InvalidResponse {
                provider,
                message: detail,
            },
            ArtifactStoreError::NotFound { store, object } => ProviderError::NotFound {
                provider: format!("{provider}:{store}"),
                kind: "object",
                id: object,
            },
            ArtifactStoreError::Denied {
                store,
                object,
                reason,
            } => ProviderError::DistributionDenied {
                provider: format!("{provider}:{store}"),
                project: store,
                file: format!("{object} ({reason})"),
            },
            ArtifactStoreError::InvalidObject { object, reason } => {
                ProviderError::InvalidResponse {
                    provider,
                    message: format!("invalid object key `{object}`: {reason}"),
                }
            }
            ArtifactStoreError::Credential { store, reason } => ProviderError::AuthRequired {
                provider: format!("{provider}:{store} ({reason})"),
            },
            ArtifactStoreError::Network { store, message } => ProviderError::Network {
                provider: format!("{provider}:{store}"),
                message,
            },
            ArtifactStoreError::Io {
                store,
                path,
                source,
            } => ProviderError::Network {
                provider: format!("{provider}:{store}"),
                message: format!("{}: {source}", path.display()),
            },
        }
    }
}

/// Turns a backend error into a short, credential-free sentence.
pub(crate) fn backend_message(error: &impl std::fmt::Display) -> String {
    // Backend errors are transport-shaped. Strip anything query-like just in
    // case a signer echoed a URL with a signature.
    let text = error.to_string();
    match text.split_once('?') {
        Some((head, _)) => format!("{head} (query redacted)"),
        None => text,
    }
}
