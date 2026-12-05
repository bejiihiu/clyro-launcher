//! The `ContentProvider` implementation.

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use credential_store::{CredentialId, CredentialStore, Secret};
use launcher_utils::constant_time_eq_hex;
use pack_core::{ArtifactHashes, ArtifactSource, ReleaseChannel, Side};
use pack_resolver::{
    ContentProvider, ProjectRef, ProjectSummary, ProvidedArtifact, ProviderError, ProviderFile,
    ProviderFileRef, ProviderId, ProviderRegistry, SearchQuery, VersionQuery, VersionRef,
    VersionSummary,
};
use url::Url;

use crate::config::{ArtifactStoreConfig, StoreConfig};
use crate::error::ArtifactStoreError;
use crate::http::{bearer_header, join_object_url};
use crate::local;
use crate::object::{join_object_key, validate_object_key};
use crate::s3::{S3Credentials, S3Signer};

/// A resolved HTTP request, including the optional bearer header.
///
/// The lock stores only [`Self::url`]. Callers that fetch immediately can use
/// [`Self::authorization_header`]; the value is a [`Secret`], so it cannot be
/// printed or serialized by accident.
#[derive(Debug)]
pub struct HttpArtifact {
    /// Final object URL.
    pub url: Url,
    /// `Authorization` header, when the store has a bearer credential.
    pub authorization: Option<Secret>,
}

impl HttpArtifact {
    /// Header value to send, if any.
    pub fn authorization_header(&self) -> Option<&str> {
        self.authorization.as_ref().map(Secret::expose)
    }
}

/// Resolves `ArtifactSource::ArtifactStore` against named stores.
pub struct ArtifactStoreProvider {
    id: ProviderId,
    config: ArtifactStoreConfig,
    credentials: Arc<dyn CredentialStore>,
    /// Header-only probe client for HTTP stores that need a size.
    client: reqwest::Client,
}

impl ArtifactStoreProvider {
    /// Builds a provider from a validated config and a credential backend.
    pub fn new(
        config: ArtifactStoreConfig,
        credentials: Arc<dyn CredentialStore>,
    ) -> Result<Self, ArtifactStoreError> {
        config.validate()?;
        let id = ProviderId::new(crate::PROVIDER_ID).map_err(|error| {
            ArtifactStoreError::InvalidConfig {
                detail: format!("provider id is invalid: {error}"),
            }
        })?;
        let client = {
            let mut builder = reqwest::Client::builder()
                .connect_timeout(std::time::Duration::from_secs(10))
                .timeout(std::time::Duration::from_secs(30));
            if let Some(raw) = &config.proxy {
                let url = crate::config::validate_proxy_url(raw)?;
                let proxy = reqwest::Proxy::all(url.as_str()).map_err(|error| {
                    ArtifactStoreError::InvalidConfig {
                        detail: format!(
                            "could not configure the artifact-store proxy: {}",
                            error.without_url()
                        ),
                    }
                })?;
                builder = builder.proxy(proxy);
            }
            builder
                .build()
                .map_err(|error| ArtifactStoreError::InvalidConfig {
                    detail: format!("could not build the artifact-store probe client: {error}"),
                })?
        };
        Ok(Self {
            id,
            config,
            credentials,
            client,
        })
    }

    /// Provider id (`artifact-store`).
    pub fn provider_id(&self) -> &ProviderId {
        &self.id
    }

    /// Configured store names.
    pub fn store_names(&self) -> impl Iterator<Item = &str> {
        self.config.names()
    }

