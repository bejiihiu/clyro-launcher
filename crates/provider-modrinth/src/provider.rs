//! `ContentProvider` implementation and the public provider facade.
//!
//! The facade owns the client and the provider id, maps Modrinth wire objects
//! into the format-neutral provider contract, and translates every transport
//! error into a [`ProviderError`]. Read and write are separate: publishing is
//! reached through [`crate::publish::PublishClient`], never through the trait.

use std::sync::Arc;

use async_trait::async_trait;
use credential_store::CredentialStore;
use pack_core::{ArtifactHashes, ArtifactSource, LoaderType, ReleaseChannel, Side};
use pack_resolver::{
    ContentProvider, ProjectRef, ProjectSummary, ProjectType, ProvidedArtifact, ProviderDependency,
    ProviderDependencyKind, ProviderError, ProviderFile, ProviderFileRef, ProviderId,
    ProviderRegistry, SearchQuery, VersionQuery, VersionRef, VersionSummary, check_provided,
};

use crate::client::{ModrinthClient, SearchPage, VersionFilters};
use crate::error::ModrinthError;
use crate::models::{Dependency, Environment, Project, SearchHit, Version, VersionFile};
use crate::publish::PublishClient;

/// The Modrinth content provider.
#[derive(Debug, Clone)]
pub struct ModrinthProvider {
    id: ProviderId,
    client: ModrinthClient,
}

impl ModrinthProvider {
    /// Builds a provider around an existing client.
    pub fn new(client: ModrinthClient) -> Result<Self, ModrinthError> {
        let id = ProviderId::new(crate::error::PROVIDER_ID).map_err(|error| {
            ModrinthError::Registration {
                message: error.to_string(),
            }
        })?;
        Ok(Self { id, client })
    }

    /// Builds a provider with the launcher's default HTTP configuration.
    pub fn with_defaults() -> Result<Self, ModrinthError> {
        Self::new(ModrinthClient::with_defaults()?)
    }

    /// Borrow the read client for tag lists or a paged search.
    pub fn client(&self) -> &ModrinthClient {
        &self.client
    }

    /// Build the explicit write client for this provider's HTTP configuration.
    pub fn publish_client(
        &self,
        credentials: Arc<dyn CredentialStore>,
    ) -> Result<PublishClient, ModrinthError> {
        PublishClient::new(self.client.clone(), credentials)
    }

    /// Move the facade behind an `Arc` for a registry.
    pub fn into_arc(self) -> Arc<dyn ContentProvider> {
        Arc::new(self)
    }
}

/// Registers a Modrinth provider built from `client` in `registry`.
pub fn register_modrinth(
    registry: &mut ProviderRegistry,
    client: ModrinthClient,
) -> Result<(), ModrinthError> {
    let provider = ModrinthProvider::new(client)?;
    registry
        .register(provider.into_arc())
        .map_err(|error| ModrinthError::Registration {
            message: error.to_string(),
        })
}

/// Registers a Modrinth provider using the default HTTP configuration.
pub fn register_default_modrinth(registry: &mut ProviderRegistry) -> Result<(), ModrinthError> {
    register_modrinth(registry, ModrinthClient::with_defaults()?)
}

impl From<ModrinthError> for ProviderError {
    fn from(error: ModrinthError) -> Self {
        let provider = crate::error::PROVIDER_ID.to_owned();
        match error {
            ModrinthError::AuthRequired { .. } => ProviderError::AuthRequired { provider },
            ModrinthError::RateLimited {
                retry_after_secs, ..
            } => ProviderError::RateLimited {
                provider,
                retry_after_secs,
            },
            ModrinthError::NotFound { kind, id } => ProviderError::NotFound { provider, kind, id },
            ModrinthError::Network { source, .. } => ProviderError::Network {
                provider,
                // drop the URL: signed query strings must never reach a log
                message: source.without_url().to_string(),
            },
            ModrinthError::Parse { source, .. } => ProviderError::InvalidResponse {
                provider,
                message: format!("invalid JSON: {source}"),
            },
            ModrinthError::Api { status, message } => ProviderError::InvalidResponse {
                provider,
                message: format!("HTTP {status}: {message}"),
            },
            ModrinthError::BodyTooLarge { size, limit, .. } => ProviderError::InvalidResponse {
                provider,
                message: format!("response body is {size} bytes, over the {limit} byte limit"),
            },
            ModrinthError::InvalidRequest { detail } => ProviderError::InvalidResponse {
                provider,
                message: format!("invalid request: {detail}"),
            },
            ModrinthError::Credential { message } => ProviderError::InvalidResponse {
                provider,
                message: format!("credentials unavailable: {message}"),
            },
            ModrinthError::Registration { message } => ProviderError::InvalidResponse {
                provider,
                message: format!("registration failed: {message}"),
            },
            ModrinthError::Unsupported { capability } => ProviderError::Unsupported {
                provider,
                capability,
            },
        }
    }
}

