//! Typed errors for the CurseForge client and its provider facade.
//!
//! The API key is user-provided at runtime. No variant and no `Display`/`Debug`
//! implementation ever carries the key or the `x-api-key` header value.

use thiserror::Error;

/// Provider name used in mapped errors and logs.
pub const PROVIDER_ID: &str = "curseforge";

/// Everything that can go wrong while talking to CurseForge.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum CurseForgeError {
    /// No API key is stored for this provider, or the stored value is empty.
    #[error("curseforge requires an API key")]
    MissingApiKey,

    /// The key was present but the API rejected it (HTTP 403).
    #[error("curseforge rejected the API key")]
    InvalidApiKey {
        /// Short server message. It is plain text, never the key.
        message: String,
    },

    /// CurseForge asked us to slow down.
    #[error("curseforge rate limited the request")]
    RateLimited {
        /// Server-provided delay in whole seconds, when it sent one.
        retry_after_secs: Option<u64>,
    },

    /// A project, file, game or category lookup came back empty.
    #[error("curseforge does not know {kind} `{id}`")]
    NotFound {
        /// What was looked up.
        kind: &'static str,
        /// Identifier that was not found.
        id: String,
    },

    /// The project disabled third-party distribution of its files.
    #[error("curseforge project `{project_id}` forbids distribution of file `{file_id}`")]
    DistributionNotAllowed {
        /// CurseForge project id.
        project_id: u64,
        /// CurseForge file id.
        file_id: u64,
    },

    /// The file metadata has no download URL and the dedicated endpoint also
    /// returned null. We never invent a CDN URL.
    #[error("curseforge has no download URL for project `{project_id}` file `{file_id}`")]
    DownloadUrlUnavailable {
        /// CurseForge project id.
        project_id: u64,
        /// CurseForge file id.
        file_id: u64,
    },

    /// DNS, TLS, timeout, reset or a broken body.
    #[error("curseforge network failure for `{url}`")]
    Network {
        /// Request URL. It contains no credentials: the key is a header.
        url: String,
        /// Original transport error.
        #[source]
        source: reqwest::Error,
    },

    /// The server answered with JSON that does not match the documented shape.
    #[error("curseforge returned invalid JSON for `{url}`")]
    Parse {
        /// Request URL.
        url: String,
        /// Parser error.
        #[source]
        source: serde_json::Error,
    },

    /// A non-success HTTP status that is not one of the specific variants above.
    #[error("curseforge answered HTTP {status}: {message}")]
    Api {
        /// HTTP status code.
        status: u16,
        /// Short, already-truncated server message.
        message: String,
    },

    /// The response body was larger than the configured ceiling.
    #[error("curseforge response from `{url}` is {size} bytes, over the {limit} byte limit")]
    BodyTooLarge {
        /// Request URL.
        url: String,
        /// Observed or declared size.
        size: u64,
        /// Configured limit.
        limit: usize,
    },

    /// The caller passed something we refuse before hitting the network.
    #[error("invalid curseforge request: {detail}")]
    InvalidRequest {
        /// What is wrong, without echoing secrets.
        detail: String,
    },

    /// The credential store could not produce or read the key.
    #[error("curseforge credentials unavailable: {message}")]
    Credential {
        /// Non-secret description from the credential layer.
        message: String,
    },

    /// Registering the provider in a registry failed.
    #[error("could not register the curseforge provider: {message}")]
    Registration {
        /// Registry error rendered for logs.
        message: String,
    },

    /// A provider request tried to resolve a source this crate does not own.
    #[error("curseforge cannot resolve {capability}")]
    Unsupported {
        /// Operation or source kind.
        capability: &'static str,
    },
}

impl CurseForgeError {
    /// Stable machine code for the UI and structured logs.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::MissingApiKey => "curseforge_missing_api_key",
            Self::InvalidApiKey { .. } => "curseforge_invalid_api_key",
            Self::RateLimited { .. } => "curseforge_rate_limited",
            Self::NotFound { .. } => "curseforge_not_found",
            Self::DistributionNotAllowed { .. } => "curseforge_distribution_denied",
            Self::DownloadUrlUnavailable { .. } => "curseforge_download_url_unavailable",
            Self::Network { .. } => "curseforge_network",
            Self::Parse { .. } => "curseforge_parse",
            Self::Api { .. } => "curseforge_api",
            Self::BodyTooLarge { .. } => "curseforge_body_too_large",
            Self::InvalidRequest { .. } => "curseforge_invalid_request",
            Self::Credential { .. } => "curseforge_credential",
            Self::Registration { .. } => "curseforge_registration",
            Self::Unsupported { .. } => "curseforge_unsupported",
        }
    }

    /// Whether another attempt could plausibly succeed without a code change.
    pub const fn is_transient(&self) -> bool {
        matches!(
            self,
            Self::RateLimited { .. }
                | Self::Network { .. }
                | Self::Api {
                    status: 500..=599,
                    ..
                }
        )
    }

    /// Server hint for a rate-limited request.
    pub const fn retry_after_secs(&self) -> Option<u64> {
        match self {
            Self::RateLimited {
                retry_after_secs, ..
            } => *retry_after_secs,
            _ => None,
        }
    }
}
