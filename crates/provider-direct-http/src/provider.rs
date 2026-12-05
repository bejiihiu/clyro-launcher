//! Direct HTTP artifact provider.
//!
//! A direct URL comes from pack metadata, so it is hostile until the trust
//! policy accepts every hop. The provider parses the URL, rejects userinfo,
//! allows plain HTTP only for loopback, applies the host allow/deny policy,
//! follows a bounded redirect chain with a fresh policy check per hop, and then
//! reads only headers. It never buffers the artifact body: the download manager
//! owns transfers.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use launcher_utils::sanitize_file_name;
use pack_core::{ArtifactHashes, ArtifactSource, Side};
use pack_resolver::{
    ContentProvider, ProjectRef, ProjectSummary, ProvidedArtifact, ProviderError, ProviderFile,
    ProviderFileRef, ProviderId, ProviderRegistry, SearchQuery, VersionQuery, VersionRef,
    VersionSummary,
};
use pack_security::{
    SourceKind, SourceProvenance, TrustPolicy, TrustReport, TrustStore, TrustViolation,
};
use percent_encoding::percent_decode_str;
use reqwest::header::{
    CONTENT_DISPOSITION, CONTENT_RANGE, CONTENT_TYPE, ETAG, LAST_MODIFIED, LOCATION, RANGE,
};
use reqwest::redirect;
use url::Url;

use crate::error::{DirectHttpError, redacted_url};
use crate::metadata::{content_disposition_filename, content_range_size};

/// User-Agent sent on every probe.
pub const USER_AGENT: &str = concat!(
    "ClyroLauncher/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/bejiihiu/clyro-launcher)"
);

/// Provider configuration.
#[derive(Clone)]
pub struct DirectHttpConfig {
    /// `User-Agent` sent on every probe.
    pub user_agent: String,
    /// Host allow/deny policy, HTTPS requirement and redirect budget.
    pub trust: TrustPolicy,
    /// Release-signature key store. Direct artifacts usually have no signature,
    /// but the field keeps the policy contract uniform.
    pub trust_store: TrustStore,
    /// TCP/TLS connect timeout.
    pub connect_timeout: Duration,
    /// Whole-request timeout. Metadata requests are small; bodies are dropped.
    pub request_timeout: Duration,
    /// Optional proxy URL (`http`, `https`, `socks5h` or `socks5`). Credentials in
    /// the URL are used for proxy authentication and never printed.
    pub proxy: Option<String>,
}

impl std::fmt::Debug for DirectHttpConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirectHttpConfig")
            .field("user_agent", &self.user_agent)
            .field("trust", &self.trust)
            .field("trust_store", &self.trust_store)
            .field("connect_timeout", &self.connect_timeout)
            .field("request_timeout", &self.request_timeout)
            .field("proxy", &self.proxy.as_deref().map(redact_proxy))
            .finish()
    }
}

impl Default for DirectHttpConfig {
    fn default() -> Self {
        Self {
            user_agent: USER_AGENT.to_owned(),
            // unknown hosts are reported as a warning, not silently trusted;
            // callers that want an allowlist lock this down explicitly
            trust: TrustPolicy {
                allow_unknown_hosts: true,
                require_https: true,
                max_redirects: 5,
                ..TrustPolicy::default()
            },
            trust_store: TrustStore::new(),
            connect_timeout: Duration::from_secs(10),
            request_timeout: Duration::from_secs(30),
            proxy: None,
        }
    }
}

/// Optional metadata a caller already knows about the artifact.
#[derive(Clone, Debug, Default)]
pub struct ProvidedMetadata {
    /// Hashes from the lock or the pack metadata. They are preserved verbatim;
    /// resolution never invents a digest.
    pub hashes: ArtifactHashes,
    /// Expected size, used only when the server does not declare one.
    pub expected_size: Option<u64>,
}

impl From<&ProvidedArtifact> for ProvidedMetadata {
    fn from(provided: &ProvidedArtifact) -> Self {
        Self {
            hashes: provided.hashes.clone(),
            expected_size: provided.size,
        }
    }
}

