//! One small bounded HTTP client for runtime manifests and Adoptium metadata.
//!
//! Binary transfers go through `launcher-download`; this client only fetches
//! JSON documents and checks the body against a hard cap. It deliberately does
//! not retry: the download manager owns transfer retries, and a manifest fetch
//! is cheap enough for the caller to retry the whole install.

use std::time::Duration;

use crate::error::RuntimeError;

/// User-Agent sent to Mojang and Adoptium.
pub const USER_AGENT: &str = concat!(
    "ClyroLauncher/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/bejiihiu/clyro-launcher)"
);

/// Client-wide limits for metadata requests.
#[derive(Clone, PartialEq, Eq)]
pub struct HttpSettings {
    /// Value of the `User-Agent` header.
    pub user_agent: String,
    /// TCP/TLS connect timeout.
    pub connect_timeout: Duration,
    /// Whole-request timeout.
    pub request_timeout: Duration,
    /// Refuse bodies larger than this instead of buffering them.
    pub max_body_bytes: usize,
    /// Maximum redirects to follow.
    pub max_redirects: usize,
    /// Optional proxy URL (`http`, `https`, `socks5h` or `socks5`). Credentials in
    /// the URL are used for proxy authentication and never printed.
    pub proxy: Option<String>,
}

impl Default for HttpSettings {
    fn default() -> Self {
        Self {
            user_agent: USER_AGENT.to_owned(),
            connect_timeout: Duration::from_secs(10),
            request_timeout: Duration::from_secs(60),
            max_body_bytes: 16 * 1024 * 1024,
            max_redirects: 5,
            proxy: None,
        }
    }
}

impl std::fmt::Debug for HttpSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpSettings")
            .field("user_agent", &self.user_agent)
            .field("connect_timeout", &self.connect_timeout)
            .field("request_timeout", &self.request_timeout)
            .field("max_body_bytes", &self.max_body_bytes)
            .field("max_redirects", &self.max_redirects)
            .field("proxy", &self.proxy.as_deref().map(redact_proxy))
            .finish()
    }
}

/// Validate a proxy endpoint before a client is built.
pub fn validate_proxy_url(raw: &str) -> Result<url::Url, &'static str> {
    let url = url::Url::parse(raw).map_err(|_| "proxy URL is not a valid absolute URL")?;
    if !matches!(url.scheme(), "http" | "https" | "socks5h" | "socks5") {
        return Err("proxy URL must use http, https, socks5h or socks5");
    }
    if url.host().is_none() {
        return Err("proxy URL must name a host");
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("proxy URL must not contain a query or fragment");
    }
    Ok(url)
}

pub(crate) fn redact_proxy(raw: &str) -> String {
    match url::Url::parse(raw) {
        Ok(url) => {
            let host = url.host_str().unwrap_or("<unknown>");
            match url.port() {
                Some(port) => format!("{}://{host}:{port}", url.scheme()),
                None => format!("{}://{host}", url.scheme()),
            }
        }
        Err(_) => "<invalid proxy>".to_owned(),
    }
}

/// Bounded GET client shared by the Mojang and Adoptium code paths.
#[derive(Debug, Clone)]
pub(crate) struct HttpClient {
    client: reqwest::Client,
    settings: HttpSettings,
}

impl HttpClient {
    /// Build the client. A malformed configuration is a startup error.
    pub(crate) fn new(settings: HttpSettings) -> Result<Self, RuntimeError> {
        let mut builder = reqwest::Client::builder()
            .user_agent(settings.user_agent.clone())
            .connect_timeout(settings.connect_timeout)
            .timeout(settings.request_timeout)
            .redirect(reqwest::redirect::Policy::limited(settings.max_redirects));
        if let Some(raw) = &settings.proxy {
            let url = validate_proxy_url(raw).map_err(|reason| RuntimeError::InvalidProxy {
                reason: reason.to_owned(),
            })?;
            let proxy =
                reqwest::Proxy::all(url.as_str()).map_err(|error| RuntimeError::InvalidProxy {
                    reason: error.without_url().to_string(),
                })?;
            builder = builder.proxy(proxy);
        }
        let client = builder.build().map_err(|error| RuntimeError::Http {
            url: "<client>".to_owned(),
            message: error.without_url().to_string(),
        })?;
        Ok(Self { client, settings })
    }

    /// Fetch one document. Non-2xx, oversized and non-http(s) targets fail.
    pub(crate) async fn get_bytes(&self, url: &str) -> Result<Vec<u8>, RuntimeError> {
        let parsed = url::Url::parse(url).map_err(|_| RuntimeError::Http {
            url: RuntimeError::redact_url(url),
            message: "not a valid absolute URL".to_owned(),
        })?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(RuntimeError::Http {
                url: RuntimeError::redact_url(url),
                message: "only http and https are supported".to_owned(),
            });
        }

        let mut response =
            self.client
                .get(parsed)
                .send()
                .await
                .map_err(|error| RuntimeError::Http {
                    url: RuntimeError::redact_url(url),
                    message: error.without_url().to_string(),
                })?;

        let status = response.status();
        if !status.is_success() {
            return Err(RuntimeError::Http {
                url: RuntimeError::redact_url(url),
                message: format!("HTTP {status}"),
            });
        }
        if let Some(length) = response.content_length()
            && length > self.settings.max_body_bytes as u64
        {
            return Err(RuntimeError::Http {
                url: RuntimeError::redact_url(url),
                message: format!("body is {length} bytes, over the configured limit"),
            });
        }

        let mut bytes = Vec::new();
        loop {
            let chunk = match response.chunk().await {
                Ok(chunk) => chunk,
                Err(error) => {
                    return Err(RuntimeError::Http {
                        url: RuntimeError::redact_url(url),
                        message: error.without_url().to_string(),
                    });
                }
            };
            let Some(chunk) = chunk else {
                break;
            };
            let size = bytes.len().saturating_add(chunk.len());
            if size > self.settings.max_body_bytes {
                return Err(RuntimeError::Http {
                    url: RuntimeError::redact_url(url),
                    message: format!("body is {size} bytes, over the configured limit"),
                });
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_urls_are_validated_and_redacted() {
        assert!(validate_proxy_url("http://127.0.0.1:8080").is_ok());
        assert!(validate_proxy_url("socks5h://127.0.0.1:1080").is_ok());
        assert!(validate_proxy_url("ftp://proxy.example").is_err());

        let settings = HttpSettings {
            proxy: Some("http://user:secret@proxy.example:8080".to_owned()),
            ..HttpSettings::default()
        };
        let rendered = format!("{settings:?}");
        assert!(!rendered.contains("secret"));
        assert!(rendered.contains("http://proxy.example:8080"));
    }

    #[test]
    fn invalid_proxy_fails_client_construction() {
        let error = HttpClient::new(HttpSettings {
            proxy: Some("ftp://proxy.example".to_owned()),
            ..HttpSettings::default()
        })
        .expect_err("ftp proxy must be rejected");
        assert!(matches!(error, RuntimeError::InvalidProxy { .. }));

        HttpClient::new(HttpSettings {
            proxy: Some("socks5h://127.0.0.1:1080".to_owned()),
            ..HttpSettings::default()
        })
        .expect("socks5h proxy is supported");
    }
}
