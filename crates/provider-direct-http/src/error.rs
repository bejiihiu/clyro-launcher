//! Typed errors for direct HTTP metadata resolution.
//!
//! Resolution only reads headers. The artifact body belongs to the download
//! manager, so no variant here carries bytes or a partially read file.

use thiserror::Error;

/// Provider name used in mapped errors and logs.
pub const PROVIDER_ID: &str = "direct-http";

/// Everything that can go wrong while resolving a direct URL.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum DirectHttpError {
    /// The URL could not be parsed.
    #[error("invalid direct url: {source}")]
    InvalidUrl {
        /// Original string.
        value: String,
        /// URL parser failure.
        #[source]
        source: url::ParseError,
    },

    /// The URL failed the trust policy.
    #[error(transparent)]
    Trust(#[from] pack_security::TrustViolation),

    /// DNS, TLS, timeout or reset.
    #[error("direct http network failure for `{url}`")]
    Network {
        /// Request URL, already stripped of userinfo, query and fragment.
        url: String,
        /// Original transport error.
        #[source]
        source: reqwest::Error,
    },

    /// The server does not have the file.
    #[error("direct url `{url}` returned 404")]
    NotFound {
        /// Request URL, already stripped of secrets.
        url: String,
    },

    /// The server refused the request.
    #[error("direct url `{url}` returned 403")]
    Forbidden {
        /// Request URL, already stripped of secrets.
        url: String,
    },

    /// A non-success status that is not one of the specific variants above.
    #[error("direct url `{url}` answered HTTP {status}: {message}")]
    Http {
        /// Request URL, already stripped of secrets.
        url: String,
        /// HTTP status.
        status: u16,
        /// Short, already-truncated server message.
        message: String,
    },

    /// A redirect had no `Location` header.
    #[error("direct url `{url}` sent a redirect without a Location header")]
    RedirectWithoutLocation {
        /// Request URL that produced the redirect, already stripped of secrets.
        url: String,
    },

    /// The redirect chain is longer than allowed.
    #[error("direct url `{url}` exceeded the {max} redirect limit")]
    TooManyRedirects {
        /// Last URL in the chain, already stripped of secrets.
        url: String,
        /// Configured maximum.
        max: u32,
    },

    /// The response headers do not describe a usable artifact.
    #[error("direct url `{url}` returned an unusable response: {detail}")]
    InvalidResponse {
        /// Request URL, already stripped of secrets.
        url: String,
        /// What was wrong.
        detail: String,
    },

    /// The caller passed a source kind this provider does not own.
    #[error("direct-http cannot resolve {capability}")]
    Unsupported {
        /// Operation or source kind.
        capability: &'static str,
    },
}

impl DirectHttpError {
    /// Stable machine code for the UI and structured logs.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidUrl { .. } => "direct_invalid_url",
            Self::Trust(_) => "direct_trust",
            Self::Network { .. } => "direct_network",
            Self::NotFound { .. } => "direct_not_found",
            Self::Forbidden { .. } => "direct_forbidden",
            Self::Http { .. } => "direct_http",
            Self::RedirectWithoutLocation { .. } => "direct_redirect_without_location",
            Self::TooManyRedirects { .. } => "direct_too_many_redirects",
            Self::InvalidResponse { .. } => "direct_invalid_response",
            Self::Unsupported { .. } => "direct_unsupported",
        }
    }

    /// Whether another attempt could plausibly succeed without a code change.
    pub const fn is_transient(&self) -> bool {
        matches!(
            self,
            Self::Network { .. }
                | Self::Http {
                    status: 500..=599,
                    ..
                }
        )
    }
}

/// Renders a URL for an error without userinfo, query or fragment.
///
/// A direct URL can be a signed link, so the query is a secret. Errors keep only
/// what a user needs to identify the host and path.
pub(crate) fn redacted_url(url: &url::Url) -> String {
    let mut rendered = format!(
        "{}://{}",
        url.scheme(),
        url.host_str().unwrap_or("<unknown>")
    );
    if let Some(port) = url.port() {
        rendered.push(':');
        rendered.push_str(&port.to_string());
    }
    rendered.push_str(url.path());
    rendered
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_urls_drop_userinfo_query_and_fragment() {
        let url = url::Url::parse("https://user:pass@cdn.example.org/a.jar?sig=secret#frag")
            .expect("url");
        assert_eq!(redacted_url(&url), "https://cdn.example.org/a.jar");
    }

    #[test]
    fn error_urls_keep_a_non_default_port() {
        let url = url::Url::parse("http://127.0.0.1:8080/a.jar?x=1").expect("url");
        assert_eq!(redacted_url(&url), "http://127.0.0.1:8080/a.jar");
    }

    #[test]
    fn invalid_url_display_does_not_echo_the_value() {
        let error = DirectHttpError::InvalidUrl {
            value: "https://user:pass@example.org/a.jar?sig=secret".to_owned(),
            source: url::Url::parse(":::").expect_err("bad url"),
        };
        let text = error.to_string();
        assert!(!text.contains("secret"), "{text}");
        assert!(!text.contains("pass"), "{text}");
    }
}