/// What header-only resolution learned about a direct URL.
#[derive(Clone, Debug)]
pub struct DirectMetadata {
    /// Final URL after every allowed redirect.
    pub final_url: Url,
    /// File name from `Content-Disposition` or the final URL path.
    pub filename: String,
    /// Exact size when the server declared one. `None` means unknown.
    pub size: Option<u64>,
    /// `Content-Type`, when present.
    pub content_type: Option<String>,
    /// `ETag`, when present.
    pub etag: Option<String>,
    /// `Last-Modified`, when present.
    pub last_modified: Option<String>,
    /// Hashes the caller supplied. Resolution never computes or invents one.
    pub hashes: ArtifactHashes,
    /// Redirects followed to reach [`Self::final_url`].
    pub redirects: u32,
    /// Trust decision for the final hop.
    pub trust: TrustReport,
}

/// The direct HTTP content provider.
#[derive(Debug, Clone)]
pub struct DirectHttpProvider {
    id: ProviderId,
    client: reqwest::Client,
    trust: TrustPolicy,
    trust_store: TrustStore,
}

impl DirectHttpProvider {
    /// Builds a provider from explicit configuration.
    pub fn new(config: DirectHttpConfig) -> Result<Self, DirectHttpError> {
        if config.user_agent.trim().is_empty() {
            return Err(DirectHttpError::InvalidResponse {
                url: "<config>".to_owned(),
                detail: "the direct-http User-Agent must identify the launcher".to_owned(),
            });
        }
        if config.user_agent.contains(['\r', '\n']) {
            return Err(DirectHttpError::InvalidResponse {
                url: "<config>".to_owned(),
                detail: "the direct-http User-Agent must be a single header line".to_owned(),
            });
        }

        let mut builder = reqwest::Client::builder()
            .user_agent(&config.user_agent)
            .connect_timeout(config.connect_timeout)
            .timeout(config.request_timeout)
            // redirects are followed by hand so every hop can be re-checked
            .redirect(redirect::Policy::none());
        if let Some(proxy) = build_proxy(&config.proxy)? {
            builder = builder.proxy(proxy);
        }
        let client = builder
            .build()
            .map_err(|error| DirectHttpError::InvalidResponse {
                url: "<config>".to_owned(),
                detail: format!("could not build the direct-http client: {error}"),
            })?;

        let id = ProviderId::new(crate::error::PROVIDER_ID).map_err(|error| {
            DirectHttpError::InvalidResponse {
                url: "<config>".to_owned(),
                detail: format!("could not build the provider id: {error}"),
            }
        })?;

        Ok(Self {
            id,
            client,
            trust: config.trust,
            trust_store: config.trust_store,
        })
    }

    /// Builds a provider with launcher defaults.
    pub fn with_defaults() -> Result<Self, DirectHttpError> {
        Self::new(DirectHttpConfig::default())
    }

    /// Move the provider behind an `Arc` for a registry.
    pub fn into_arc(self) -> Arc<dyn ContentProvider> {
        Arc::new(self)
    }

    /// Resolves a URL without caller-provided metadata.
    pub async fn resolve_url(&self, value: &str) -> Result<DirectMetadata, DirectHttpError> {
        self.resolve_url_with(value, &ProvidedMetadata::default())
            .await
    }

    /// Resolves a URL and preserves metadata the caller already holds.
    pub async fn resolve_url_with(
        &self,
        value: &str,
        provided: &ProvidedMetadata,
    ) -> Result<DirectMetadata, DirectHttpError> {
        let url = Url::parse(value).map_err(|source| DirectHttpError::InvalidUrl {
            value: value.to_owned(),
            source,
        })?;

        let head = self
            .follow(url.clone(), reqwest::Method::HEAD, false)
            .await?;
        if head.response.status().is_success() {
            return Self::finish(head, provided);
        }
        if matches!(head.response.status().as_u16(), 405 | 501) {
            let get = self.follow(url, reqwest::Method::GET, true).await?;
            let status = get.response.status().as_u16();
            if get.response.status().is_success() || status == 416 {
                return Self::finish(get, provided);
            }
            return Err(status_error(get.response, get.url));
        }
        Err(status_error(head.response, head.url))
    }