#[async_trait]
impl ContentProvider for ModrinthProvider {
    fn id(&self) -> &ProviderId {
        &self.id
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<ProjectSummary>, ProviderError> {
        let page = SearchPage {
            offset: 0,
            limit: query.limit,
            index: crate::client::SearchIndex::Relevance,
        };
        let result = self
            .client
            .search(query, page)
            .await
            .map_err(ProviderError::from)?;
        Ok(result
            .hits
            .iter()
            .map(|hit| summary_from_hit(&self.id, hit))
            .collect())
    }

    async fn project(&self, project_id: &str) -> Result<ProjectSummary, ProviderError> {
        let project = self
            .client
            .project(project_id)
            .await
            .map_err(ProviderError::from)?;
        Ok(summary_from_project(&self.id, &project))
    }

    async fn versions(&self, query: &VersionQuery) -> Result<Vec<VersionSummary>, ProviderError> {
        let filters = VersionFilters {
            game_version: query.game_version.clone(),
            loader: query.loader,
        };
        let versions = self
            .client
            .project_versions(&query.project_id, &filters)
            .await
            .map_err(ProviderError::from)?;
        Ok(versions
            .iter()
            .map(|version| summary_from_version(&self.id, version))
            .collect())
    }

    async fn version_files(&self, version_id: &str) -> Result<Vec<ProviderFileRef>, ProviderError> {
        let version = self
            .client
            .version(version_id)
            .await
            .map_err(ProviderError::from)?;
        Ok(version
            .files
            .iter()
            .map(|file| file_ref(&version, file))
            .collect())
    }

    async fn resolve_file(&self, source: &ArtifactSource) -> Result<ProviderFile, ProviderError> {
        let ArtifactSource::Modrinth {
            project_id,
            version_id,
            file_id,
        } = source
        else {
            return Err(ProviderError::Unsupported {
                provider: self.id.to_string(),
                capability: "a non-Modrinth artifact source",
            });
        };

        let version = self
            .client
            .version(version_id)
            .await
            .map_err(ProviderError::from)?;
        let file = select_file(&version, file_id).ok_or_else(|| ProviderError::NotFound {
            provider: self.id.to_string(),
            kind: "file",
            id: file_id.clone(),
        })?;
        if file.url.trim().is_empty() {
            return Err(ProviderError::DistributionDenied {
                provider: self.id.to_string(),
                project: version.project_id.clone(),
                file: file_id.clone(),
            });
        }

        // the version id is authoritative; the caller's project id may be a slug
        let project = self
            .client
            .project(&version.project_id)
            .await
            .map_err(ProviderError::from)?;
        if !project_id.is_empty()
            && project_id != &project.id
            && project.slug.as_str() != project_id.as_str()
        {
            tracing::debug!(
                requested_project = %project_id,
                resolved_project = %project.id,
                version = %version_id,
                "modrinth source project id did not match the version owner"
            );
        }

        Ok(ProviderFile {
            provider: self.id.clone(),
            project: project_ref(&self.id, &project),
            version: version_ref(&version),
            file_id: file_id.clone(),
            filename: file.effective_name().to_owned(),
            size: file.size,
            hashes: file_hashes(file),
            distribution_allowed: true,
            url: Some(file.url.clone()),
            local_path: None,
            side: side_of(&version),
        })
    }

    async fn resolve_file_with(
        &self,
        source: &ArtifactSource,
        provided: Option<&ProvidedArtifact>,
    ) -> Result<ProviderFile, ProviderError> {
        let file = self.resolve_file(source).await?;
        if let Some(provided) = provided
            && let Err(reason) = check_provided(&file, provided)
        {
            return Err(ProviderError::InvalidResponse {
                provider: self.id.to_string(),
                message: reason,
            });
        }
        Ok(file)
    }
}

/// Pick the file a source points at.
///
/// Modrinth file objects have no id of their own today, so the pack source's
/// `file_id` may be a filename, a SHA-1/SHA-512 digest or the last URL segment.
/// The first match wins; a version with exactly one file can leave it empty.
fn select_file<'a>(version: &'a Version, file_id: &str) -> Option<&'a VersionFile> {
    if file_id.is_empty() {
        return version.files.first();
    }
    if file_id.eq_ignore_ascii_case("primary") {
        return version
            .files
            .iter()
            .find(|file| file.primary)
            .or_else(|| version.files.first());
    }
    version.files.iter().find(|file| {
        file.effective_name() == file_id
            || hash_matches(file.hashes.sha1.as_deref(), file_id)
            || hash_matches(file.hashes.sha512.as_deref(), file_id)
            || hash_matches(file.hashes.sha256.as_deref(), file_id)
            || file.url.rsplit('/').next() == Some(file_id)
    })
}

