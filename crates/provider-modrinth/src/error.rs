//! Typed errors for the Modrinth client and its provider facade.
//!
//! The variants are deliberately coarse: callers decide whether to open a login,
//! back off, hide a file or surface a broken response. No variant ever carries a
//! token or a request header value.

use thiserror::Error;

/// Provider name used in mapped errors and logs.
pub const PROVIDER_ID: &str = "modrinth";

/// Everything that can go wrong while talking to Modrinth.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ModrinthError {
    /// The endpoint needs a personal access token (or the token was rejected).
    #[error("modrinth requires authentication for `{operation}`")]
    AuthRequired {
        /// Logical operation, e.g. `publish version`.
        operation: String,
    },

    /// Modrinth asked us to slow down. `retry_after_secs` is the server's hint.
    #[error("modrinth rate limited the request")]
    RateLimited {
        /// Server-provided delay in whole seconds, when it sent one.
        retry_after_secs: Option<u64>,
    },

    /// A project, version, file or tag lookup came back empty.
    #[error("modrinth does not know {kind} `{id}`")]
    NotFound {
        /// What was looked up (`project`, `version`, `file`, ...).
        kind: &'static str,
        /// The identifier that was not found.
        id: String,
    },

    /// DNS, TLS, timeout, reset or a broken body.
    #[error("modrinth network failure for `{url}`")]
    Network {
        /// Request URL. Safe to log: Modrinth takes the token as a header.
        url: String,
        /// Original transport error, without URL rewriting done here.
        #[source]
        source: reqwest::Error,
    },

    /// The server answered with JSON that does not match the documented shape.
    #[error("modrinth returned invalid JSON for `{url}`")]
    Parse {
        /// Request URL.
        url: String,
        /// Parser error.
        #[source]
        source: serde_json::Error,
    },

    /// A non-success HTTP status that is not one of the specific variants above.
    #[error("modrinth answered HTTP {status}: {message}")]
    Api {
        /// HTTP status code.
        status: u16,
        /// Short, already-truncated server message.
        message: String,
    },

    /// The response body was larger than the configured ceiling.
    #[error("modrinth response from `{url}` is {size} bytes, over the {limit} byte limit")]
    BodyTooLarge {
        /// Request URL.
        url: String,
        /// Observed or declared size.
        size: u64,
        /// Configured limit.
        limit: usize,
    },

    /// The caller passed something we refuse before hitting the network.
    #[error("invalid modrinth request: {detail}")]
    InvalidRequest {
        /// What is wrong, without echoing secrets.
        detail: String,
    },

    /// The credential store could not produce or read a token.
    #[error("modrinth credentials unavailable: {message}")]
    Credential {
        /// Non-secret description from the credential layer.
        message: String,
    },

    /// Registering the provider in a registry failed.
    #[error("could not register the modrinth provider: {message}")]
    Registration {
        /// Registry error rendered for logs.
        message: String,
    },

    /// A provider request tried to resolve a source this crate does not own.
    #[error("modrinth cannot resolve {capability}")]
    Unsupported {
        /// Operation or source kind.
        capability: &'static str,
    },
}

impl ModrinthError {
    /// Stable machine code for the UI and structured logs.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::AuthRequired { .. } => "modrinth_auth_required",
            Self::RateLimited { .. } => "modrinth_rate_limited",
            Self::NotFound { .. } => "modrinth_not_found",
            Self::Network { .. } => "modrinth_network",
            Self::Parse { .. } => "modrinth_parse",
            Self::Api { .. } => "modrinth_api",
            Self::BodyTooLarge { .. } => "modrinth_body_too_large",
            Self::InvalidRequest { .. } => "modrinth_invalid_request",
            Self::Credential { .. } => "modrinth_credential",
            Self::Registration { .. } => "modrinth_registration",
            Self::Unsupported { .. } => "modrinth_unsupported",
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