    async fn follow(
        &self,
        mut current: Url,
        method: reqwest::Method,
        range_probe: bool,
    ) -> Result<Probe, DirectHttpError> {
        let mut redirects = 0u32;
        let mut visited: Vec<String> = vec![current.host_str().unwrap_or_default().to_owned()];
        loop {
            let provenance = SourceProvenance::new(current.clone(), SourceKind::DirectHttp)
                .with_redirects(redirects);
            let trust = self.trust.evaluate(&provenance, &self.trust_store)?;

            let mut request = self.client.request(method.clone(), current.clone());
            if range_probe {
                request = request.header(RANGE, "bytes=0-0");
            }
            let response = request
                .send()
                .await
                .map_err(|source| DirectHttpError::Network {
                    url: redacted_url(&current),
                    source,
                })?;

            if response.status().is_redirection() {
                let location = response
                    .headers()
                    .get(LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned)
                    .ok_or_else(|| DirectHttpError::RedirectWithoutLocation {
                        url: redacted_url(&current),
                    })?;
                if redirects >= self.trust.max_redirects {
                    return Err(DirectHttpError::TooManyRedirects {
                        url: redacted_url(&current),
                        max: self.trust.max_redirects,
                    });
                }
                let next =
                    current
                        .join(&location)
                        .map_err(|source| DirectHttpError::InvalidUrl {
                            value: location.clone(),
                            source,
                        })?;
                let next_host = next.host_str().unwrap_or_default().to_owned();
                // a public artifact URL may not redirect into the machine or
                // the LAN; that is the SSRF escalation the trust gate exists
                // for, and a redirect hop is where it usually happens.
                // link-local (cloud metadata) is refused even from loopback.
                if launcher_utils::is_link_local_host(&next_host)
                    || redirect_enters_local(&visited, &next_host)
                {
                    return Err(DirectHttpError::Trust(TrustViolation::BlockedHost {
                        host: next_host,
                    }));
                }
                visited.push(next_host);
                current = next;
                redirects += 1;
                continue;
            }

            return Ok(Probe {
                response,
                url: current,
                redirects,
                trust,
            });
        }
    }

    fn finish(
        probe: Probe,
        provided: &ProvidedMetadata,
    ) -> Result<DirectMetadata, DirectHttpError> {
        let headers = probe.response.headers();
        let content_range = headers
            .get(CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            .and_then(content_range_size);
        let content_length = headers
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok());
        let size = content_range.or(content_length).or(provided.expected_size);

        let header_name = headers
            .get(CONTENT_DISPOSITION)
            .and_then(|value| value.to_str().ok())
            .and_then(content_disposition_filename)
            .map(|name| sanitize_file_name(&name))
            .filter(|name| !name.is_empty());
        let filename = header_name
            .or_else(|| file_name_from_path(&probe.url))
            .unwrap_or_else(|| "download".to_owned());

        Ok(DirectMetadata {
            final_url: probe.url,
            filename,
            size,
            content_type: header_string(headers, CONTENT_TYPE),
            etag: header_string(headers, ETAG),
            last_modified: header_string(headers, LAST_MODIFIED),
            hashes: provided.hashes.clone(),
            redirects: probe.redirects,
            trust: probe.trust,
        })
    }
}

impl From<DirectHttpError> for ProviderError {
    fn from(error: DirectHttpError) -> Self {
        let provider = crate::error::PROVIDER_ID.to_owned();
        match error {
            DirectHttpError::InvalidUrl { .. } => ProviderError::InvalidResponse {
                provider,
                message: "the direct URL is not a valid URL".to_owned(),
            },
            DirectHttpError::Trust(violation) => ProviderError::InvalidResponse {
                provider,
                message: format!("source rejected by the trust policy: {violation}"),
            },
            DirectHttpError::Network { source, .. } => ProviderError::Network {
                provider,
                message: source.without_url().to_string(),
            },
            DirectHttpError::NotFound { url } => ProviderError::NotFound {
                provider,
                kind: "file",
                id: url,
            },
            DirectHttpError::Forbidden { url } => ProviderError::InvalidResponse {
                provider,
                message: format!("HTTP 403 for `{url}`"),
            },
            DirectHttpError::Http {
                url,
                status,
                message,
            } => ProviderError::InvalidResponse {
                provider,
                message: format!("HTTP {status} for `{url}`: {message}"),
            },
            DirectHttpError::RedirectWithoutLocation { url } => ProviderError::InvalidResponse {
                provider,
                message: format!("redirect without Location from `{url}`"),
            },
            DirectHttpError::TooManyRedirects { url, max } => ProviderError::InvalidResponse {
                provider,
                message: format!("redirect limit of {max} exceeded at `{url}`"),
            },
            DirectHttpError::InvalidResponse { url, detail } => ProviderError::InvalidResponse {
                provider,
                message: format!("unusable response from `{url}`: {detail}"),
            },
            DirectHttpError::Unsupported { capability } => ProviderError::Unsupported {
                provider,
                capability,
            },
        }
    }
}