    /// Resolves a source and preserves caller-provided metadata.
    ///
    /// This is the typed form of [`ContentProvider::resolve_file_with`]: callers
    /// that need an [`ArtifactStoreError`] use it directly, while the trait maps it
    /// into a [`ProviderError`].
    pub async fn resolve_file_provided(
        &self,
        source: &ArtifactSource,
        provided: Option<&ProvidedArtifact>,
    ) -> Result<ProviderFile, ArtifactStoreError> {
        let ArtifactSource::ArtifactStore { store, object } = source else {
            return Err(ArtifactStoreError::InvalidConfig {
                detail: "artifact-store provider only handles artifact_store sources".to_owned(),
            });
        };
        validate_object_key(object)?;
        let config = self
            .config
            .store(store)
            .ok_or_else(|| ArtifactStoreError::UnknownStore {
                store: store.clone(),
            })?;
        let expected_size = provided.and_then(|provided| provided.size);
        let expected_hashes = provided.map(|provided| &provided.hashes);

        match config {
            StoreConfig::Local { root } => {
                let local = local::resolve(store, root, object).await?;
                if let Some(expected) = expected_hashes.and_then(ArtifactHashes::sha256)
                    && !constant_time_eq_hex(expected, &local.sha256)
                {
                    return Err(ArtifactStoreError::Denied {
                        store: store.clone(),
                        object: object.clone(),
                        reason: "file SHA-256 does not match the expected value".to_owned(),
                    });
                }
                if let Some(expected) = expected_size
                    && expected != local.size
                {
                    return Err(ArtifactStoreError::Denied {
                        store: store.clone(),
                        object: object.clone(),
                        reason: format!(
                            "file size {} does not match the expected {expected}",
                            local.size
                        ),
                    });
                }
                Ok(self.local_file(store, object, &local))
            }
            StoreConfig::Http { base_url, bearer } => {
                let base =
                    Url::parse(base_url).map_err(|error| ArtifactStoreError::InvalidConfig {
                        detail: format!("store `{store}`: baseUrl is not a URL: {error}"),
                    })?;
                let url = join_object_url(store, &base, object)?;
                let authorization = match bearer {
                    Some(id) => {
                        let token = self.read_credential(store, id).await?;
                        Some(Secret::new(bearer_header(store, token.expose())?))
                    }
                    None => None,
                };
                // The lock carries only the URL; the header is returned through
                // `resolve_http_request` for an immediate fetch.
                if authorization.is_some() {
                    tracing::debug!(
                        store,
                        object,
                        "http store uses a bearer token; resolve_http_request carries it"
                    );
                }
                let size = match expected_size {
                    Some(size) => size,
                    // A static host is the only size source here; a failed probe
                    // leaves the size unknown (0) instead of inventing a value.
                    None => self
                        .probe_http_size(store, &url, authorization.as_ref())
                        .await
                        .unwrap_or(0),
                };
                Ok(remote_file(
                    &self.id,
                    store,
                    object,
                    url,
                    size,
                    expected_hashes.cloned().unwrap_or_default(),
                ))
            }
            StoreConfig::S3 {
                endpoint,
                region,
                bucket,
                base_prefix,
                path_style,
                credentials,
                presign_ttl_secs,
            } => {
                let key = join_object_key(base_prefix.as_deref(), object);
                let secret = self.read_credential(store, credentials).await?;
                let credentials = S3Credentials::from_json(store, secret.expose())?;
                let signer = S3Signer::build(
                    store,
                    endpoint,
                    region,
                    bucket,
                    *path_style,
                    *presign_ttl_secs,
                    self.config.proxy.as_deref(),
                    &credentials,
                )?;
                let url = signer.presign_get(&key).await?;
                let size = match expected_size {
                    Some(size) => size,
                    None => match signer.head_size(&key).await {
                        Ok(size) => size,
                        Err(error) => {
                            tracing::debug!(store, object, %error, "S3 HEAD did not return a size");
                            0
                        }
                    },
                };
                Ok(remote_file(
                    &self.id,
                    store,
                    object,
                    url,
                    size,
                    expected_hashes.cloned().unwrap_or_default(),
                ))
            }
        }
    }

    /// Header-only size probe for a static HTTP store.
    async fn probe_http_size(
        &self,
        store: &str,
        url: &Url,
        authorization: Option<&Secret>,
    ) -> Option<u64> {
        let mut request = self.client.head(url.clone());
        if let Some(authorization) = authorization {
            request = request.header(reqwest::header::AUTHORIZATION, authorization.expose());
        }
        let response = request.send().await.ok()?;
        if !response.status().is_success() {
            tracing::debug!(store, %url, status = response.status().as_u16(), "HEAD probe failed");
            return None;
        }
        response
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok())
    }

    /// Resolves an HTTP store into a URL plus its optional bearer header.
    pub async fn resolve_http_request(
        &self,
        store: &str,
        object: &str,
    ) -> Result<HttpArtifact, ArtifactStoreError> {
        validate_object_key(object)?;
        let config = self
            .config
            .store(store)
            .ok_or_else(|| ArtifactStoreError::UnknownStore {
                store: store.to_owned(),
            })?;
        let StoreConfig::Http { base_url, bearer } = config else {
            return Err(ArtifactStoreError::InvalidConfig {
                detail: format!("store `{store}` is not an HTTP store"),
            });
        };
        let base = Url::parse(base_url).map_err(|error| ArtifactStoreError::InvalidConfig {
            detail: format!("store `{store}`: baseUrl is not a URL: {error}"),
        })?;
        let url = join_object_url(store, &base, object)?;
        let authorization = match bearer {
            Some(id) => {
                let token = self.read_credential(store, id).await?;
                Some(Secret::new(bearer_header(store, token.expose())?))
            }
            None => None,
        };
        Ok(HttpArtifact { url, authorization })
    }

    fn local_file(&self, store: &str, object: &str, local: &local::LocalObject) -> ProviderFile {
        ProviderFile {
            provider: self.id.clone(),
            project: project_ref(store, object, None),
            version: version_ref(store),
            file_id: object.to_owned(),
            filename: filename_of(object),
            size: local.size,
            hashes: ArtifactHashes::from_sha256(local.sha256.clone()),
            distribution_allowed: true,
            url: None,
            local_path: Some(local.path.clone()),
            side: Side::Both,
        }
    }

    async fn read_credential(
        &self,
        store: &str,
        id_text: &str,
    ) -> Result<Secret, ArtifactStoreError> {
        let id = CredentialId::parse(id_text).map_err(|error| ArtifactStoreError::Credential {
            store: store.to_owned(),
            reason: format!("credential id is invalid: {error}"),
        })?;
        self.credentials
            .get(&id)
            .await
            .map_err(|error| ArtifactStoreError::Credential {
                store: store.to_owned(),
                reason: format!("credential lookup failed: {error}"),
            })?
            .ok_or_else(|| ArtifactStoreError::Credential {
                store: store.to_owned(),
                reason: format!("credential `{id_text}` is not stored"),
            })
    }
}

