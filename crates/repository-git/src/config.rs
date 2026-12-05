//! Transport configuration for the libgit2 backend.
//!
//! Pack publishing and import must respect the launcher's network settings, so a
//! user behind a corporate proxy does not silently talk to the internet. The only
//! knob today is an explicit proxy endpoint; everything else stays on libgit2's
//! defaults.
//!
//! # What the proxy can and cannot do
//!
//! libgit2 1.9 speaks an HTTP CONNECT proxy for `http://` and `https://` remotes
//! and nothing else. There is no SOCKS transport in the linked library and the
//! `git2` binding exposes no proxy credential callback, so:
//!
//! - only `http` and `https` proxy URLs are accepted;
//! - a proxy URL with embedded userinfo is refused, because libgit2 cannot
//!   authenticate to a proxy and silently dropping the credentials would turn a
//!   working proxy into a confusing auth failure;
//! - `None` leaves libgit2 untouched, so the platform default still applies
//!   (WinHTTP system proxy settings on Windows, libcurl environment detection
//!   elsewhere). An explicit proxy replaces that only while it is set.

use std::fmt;

use url::Url;

use crate::error::GitError;

/// Longest proxy URL accepted, in bytes.
pub const MAX_PROXY_URL_BYTES: usize = 2048;

/// Network settings for clone, fetch and push.
///
/// The default is "automatic": no proxy is forced and libgit2's transport keeps
/// its platform default. Set one explicitly with [`GitConfig::with_proxy`].
#[derive(Clone, PartialEq, Eq, Default)]
pub struct GitConfig {
    proxy: Option<String>,
}

impl GitConfig {
    /// Automatic mode: libgit2 decides (`None` proxy).
    pub fn new() -> Self {
        Self::default()
    }

    /// Validates and stores an explicit `http`/`https` proxy endpoint.
    pub fn with_proxy(raw: impl Into<String>) -> Result<Self, GitError> {
        let mut config = Self::new();
        config.set_proxy(raw)?;
        Ok(config)
    }

    /// Replaces the proxy endpoint. An invalid value leaves the config unchanged.
    pub fn set_proxy(&mut self, raw: impl Into<String>) -> Result<(), GitError> {
        let raw = raw.into();
        validate_proxy_url(&raw)?;
        self.proxy = Some(raw);
        Ok(())
    }

    /// Drops the explicit proxy and returns to automatic mode.
    pub fn clear_proxy(&mut self) {
        self.proxy = None;
    }

    /// The raw endpoint handed to libgit2.
    ///
    /// This is transport input, not a label: log [`Self::proxy_endpoint`] instead.
    /// A validated proxy never contains userinfo or a query, so it holds no
    /// secret today, but keep it out of logs anyway.
    pub fn proxy(&self) -> Option<&str> {
        self.proxy.as_deref()
    }

    /// Redacted `scheme://host:port` form, safe for logs, errors and the UI.
    pub fn proxy_endpoint(&self) -> Option<String> {
        self.proxy.as_deref().and_then(redact_proxy)
    }

    /// Whether no explicit proxy is configured.
    pub fn is_automatic(&self) -> bool {
        self.proxy.is_none()
    }

    /// Copies the configured proxy into clone/fetch options.
    ///
    /// Public for crates that own their own libgit2 fetch (the Git content
    /// provider keeps a private bare mirror) so every transport goes through the
    /// same validated endpoint instead of a second parser.
    pub fn apply_fetch<'cb>(&self, options: &mut git2::FetchOptions<'cb>) {
        if let Some(proxy) = &self.proxy {
            let mut proxy_options = git2::ProxyOptions::new();
            proxy_options.url(proxy);
            options.proxy_options(proxy_options);
        }
    }

    /// Copies the proxy into push options.
    pub(crate) fn apply_push<'cb>(&self, options: &mut git2::PushOptions<'cb>) {
        if let Some(proxy) = &self.proxy {
            let mut proxy_options = git2::ProxyOptions::new();
            proxy_options.url(proxy);
            options.proxy_options(proxy_options);
        }
    }
}

impl fmt::Debug for GitConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GitConfig")
            .field("proxy", &self.proxy_endpoint())
            .finish()
    }
}