#[async_trait]
impl ContentProvider for DirectHttpProvider {
    fn id(&self) -> &ProviderId {
        &self.id
    }

    async fn search(&self, _query: &SearchQuery) -> Result<Vec<ProjectSummary>, ProviderError> {
        Err(ProviderError::Unsupported {
            provider: self.id.to_string(),
            capability: "catalog search",
        })
    }

    async fn project(&self, _project_id: &str) -> Result<ProjectSummary, ProviderError> {
        Err(ProviderError::Unsupported {
            provider: self.id.to_string(),
            capability: "project lookup",
        })
    }

    async fn versions(&self, _query: &VersionQuery) -> Result<Vec<VersionSummary>, ProviderError> {
        Err(ProviderError::Unsupported {
            provider: self.id.to_string(),
            capability: "version lookup",
        })
    }

    async fn version_files(
        &self,
        _version_id: &str,
    ) -> Result<Vec<ProviderFileRef>, ProviderError> {
        Err(ProviderError::Unsupported {
            provider: self.id.to_string(),
            capability: "version file lookup",
        })
    }

    async fn resolve_file(&self, source: &ArtifactSource) -> Result<ProviderFile, ProviderError> {
        self.resolve_file_with(source, &ProvidedMetadata::default())
            .await
    }

    async fn resolve_file_with(
        &self,
        source: &ArtifactSource,
        provided: Option<&ProvidedArtifact>,
    ) -> Result<ProviderFile, ProviderError> {
        let metadata = provided.map(ProvidedMetadata::from).unwrap_or_default();
        DirectHttpProvider::resolve_file_with(self, source, &metadata).await
    }
}

impl DirectHttpProvider {
    /// Resolves a direct source while preserving hashes and an expected size the
    /// caller already has.
    pub async fn resolve_file_with(
        &self,
        source: &ArtifactSource,
        provided: &ProvidedMetadata,
    ) -> Result<ProviderFile, ProviderError> {
        let ArtifactSource::Direct { url } = source else {
            return Err(ProviderError::Unsupported {
                provider: self.id.to_string(),
                capability: "a non-direct artifact source",
            });
        };
        let metadata = self
            .resolve_url_with(url, provided)
            .await
            .map_err(ProviderError::from)?;
        Ok(ProviderFile {
            provider: self.id.clone(),
            project: ProjectRef {
                project_id: url.clone(),
                slug: None,
                title: metadata.filename.clone(),
                authors: Vec::new(),
                license: None,
                project_url: Some(metadata.final_url.to_string()),
            },
            version: VersionRef {
                version_id: metadata.final_url.to_string(),
                version_number: "direct".to_owned(),
                channel: pack_core::ReleaseChannel::Stable,
                game_versions: Vec::new(),
                loaders: Vec::new(),
            },
            file_id: metadata.final_url.to_string(),
            filename: metadata.filename,
            // 0 means the server did not declare a Content-Length; the lock
            // fills the real size after the download manager verifies the bytes
            size: metadata.size.unwrap_or(0),
            hashes: metadata.hashes,
            distribution_allowed: true,
            url: Some(metadata.final_url.to_string()),
            local_path: None,
            side: Side::Both,
        })
    }
}

/// Registers a direct HTTP provider in `registry`.
pub fn register_direct_http(
    registry: &mut ProviderRegistry,
    provider: DirectHttpProvider,
) -> Result<(), ProviderError> {
    registry
        .register(provider.into_arc())
        .map_err(|error| ProviderError::InvalidResponse {
            provider: crate::error::PROVIDER_ID.to_owned(),
            message: format!("registration failed: {error}"),
        })
}

/// Registers a direct HTTP provider with default configuration.
pub fn register_default_direct_http(registry: &mut ProviderRegistry) -> Result<(), ProviderError> {
    register_direct_http(registry, DirectHttpProvider::with_defaults()?)
}

/// Whether a redirect chain that already visited `visited` may enter `next`.
///
/// Kept as a named helper so the decision is testable without a network hop.
fn redirect_enters_local(visited: &[String], next: &str) -> bool {
    launcher_utils::redirect_enters_local(visited.iter().map(String::as_str), next)
}