fn hash_matches(published: Option<&str>, candidate: &str) -> bool {
    published.is_some_and(|value| value.eq_ignore_ascii_case(candidate))
}

fn file_hashes(file: &VersionFile) -> ArtifactHashes {
    ArtifactHashes {
        sha256: file.hashes.sha256.clone(),
        sha1: file.hashes.sha1.clone(),
        sha512: file.hashes.sha512.clone(),
    }
}

fn side_of(version: &Version) -> Side {
    version
        .environment
        .as_ref()
        .map_or(Side::Both, Environment::side)
}

fn file_ref(version: &Version, file: &VersionFile) -> ProviderFileRef {
    ProviderFileRef {
        file_id: file.effective_name().to_owned(),
        filename: file.effective_name().to_owned(),
        size: file.size,
        hashes: file_hashes(file),
        // Modrinth only exposes publicly downloadable files through the API
        distribution_allowed: true,
        primary: file.primary,
        side: Some(side_of(version)),
    }
}

fn summary_from_hit(provider: &ProviderId, hit: &SearchHit) -> ProjectSummary {
    ProjectSummary {
        provider: provider.clone(),
        project_id: hit.project_id.clone(),
        slug: non_empty(&hit.slug),
        title: hit.title.clone(),
        project_type: project_type_from_wire(&hit.project_type),
        authors: non_empty(&hit.author).into_iter().collect(),
        license: hit.license.clone().filter(|value| !value.is_empty()),
        project_url: project_url(provider, &hit.slug, &hit.project_type, &hit.project_id),
        game_versions: hit.versions.clone(),
        loaders: loaders_from_wire(
            hit.categories
                .iter()
                .chain(hit.display_categories.iter())
                .map(String::as_str),
        ),
    }
}

fn summary_from_project(provider: &ProviderId, project: &Project) -> ProjectSummary {
    ProjectSummary {
        provider: provider.clone(),
        project_id: project.id.clone(),
        slug: non_empty(&project.slug),
        title: project.title.clone(),
        project_type: project_type_from_wire(&project.project_type),
        // the project endpoint does not expose member names; only search does
        authors: Vec::new(),
        license: project
            .license
            .as_ref()
            .map(|license| license.id.clone())
            .filter(|value| !value.is_empty()),
        project_url: project_url(provider, &project.slug, &project.project_type, &project.id),
        game_versions: project.game_versions.clone(),
        loaders: loaders_from_wire(project.loaders.iter().map(String::as_str)),
    }
}

