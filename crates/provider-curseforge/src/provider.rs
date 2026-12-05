//! `ContentProvider` implementation and the public CurseForge facade.
//!
//! The facade owns the client and the provider id, maps CurseForge wire objects
//! into the format-neutral provider contract, and enforces the Project
//! Distribution Toggle before any download URL is handed out. Publishing and
//! uploading are not part of the read contract.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use credential_store::CredentialStore;
use launcher_utils::sanitize_file_name;
use pack_core::ArtifactSource;
use pack_resolver::{
    ContentProvider, ProjectRef, ProjectSummary, ProjectType, ProvidedArtifact, ProviderError,
    ProviderFile, ProviderFileRef, ProviderId, ProviderRegistry, SearchQuery, VersionQuery,
    VersionRef, VersionSummary, check_provided,
};
use url::Url;

use crate::client::{CurseForgeClient, FileFilters, SearchPage};
use crate::error::CurseForgeError;
use crate::models::{Mod, ModFile};

/// The CurseForge content provider.
#[derive(Debug, Clone)]
pub struct CurseForgeProvider {
    id: ProviderId,
    client: CurseForgeClient,
}

impl CurseForgeProvider {
    /// Builds a provider around an existing client.
    pub fn new(client: CurseForgeClient) -> Result<Self, CurseForgeError> {
        let id = ProviderId::new(crate::error::PROVIDER_ID).map_err(|error| {
            CurseForgeError::Registration {
                message: error.to_string(),
            }
        })?;
        Ok(Self { id, client })
    }

    /// Builds a provider with defaults and the credential store that holds the key.
    pub fn with_defaults(credentials: Arc<dyn CredentialStore>) -> Result<Self, CurseForgeError> {
        Self::new(CurseForgeClient::with_defaults(credentials)?)
    }

    /// Borrow the client for explicit paging or discovery calls.
    pub fn client(&self) -> &CurseForgeClient {
        &self.client
    }

    /// Move the facade behind an `Arc` for a registry.
    pub fn into_arc(self) -> Arc<dyn ContentProvider> {
        Arc::new(self)
    }
}

/// Registers a CurseForge provider built from `client` in `registry`.
pub fn register_curseforge(
    registry: &mut ProviderRegistry,
    client: CurseForgeClient,
) -> Result<(), CurseForgeError> {
    let provider = CurseForgeProvider::new(client)?;
    registry
        .register(provider.into_arc())
        .map_err(|error| CurseForgeError::Registration {
            message: error.to_string(),
        })
}

/// Registers a CurseForge provider with the default HTTP configuration.
pub fn register_default_curseforge(
    registry: &mut ProviderRegistry,
    credentials: Arc<dyn CredentialStore>,
) -> Result<(), CurseForgeError> {
    register_curseforge(registry, CurseForgeClient::with_defaults(credentials)?)
}

impl From<CurseForgeError> for ProviderError {
    fn from(error: CurseForgeError) -> Self {
        let provider = crate::error::PROVIDER_ID.to_owned();
        match error {
            CurseForgeError::MissingApiKey | CurseForgeError::InvalidApiKey { .. } => {
                ProviderError::AuthRequired { provider }
            }
            CurseForgeError::RateLimited {
                retry_after_secs, ..
            } => ProviderError::RateLimited {
                provider,
                retry_after_secs,
            },
            CurseForgeError::NotFound { kind, id } => {
                ProviderError::NotFound { provider, kind, id }
            }
            CurseForgeError::DistributionNotAllowed {
                project_id,
                file_id,
            } => ProviderError::DistributionDenied {
                provider,
                project: project_id.to_string(),
                file: file_id.to_string(),
            },
            CurseForgeError::Network { source, .. } => ProviderError::Network {
                provider,
                // drop the URL: signed query strings must never reach a log
                message: source.without_url().to_string(),
            },
            CurseForgeError::Parse { source, .. } => ProviderError::InvalidResponse {
                provider,
                message: format!("invalid JSON: {source}"),
            },
            CurseForgeError::DownloadUrlUnavailable {
                project_id,
                file_id,
            } => ProviderError::InvalidResponse {
                provider,
                message: format!("no download URL for project {project_id} file {file_id}"),
            },
            CurseForgeError::Api { status, message } => ProviderError::InvalidResponse {
                provider,
                message: format!("HTTP {status}: {message}"),
            },
            CurseForgeError::BodyTooLarge { size, limit, .. } => ProviderError::InvalidResponse {
                provider,
                message: format!("response body is {size} bytes, over the {limit} byte limit"),
            },
            CurseForgeError::InvalidRequest { detail } => ProviderError::InvalidResponse {
                provider,
                message: format!("invalid request: {detail}"),
            },
            CurseForgeError::Credential { message } => ProviderError::InvalidResponse {
                provider,
                message: format!("credentials unavailable: {message}"),
            },
            CurseForgeError::Registration { message } => ProviderError::InvalidResponse {
                provider,
                message: format!("registration failed: {message}"),
            },
            CurseForgeError::Unsupported { capability } => ProviderError::Unsupported {
                provider,
                capability,
            },
        }
    }
}