struct Probe {
    response: reqwest::Response,
    url: Url,
    redirects: u32,
    trust: TrustReport,
}

fn status_error(response: reqwest::Response, url: Url) -> DirectHttpError {
    let status = response.status().as_u16();
    match status {
        404 => DirectHttpError::NotFound {
            url: redacted_url(&url),
        },
        403 => DirectHttpError::Forbidden {
            url: redacted_url(&url),
        },
        _ => DirectHttpError::Http {
            url: redacted_url(&url),
            status,
            message: "metadata probe failed".to_owned(),
        },
    }
}

fn file_name_from_path(url: &Url) -> Option<String> {
    let segment = url.path_segments()?.rfind(|part| !part.is_empty())?;
    let decoded = percent_decode_str(segment).decode_utf8().ok()?;
    let sanitized = sanitize_file_name(&decoded);
    if sanitized.is_empty() || sanitized == "_" {
        None
    } else {
        Some(sanitized)
    }
}

fn header_string(
    headers: &reqwest::header::HeaderMap,
    name: reqwest::header::HeaderName,
) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
        .filter(|value| !value.is_empty())
}

fn build_proxy(raw: &Option<String>) -> Result<Option<reqwest::Proxy>, DirectHttpError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let url = validate_proxy_url(raw)?;
    let proxy =
        reqwest::Proxy::all(url.as_str()).map_err(|error| DirectHttpError::InvalidResponse {
            url: "<config>".to_owned(),
            detail: format!(
                "could not configure the direct-http proxy: {}",
                error.without_url()
            ),
        })?;
    Ok(Some(proxy))
}

fn validate_proxy_url(raw: &str) -> Result<Url, DirectHttpError> {
    let url = Url::parse(raw).map_err(|_| DirectHttpError::InvalidResponse {
        url: "<config>".to_owned(),
        detail: "proxy URL is not a valid absolute URL".to_owned(),
    })?;
    if !matches!(url.scheme(), "http" | "https" | "socks5h" | "socks5") {
        return Err(DirectHttpError::InvalidResponse {
            url: "<config>".to_owned(),
            detail: "proxy URL must use http, https, socks5h or socks5".to_owned(),
        });
    }
    if url.host().is_none() {
        return Err(DirectHttpError::InvalidResponse {
            url: "<config>".to_owned(),
            detail: "proxy URL must name a host".to_owned(),
        });
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(DirectHttpError::InvalidResponse {
            url: "<config>".to_owned(),
            detail: "proxy URL must not contain a query or fragment".to_owned(),
        });
    }
    Ok(url)
}

fn redact_proxy(raw: &str) -> String {
    match Url::parse(raw) {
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

#[cfg(test)]
mod tests {
    use super::{DirectHttpConfig, DirectHttpError, DirectHttpProvider, redirect_enters_local};

    #[test]
    fn redirect_from_a_public_host_into_local_space_is_blocked() {
        let public = vec!["cdn.example.net".to_owned()];
        assert!(redirect_enters_local(&public, "127.0.0.1"));
        assert!(redirect_enters_local(&public, "10.0.0.5"));
        assert!(redirect_enters_local(&public, "169.254.169.254"));
        assert!(!redirect_enters_local(&public, "mirror.example.net"));

        // a chain that started on loopback may keep using loopback, but the
        // link-local check is unconditional at the call site
        let local = vec!["127.0.0.1".to_owned()];
        assert!(!redirect_enters_local(&local, "127.0.0.1"));
    }

    #[test]
    fn proxy_is_validated_and_redacted() {
        let config = DirectHttpConfig {
            proxy: Some("http://user:secret@proxy.example:8080".to_owned()),
            ..DirectHttpConfig::default()
        };
        let rendered = format!("{config:?}");
        assert!(!rendered.contains("secret"));
        assert!(rendered.contains("http://proxy.example:8080"));

        let error = DirectHttpProvider::new(DirectHttpConfig {
            proxy: Some("ftp://proxy.example".to_owned()),
            ..DirectHttpConfig::default()
        })
        .expect_err("ftp proxy must be rejected");
        assert!(matches!(error, DirectHttpError::InvalidResponse { .. }));

        DirectHttpProvider::new(DirectHttpConfig {
            proxy: Some("socks5h://127.0.0.1:1080".to_owned()),
            ..DirectHttpConfig::default()
        })
        .expect("socks5h proxy is supported");
    }
}