/// Parses and validates a proxy endpoint for the git transport.
///
/// Accepts `http`/`https` only (see the module docs), without userinfo, query,
/// fragment or a path. `socks5`/`socks5h` are recognised and refused with
/// [`GitError::Unsupported`] so the UI can explain the gap instead of failing at
/// connect time.
pub fn validate_proxy_url(raw: &str) -> Result<Url, GitError> {
    if raw.is_empty() {
        return Err(invalid_proxy("proxy URL is empty"));
    }
    if raw.len() > MAX_PROXY_URL_BYTES {
        return Err(invalid_proxy(format!(
            "proxy URL is over {MAX_PROXY_URL_BYTES} bytes"
        )));
    }
    if raw.chars().any(char::is_control) {
        return Err(invalid_proxy(
            "proxy URL contains a control character or whitespace control",
        ));
    }
    if raw.trim() != raw {
        return Err(invalid_proxy(
            "proxy URL has leading or trailing whitespace",
        ));
    }

    let url = Url::parse(raw).map_err(|_| invalid_proxy("proxy URL is not a valid URL"))?;
    match url.scheme() {
        "http" | "https" => {}
        "socks5" | "socks5h" => {
            return Err(GitError::Unsupported {
                feature: "SOCKS proxy for git: the linked libgit2 only speaks an HTTP CONNECT proxy",
            });
        }
        other => {
            return Err(invalid_proxy(format!(
                "proxy URL must use http or https, not `{other}`"
            )));
        }
    }
    if url.host().is_none() {
        return Err(invalid_proxy("proxy URL must name a host"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(invalid_proxy(
            "proxy URL must not embed credentials: libgit2 cannot authenticate to a proxy",
        ));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(invalid_proxy(
            "proxy URL must not contain a query or fragment",
        ));
    }
    if !matches!(url.path(), "" | "/") {
        return Err(invalid_proxy("proxy URL must not contain a path"));
    }
    Ok(url)
}

fn invalid_proxy(detail: impl Into<String>) -> GitError {
    GitError::Invalid {
        reason: detail.into(),
    }
}

fn redact_proxy(raw: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    let host = url.host_str()?;
    Some(match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_http_and_https_endpoints() {
        for raw in [
            "http://127.0.0.1:3128",
            "http://proxy.example",
            "https://proxy.example:8443",
            "https://proxy.example/",
        ] {
            validate_proxy_url(raw).unwrap_or_else(|error| panic!("{raw}: {error}"));
        }
    }

    #[test]
    fn rejects_unsupported_or_ambiguous_endpoints() {
        for raw in [
            "",
            "not a url",
            "ftp://proxy.example:21",
            "http://user:secret@proxy.example:8080",
            "http://user@proxy.example:8080",
            "http://proxy.example:8080/?q=1",
            "http://proxy.example:8080/#frag",
            "http://proxy.example:8080/http",
            " http://proxy.example:8080",
            "http://proxy\u{7f}:8080",
        ] {
            assert!(
                validate_proxy_url(raw).is_err(),
                "`{raw}` should be rejected"
            );
        }
    }

    #[test]
    fn socks_is_reported_as_unsupported() {
        for raw in ["socks5://127.0.0.1:1080", "socks5h://127.0.0.1:1080"] {
            let error = validate_proxy_url(raw).expect_err("no socks in libgit2");
            assert_eq!(
                error.category(),
                crate::error::GitErrorCategory::Unsupported
            );
        }
    }

    #[test]
    fn config_debug_only_shows_the_endpoint() {
        let config = GitConfig::with_proxy("https://proxy.example:8443/").expect("valid");
        let rendered = format!("{config:?}");
        assert!(rendered.contains("https://proxy.example:8443"));
        assert!(!rendered.contains("8443/"), "{rendered}");

        let automatic = GitConfig::new();
        assert!(automatic.is_automatic());
        assert_eq!(automatic.proxy_endpoint(), None);
        assert!(format!("{automatic:?}").contains("None"));
    }

    #[test]
    fn set_and_clear_round_trip() {
        let mut config = GitConfig::new();
        config
            .set_proxy("http://127.0.0.1:3128")
            .expect("explicit proxy");
        assert!(!config.is_automatic());
        assert_eq!(config.proxy(), Some("http://127.0.0.1:3128"));
        assert_eq!(
            config.proxy_endpoint().as_deref(),
            Some("http://127.0.0.1:3128")
        );

        // a bad value does not wipe a good one
        assert!(config.set_proxy("socks5://127.0.0.1:1080").is_err());
        assert_eq!(config.proxy(), Some("http://127.0.0.1:3128"));

        config.clear_proxy();
        assert!(config.is_automatic());
    }
}