#[async_trait]
impl ContentProvider for CurseForgeProvider {
    fn id(&self) -> &ProviderId {
        &self.id
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<ProjectSummary>, ProviderError> {
        let class_id = match query.project_type {
            Some(project_type) => self.client.class_id_for(project_type).await,
            None => None,
        };
        let page = SearchPage {
            index: 0,
            page_size: query.limit.clamp(1, 50) as u32,
            ..SearchPage::default()
        };
        let results = self
            .client
            .search_mods(query, class_id, page)
            .await
            .map_err(ProviderError::from)?;
        let classes = self.client.class_map().await.unwrap_or_else(|error| {
            tracing::debug!(code = error.code(), "curseforge class map unavailable");
            BTreeMap::new()
        });
        Ok(results
            .data
            .iter()
            .map(|project| summary_from_mod(&self.id, project, &classes))
            .collect())
    }

    async fn project(&self, project_id: &str) -> Result<ProjectSummary, ProviderError> {
        let project = self
            .client
            .project(project_id)
            .await
            .map_err(ProviderError::from)?;
        let classes = self.client.class_map().await.unwrap_or_else(|error| {
            tracing::debug!(code = error.code(), "curseforge class map unavailable");
            BTreeMap::new()
        });
        Ok(summary_from_mod(&self.id, &project, &classes))
    }

    async fn versions(&self, query: &VersionQuery) -> Result<Vec<VersionSummary>, ProviderError> {
        let project = self
            .client
            .project(&query.project_id)
            .await
            .map_err(ProviderError::from)?;
        let filters = FileFilters {
            game_version: query.game_version.clone(),
            loader: query.loader,
        };
        let files = self.fetch_all_files(project.id, &filters).await?;
        let allowed = project.is_distribution_allowed();
        Ok(files
            .iter()
            .map(|file| version_summary(&self.id, &project, file, allowed))
            .collect())
    }

    async fn version_files(&self, version_id: &str) -> Result<Vec<ProviderFileRef>, ProviderError> {
        let file_id = version_id
            .parse::<u64>()
            .map_err(|_| ProviderError::InvalidResponse {
                provider: self.id.to_string(),
                message: format!("`{version_id}` is not a CurseForge file id"),
            })?;
        let files = self
            .client
            .files_by_ids(&[file_id])
            .await
            .map_err(ProviderError::from)?;
        let file = files
            .iter()
            .find(|file| file.id == file_id)
            .ok_or_else(|| ProviderError::NotFound {
                provider: self.id.to_string(),
                kind: "file",
                id: version_id.to_owned(),
            })?;
        let project = self
            .client
            .project(&file.mod_id.to_string())
            .await
            .map_err(ProviderError::from)?;
        Ok(vec![file_ref(file, project.is_distribution_allowed())])
    }

    async fn resolve_file(&self, source: &ArtifactSource) -> Result<ProviderFile, ProviderError> {
        let ArtifactSource::CurseForge {
            project_id,
            file_id,
        } = source
        else {
            return Err(ProviderError::Unsupported {
                provider: self.id.to_string(),
                capability: "a non-CurseForge artifact source",
            });
        };

        let project = self
            .client
            .project(&project_id.to_string())
            .await
            .map_err(ProviderError::from)?;

        // the Project Distribution Toggle is a hard gate: false and null both
        // mean no third-party download, and there is no fallback that bypasses it
        if !project.is_distribution_allowed() {
            return Err(ProviderError::from(
                CurseForgeError::DistributionNotAllowed {
                    project_id: *project_id,
                    file_id: *file_id,
                },
            ));
        }

        let file = self
            .client
            .project_file(project.id, *file_id)
            .await
            .map_err(ProviderError::from)?;

        let url = match file.download_url.as_deref() {
            Some(url) if !url.trim().is_empty() => url.to_owned(),
            _ => self
                .client
                .file_download_url(project.id, file.id)
                .await
                .map_err(ProviderError::from)?
                .ok_or_else(|| {
                    ProviderError::from(CurseForgeError::DownloadUrlUnavailable {
                        project_id: *project_id,
                        file_id: *file_id,
                    })
                })?,
        };
        let url = validated_download_url(&url).map_err(ProviderError::from)?;

        let classes = self.client.class_map().await.unwrap_or_else(|error| {
            tracing::debug!(code = error.code(), "curseforge class map unavailable");
            BTreeMap::new()
        });
        let project_type = project_type_of(&project, &classes);
        let filename = validated_file_name(&file.file_name).map_err(ProviderError::from)?;

        Ok(ProviderFile {
            provider: self.id.clone(),
            project: project_ref(&project, project_type),
            version: version_ref(&file),
            file_id: file.id.to_string(),
            filename: sanitize_file_name(&filename),
            size: file.file_length,
            hashes: file.artifact_hashes(),
            distribution_allowed: true,
            url: Some(url),
            local_path: None,
            side: file.side(),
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

impl CurseForgeProvider {
    async fn fetch_all_files(
        &self,
        mod_id: u64,
        filters: &FileFilters,
    ) -> Result<Vec<ModFile>, ProviderError> {
        const PAGE_SIZE: u32 = 50;
        const MAX_FILES: usize = 500;
        let mut files = Vec::new();
        let mut index = 0u32;
        loop {
            let page = SearchPage {
                index,
                page_size: PAGE_SIZE,
                ..SearchPage::default()
            };
            let result = self
                .client
                .project_files(mod_id, filters, page)
                .await
                .map_err(ProviderError::from)?;
            let empty = result.data.is_empty();
            let total = result.pagination.total_count as usize;
            files.extend(result.data);
            if empty || files.len() >= total || files.len() >= MAX_FILES {
                break;
            }
            index = index.saturating_add(PAGE_SIZE);
        }
        files.truncate(MAX_FILES);
        Ok(files)
    }
}

fn summary_from_mod(
    provider: &ProviderId,
    project: &Mod,
    classes: &BTreeMap<u32, ProjectType>,
) -> ProjectSummary {
    let project_type = project_type_of(project, classes);
    ProjectSummary {
        provider: provider.clone(),
        project_id: project.id.to_string(),
        slug: non_empty(&project.slug),
        title: project.name.clone(),
        project_type,
        authors: project
            .authors
            .iter()
            .map(|author| author.name.clone())
            .filter(|name| !name.is_empty())
            .collect(),
        // the public API does not expose an SPDX license id
        license: None,
        project_url: project_url(project, project_type),
        game_versions: project.game_versions(),
        loaders: project.loaders(),
    }
}

fn project_type_of(project: &Mod, classes: &BTreeMap<u32, ProjectType>) -> ProjectType {
    project
        .class_id
        .and_then(|class_id| classes.get(&class_id).copied())
        .unwrap_or(ProjectType::Other)
}

fn project_url(project: &Mod, project_type: ProjectType) -> Option<String> {
    if let Some(url) = project
        .links
        .website_url
        .as_deref()
        .filter(|url| !url.trim().is_empty())
    {
        return Some(url.to_owned());
    }
    if project.slug.is_empty() {
        return None;
    }
    let section = match project_type {
        ProjectType::Mod => "mc-mods",
        ProjectType::Modpack => "modpacks",
        ProjectType::ResourcePack => "texture-packs",
        ProjectType::ShaderPack => "shaders",
        ProjectType::Datapack => "data-packs",
        ProjectType::Other => "mc-mods",
    };
    Some(format!(
        "https://www.curseforge.com/minecraft/{section}/{}",
        project.slug
    ))
}

fn project_ref(project: &Mod, project_type: ProjectType) -> ProjectRef {
    ProjectRef {
        project_id: project.id.to_string(),
        slug: non_empty(&project.slug),
        title: project.name.clone(),
        authors: project
            .authors
            .iter()
            .map(|author| author.name.clone())
            .filter(|name| !name.is_empty())
            .collect(),
        license: None,
        project_url: project_url(project, project_type),
    }
}

fn version_ref(file: &ModFile) -> VersionRef {
    VersionRef {
        version_id: file.id.to_string(),
        version_number: file.version_number(),
        channel: file.release_channel(),
        game_versions: file.game_versions(),
        loaders: file.loaders(),
    }
}

fn version_summary(
    provider: &ProviderId,
    project: &Mod,
    file: &ModFile,
    distribution_allowed: bool,
) -> VersionSummary {
    VersionSummary {
        provider: provider.clone(),
        project_id: project.id.to_string(),
        version_id: file.id.to_string(),
        version_number: file.version_number(),
        channel: file.release_channel(),
        game_versions: file.game_versions(),
        loaders: file.loaders(),
        dependencies: file.provider_dependencies(),
        files: vec![file_ref(file, distribution_allowed)],
    }
}

fn file_ref(file: &ModFile, distribution_allowed: bool) -> ProviderFileRef {
    ProviderFileRef {
        file_id: file.id.to_string(),
        filename: sanitize_file_name(&file.file_name),
        size: file.file_length,
        hashes: file.artifact_hashes(),
        distribution_allowed,
        primary: true,
        side: Some(file.side()),
    }
}

fn validated_file_name(value: &str) -> Result<String, CurseForgeError> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains(['/', '\\'])
        || trimmed.chars().any(char::is_control)
    {
        return Err(CurseForgeError::InvalidRequest {
            detail: "the file metadata has no usable file name".to_owned(),
        });
    }
    Ok(trimmed.to_owned())
}

fn validated_download_url(value: &str) -> Result<String, CurseForgeError> {
    let url = Url::parse(value).map_err(|error| CurseForgeError::InvalidRequest {
        detail: format!("the download URL is not a valid URL: {error}"),
    })?;
    if url.scheme() != "https" {
        return Err(CurseForgeError::InvalidRequest {
            detail: "the download URL must use HTTPS".to_owned(),
        });
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(CurseForgeError::InvalidRequest {
            detail: "the download URL may not embed credentials".to_owned(),
        });
    }
    Ok(url.to_string())
}

fn non_empty(value: &str) -> Option<String> {
    if value.is_empty() {
        None
    } else {
        Some(value.to_owned())
    }
}