fn summary_from_version(provider: &ProviderId, version: &Version) -> VersionSummary {
    VersionSummary {
        provider: provider.clone(),
        project_id: version.project_id.clone(),
        version_id: version.id.clone(),
        version_number: version.version_number.clone(),
        channel: channel_from_wire(&version.version_type),
        game_versions: version.game_versions.clone(),
        loaders: loaders_from_wire(version.loaders.iter().map(String::as_str)),
        dependencies: version.dependencies.iter().map(dependency).collect(),
        files: version
            .files
            .iter()
            .map(|file| file_ref(version, file))
            .collect(),
    }
}

fn version_ref(version: &Version) -> VersionRef {
    VersionRef {
        version_id: version.id.clone(),
        version_number: version.version_number.clone(),
        channel: channel_from_wire(&version.version_type),
        game_versions: version.game_versions.clone(),
        loaders: loaders_from_wire(version.loaders.iter().map(String::as_str)),
    }
}

fn project_ref(provider: &ProviderId, project: &Project) -> ProjectRef {
    ProjectRef {
        project_id: project.id.clone(),
        slug: non_empty(&project.slug),
        title: project.title.clone(),
        authors: Vec::new(),
        license: project
            .license
            .as_ref()
            .map(|license| license.id.clone())
            .filter(|value| !value.is_empty()),
        project_url: project_url(provider, &project.slug, &project.project_type, &project.id),
    }
}

fn dependency(dependency: &Dependency) -> ProviderDependency {
    ProviderDependency {
        project_id: dependency.project_id.clone(),
        version_id: dependency.version_id.clone(),
        kind: dependency_kind(&dependency.dependency_type),
        name: dependency.file_name.clone(),
    }
}

fn dependency_kind(value: &str) -> ProviderDependencyKind {
    match value {
        "required" => ProviderDependencyKind::Required,
        "incompatible" => ProviderDependencyKind::Incompatible,
        "embedded" => ProviderDependencyKind::Embedded,
        // unknown and optional both stay non-mandatory, which is the safe default
        _ => ProviderDependencyKind::Optional,
    }
}

fn channel_from_wire(value: &str) -> ReleaseChannel {
    match value {
        "release" => ReleaseChannel::Stable,
        "beta" => ReleaseChannel::Beta,
        "alpha" => ReleaseChannel::Alpha,
        other => other
            .parse::<ReleaseChannel>()
            .unwrap_or(ReleaseChannel::Development),
    }
}

fn project_type_from_wire(value: &str) -> ProjectType {
    match value {
        "mod" => ProjectType::Mod,
        "modpack" => ProjectType::Modpack,
        "resourcepack" => ProjectType::ResourcePack,
        "shader" | "shaderpack" => ProjectType::ShaderPack,
        "datapack" | "data_pack" => ProjectType::Datapack,
        _ => ProjectType::Other,
    }
}

fn loaders_from_wire<'a>(values: impl Iterator<Item = &'a str>) -> Vec<LoaderType> {
    let mut loaders = Vec::new();
    for value in values {
        if let Some(loader) = loader_from_wire(value)
            && !loaders.contains(&loader)
        {
            loaders.push(loader);
        }
    }
    loaders
}

fn loader_from_wire(value: &str) -> Option<LoaderType> {
    match value {
        "minecraft" | "vanilla" => Some(LoaderType::Vanilla),
        "fabric" => Some(LoaderType::Fabric),
        "quilt" => Some(LoaderType::Quilt),
        "forge" => Some(LoaderType::Forge),
        "neoforge" => Some(LoaderType::NeoForge),
        _ => None,
    }
}

fn project_url(provider: &ProviderId, slug: &str, project_type: &str, id: &str) -> Option<String> {
    if provider.as_str() != crate::error::PROVIDER_ID {
        return None;
    }
    let kind = match project_type {
        "mod" => "mod",
        "modpack" => "modpack",
        "resourcepack" => "resourcepack",
        "shader" | "shaderpack" => "shader",
        "datapack" | "data_pack" => "datapack",
        _ => "project",
    };
    let key = if slug.is_empty() { id } else { slug };
    Some(format!("https://modrinth.com/{kind}/{key}"))
}

fn non_empty(value: &str) -> Option<String> {
    if value.is_empty() {
        None
    } else {
        Some(value.to_owned())
    }
}
