//! Typed errors.
//!
//! The variants are coarse enough for the UI to branch on and precise enough
//! for a retry decision. No variant carries a token, an authorization header or
//! a request body: network and parse variants hold an already-redacted message
//! string produced by the provider.

use thiserror::Error;

use crate::types::RepositoryProviderKind;

/// Shorthand for a provider result.
pub type RepositoryResult<T> = Result<T, RepositoryError>;

/// Everything that can go wrong while talking to a repository host.
#[derive(Debug, Clone, Error)]
#[non_exhaustive]
pub enum RepositoryError {
    /// No credential is stored, or the host rejected the anonymous request.
    #[error("{provider} requires authentication for `{operation}`")]
    AuthRequired {
        /// Host family.
        provider: RepositoryProviderKind,
        /// Logical operation, e.g. `publish`.
        operation: String,
    },

    /// A credential exists but the host refused it, or the token lacks scope.
    #[error("{provider} denied `{operation}`: {message}")]
    AuthDenied {
        /// Host family.
        provider: RepositoryProviderKind,
        /// Logical operation.
        operation: String,
        /// Short server message, already redacted and truncated.
        message: String,
    },

    /// The repository, branch, tag, release or file does not exist.
    #[error("{provider} does not know {kind} `{id}`")]
    NotFound {
        /// Host family.
        provider: RepositoryProviderKind,
        /// What was looked up (`repository`, `branch`, `tag`, `release`, `file`).
        kind: &'static str,
        /// Identifier that was not found.
        id: String,
    },

    /// The host asked us to slow down.
    #[error("{provider} rate limited the request")]
    RateLimited {
        /// Host family.
        provider: RepositoryProviderKind,
        /// Server hint in whole seconds, when it sent one.
        retry_after_secs: Option<u64>,
    },

    /// A concurrent writer moved the branch, so a fast-forward is impossible.
    #[error("{provider} rejected the update as a conflict: {detail}")]
    Conflict {
        /// Host family.
        provider: RepositoryProviderKind,
        /// What the host said, already redacted.
        detail: String,
    },

    /// The caller passed a value that failed validation, before any request.
    #[error("invalid repository request: {detail}")]
    Validation {
        /// What is wrong, without echoing secrets.
        detail: String,
    },

    /// DNS, TLS, timeout, reset or a truncated body.
    #[error("{provider} network failure for `{url}`: {message}")]
    Network {
        /// Host family.
        provider: RepositoryProviderKind,
        /// Request URL. Safe to log; tokens travel in headers.
        url: String,
        /// Redacted transport error.
        message: String,
    },

    /// The host answered with bytes that are not the documented shape.
    #[error("{provider} returned an unusable response for `{url}`: {message}")]
    Parse {
        /// Host family.
        provider: RepositoryProviderKind,
        /// Request URL.
        url: String,
        /// Redacted description of the mismatch.
        message: String,
    },

    /// This provider cannot do what was asked (e.g. uploads on a bare git host).
    #[error("{provider} cannot {capability}")]
    Unsupported {
        /// Host family.
        provider: RepositoryProviderKind,
        /// Capability that is not implemented.
        capability: &'static str,
    },
}

impl RepositoryError {
    /// Builds a validation error.
    pub fn validation(detail: impl Into<String>) -> Self {
        Self::Validation {
            detail: detail.into(),
        }
    }

    /// Builds an unsupported-capability error.
    pub fn unsupported(provider: RepositoryProviderKind, capability: &'static str) -> Self {
        Self::Unsupported {
            provider,
            capability,
        }
    }

    /// Builds a redacted network error.
    pub fn network(
        provider: RepositoryProviderKind,
        url: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self::Network {
            provider,
            url: url.into(),
            message: message.into(),
        }
    }

    /// Builds a redacted parse error.
    pub fn parse(
        provider: RepositoryProviderKind,
        url: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self::Parse {
            provider,
            url: url.into(),
            message: message.into(),
        }
    }

    /// Stable machine code for the UI and structured logs.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::AuthRequired { .. } => "repository_auth_required",
            Self::AuthDenied { .. } => "repository_auth_denied",
            Self::NotFound { .. } => "repository_not_found",
            Self::RateLimited { .. } => "repository_rate_limited",
            Self::Conflict { .. } => "repository_conflict",
            Self::Validation { .. } => "repository_validation",
            Self::Network { .. } => "repository_network",
            Self::Parse { .. } => "repository_parse",
            Self::Unsupported { .. } => "repository_unsupported",
        }
    }

    /// Whether another attempt could plausibly succeed unchanged.
    pub const fn is_retryable(&self) -> bool {
        matches!(self, Self::RateLimited { .. } | Self::Network { .. })
    }

    /// Whether the caller has to fix their input rather than retry.
    pub const fn is_user_error(&self) -> bool {
        matches!(
            self,
            Self::AuthRequired { .. }
                | Self::AuthDenied { .. }
                | Self::NotFound { .. }
                | Self::Conflict { .. }
                | Self::Validation { .. }
                | Self::Unsupported { .. }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_and_flags_line_up() {
        let error = RepositoryError::RateLimited {
            provider: RepositoryProviderKind::GitHub,
            retry_after_secs: Some(30),
        };
        assert_eq!(error.code(), "repository_rate_limited");
        assert!(error.is_retryable());
        assert!(!error.is_user_error());
        assert_eq!(error.retry_after_secs(), Some(30));

        let error = RepositoryError::validation("bad path");
        assert!(error.is_user_error());
        assert!(!error.is_retryable());
        assert!(error.to_string().contains("bad path"));
    }

    #[test]
    fn errors_do_not_carry_headers_or_tokens() {
        let error = RepositoryError::AuthDenied {
            provider: RepositoryProviderKind::GitLab,
            operation: "publish".to_owned(),
            message: "insufficient scope".to_owned(),
        };
        let rendered = format!("{error} {error:?}");
        assert!(!rendered.contains("PRIVATE-TOKEN"));
        assert!(!rendered.contains("Bearer"));
    }
}