fn remote_file(
    provider: &ProviderId,
    store: &str,
    object: &str,
    url: Url,
    size: u64,
    hashes: ArtifactHashes,
) -> ProviderFile {
    let url_text = url.to_string();
    ProviderFile {
        provider: provider.clone(),
        project: project_ref(store, object, Some(url_text.clone())),
        version: version_ref(store),
        file_id: object.to_owned(),
        filename: filename_of(object),
        size,
        hashes,
        distribution_allowed: true,
        url: Some(url_text),
        local_path: None,
        side: Side::Both,
    }
}

fn project_ref(store: &str, object: &str, url: Option<String>) -> ProjectRef {
    ProjectRef {
        project_id: format!("{store}:{object}"),
        slug: None,
        title: filename_of(object),
        authors: Vec::new(),
        license: None,
        project_url: url,
    }
}

fn version_ref(store: &str) -> VersionRef {
    VersionRef {
        version_id: "store".to_owned(),
        version_number: store.to_owned(),
        channel: ReleaseChannel::Stable,
        game_versions: Vec::new(),
        loaders: Vec::new(),
    }
}

fn filename_of(object: &str) -> String {
    object
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(object)
        .to_owned()
}

#[async_trait]
impl ContentProvider for ArtifactStoreProvider {
    fn id(&self) -> &ProviderId {
        &self.id
    }

    async fn search(&self, _query: &SearchQuery) -> Result<Vec<ProjectSummary>, ProviderError> {
        Err(unsupported(self, "search"))
    }

    async fn project(&self, _project_id: &str) -> Result<ProjectSummary, ProviderError> {
        Err(unsupported(self, "project"))
    }

    async fn versions(&self, _query: &VersionQuery) -> Result<Vec<VersionSummary>, ProviderError> {
        Err(unsupported(self, "versions"))
    }

    async fn version_files(
        &self,
        _version_id: &str,
    ) -> Result<Vec<ProviderFileRef>, ProviderError> {
        Err(unsupported(self, "version_files"))
    }

    async fn resolve_file(&self, source: &ArtifactSource) -> Result<ProviderFile, ProviderError> {
        self.resolve_file_provided(source, None)
            .await
            .map_err(ProviderError::from)
    }

    async fn resolve_file_with(
        &self,
        source: &ArtifactSource,
        provided: Option<&ProvidedArtifact>,
    ) -> Result<ProviderFile, ProviderError> {
        self.resolve_file_provided(source, provided)
            .await
            .map_err(ProviderError::from)
    }
}

fn unsupported(provider: &ArtifactStoreProvider, capability: &'static str) -> ProviderError {
    ProviderError::Unsupported {
        provider: provider.id.to_string(),
        capability,
    }
}

/// Registers a custom provider in `registry`.
pub fn register_artifact_store(
    registry: &mut ProviderRegistry,
    provider: ArtifactStoreProvider,
) -> Result<(), ProviderError> {
    registry
        .register(Arc::new(provider))
        .map_err(|error| ProviderError::InvalidResponse {
            provider: crate::PROVIDER_ID.to_owned(),
            message: format!("registration failed: {error}"),
        })
}

/// Registers a provider from config and a credential backend.
pub fn register_default_artifact_store(
    registry: &mut ProviderRegistry,
    config: ArtifactStoreConfig,
    credentials: Arc<dyn CredentialStore>,
) -> Result<(), ProviderError> {
    let provider = ArtifactStoreProvider::new(config, credentials).map_err(ProviderError::from)?;
    register_artifact_store(registry, provider)
}

impl fmt::Debug for ArtifactStoreProvider {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ArtifactStoreProvider")
            .field("id", &self.id)
            .field("stores", &self.config.names().collect::<Vec<_>>())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filenames_are_the_last_segment() {
        assert_eq!(filename_of("packs/a.jar"), "a.jar");
        assert_eq!(filename_of("a.jar"), "a.jar");
    }
}
