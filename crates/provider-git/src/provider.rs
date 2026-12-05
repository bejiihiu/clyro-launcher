//! `ContentProvider` for immutable Git blobs.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use pack_core::{ArtifactHashes, ArtifactSource, ReleaseChannel, Side};
use pack_resolver::{
    ContentProvider, ProjectRef, ProjectSummary, ProvidedArtifact, ProviderError, ProviderFile,
    ProviderFileRef, ProviderId, ProviderRegistry, SearchQuery, VersionQuery, VersionRef,
    VersionSummary,
};
use url::Url;

use crate::cache::{CachedBlob, resolve_blob};
use crate::config::GitProviderConfig;
use crate::error::GitError;

/// Git provider id.
pub const PROVIDER_ID: &str = "git";

/// Resolves `ArtifactSource::Git` into a content-cache file.
pub struct GitProvider {
    id: ProviderId,
    config: GitProviderConfig,
}

impl GitProvider {
    /// Builds a provider with the default blob limit.
    pub fn new(cache_dir: impl Into<PathBuf>) -> Result<Self, GitError> {
        Self::with_config(GitProviderConfig::new(cache_dir))
    }

    /// Builds a provider from an explicit config.
    pub fn with_config(config: GitProviderConfig) -> Result<Self, GitError> {
        config.validate()?;
        let id = ProviderId::new(PROVIDER_ID).map_err(|error| GitError::InvalidConfig {
            detail: format!("provider id is invalid: {error}"),
        })?;
        Ok(Self { id, config })
    }

    /// Provider id (`git`).
    pub fn provider_id(&self) -> &ProviderId {
        &self.id
    }

    /// Resolves a blob and checks the expected SHA-256 when supplied.
    pub async fn resolve_blob_with(
        &self,
        repository: &str,
        commit: &str,
        path: &str,
        expected: Option<&ArtifactHashes>,
    ) -> Result<ProviderFile, GitError> {
        validate_repository(repository)?;
        launcher_utils::validate_relative_path(Path::new(path)).map_err(|error| {
            GitError::InvalidPath {
                path: path.to_owned(),
                reason: error.to_string(),
            }
        })?;

        let config = self.config.clone();
        let repository_for_task = repository.to_owned();
        let repository_for_result = repository.to_owned();
        let commit_for_task = commit.to_owned();
        let commit_for_result = commit.to_owned();
        let path_owned = path.to_owned();
        let expected_sha256 = expected
            .and_then(|hashes| hashes.sha256())
            .map(str::to_owned);
        let provider = self.id.clone();
        let repository_for_error = repository.to_owned();

        let cached = tokio::task::spawn_blocking(move || {
            resolve_blob(
                &config,
                &repository_for_task,
                &commit_for_task,
                &path_owned,
                expected_sha256.as_deref(),
            )
        })
        .await
        .map_err(|error| GitError::Backend {
            repository: repository_for_error,
            message: format!("git worker failed: {error}"),
        })??;

        Ok(provider_file(
            &provider,
            repository_for_result,
            commit_for_result,
            path,
            cached,
        ))
    }
}

fn provider_file(
    provider: &ProviderId,
    repository: String,
    commit: String,
    path: &str,
    cached: CachedBlob,
) -> ProviderFile {
    let filename = path.rsplit('/').next().unwrap_or(path).to_owned();
    ProviderFile {
        provider: provider.clone(),
        project: ProjectRef {
            project_id: repository.clone(),
            slug: None,
            title: repository_title(&repository),
            authors: Vec::new(),
            license: None,
            project_url: None,
        },
        version: VersionRef {
            version_id: commit.clone(),
            version_number: short_commit(&commit),
            channel: ReleaseChannel::Stable,
            game_versions: Vec::new(),
            loaders: Vec::new(),
        },
        file_id: format!("{commit}:{path}"),
        filename,
        size: cached.size,
        hashes: ArtifactHashes::from_sha256(cached.sha256),
        distribution_allowed: true,
        url: None,
        local_path: Some(cached.path),
        side: Side::Both,
    }
}

fn repository_title(repository: &str) -> String {
    repository
        .trim_end_matches('/')
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(repository)
        .trim_end_matches(".git")
        .to_owned()
}

fn short_commit(commit: &str) -> String {
    commit.chars().take(12).collect()
}

fn validate_repository(repository: &str) -> Result<(), GitError> {
    if repository.trim().is_empty() {
        return Err(GitError::InvalidConfig {
            detail: "repository must not be empty".to_owned(),
        });
    }
    if repository.chars().any(char::is_control) {
        return Err(GitError::InvalidConfig {
            detail: "repository contains a control character".to_owned(),
        });
    }
    if repository.contains("://") {
        let url = Url::parse(repository).map_err(|error| GitError::InvalidConfig {
            detail: format!("repository is not a URL: {error}"),
        })?;
        if !url.username().is_empty() || url.password().is_some() {
            return Err(GitError::InvalidConfig {
                detail: "repository URL must not embed credentials".to_owned(),
            });
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err(GitError::InvalidConfig {
                detail: "repository URL must not have a query or fragment".to_owned(),
            });
        }
    }
    Ok(())
}

#[async_trait]
impl ContentProvider for GitProvider {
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
        let ArtifactSource::Git {
            repository,
            commit,
            path,
        } = source
        else {
            return Err(ProviderError::Unsupported {
                provider: self.id.to_string(),
                capability: "a non-git artifact source",
            });
        };
        self.resolve_blob_with(repository, commit, path, None)
            .await
            .map_err(ProviderError::from)
    }

    async fn resolve_file_with(
        &self,
        source: &ArtifactSource,
        provided: Option<&ProvidedArtifact>,
    ) -> Result<ProviderFile, ProviderError> {
        let ArtifactSource::Git {
            repository,
            commit,
            path,
        } = source
        else {
            return Err(ProviderError::Unsupported {
                provider: self.id.to_string(),
                capability: "a non-git artifact source",
            });
        };
        // a caller-provided SHA-256 is a free integrity check: the blob is hashed
        // anyway while it is copied into the cache
        self.resolve_blob_with(
            repository,
            commit,
            path,
            provided.map(|provided| &provided.hashes),
        )
        .await
        .map_err(ProviderError::from)
    }
}

fn unsupported(provider: &GitProvider, capability: &'static str) -> ProviderError {
    ProviderError::Unsupported {
        provider: provider.id.to_string(),
        capability,
    }
}

/// Registers a Git provider in `registry`.
pub fn register_git(
    registry: &mut ProviderRegistry,
    provider: GitProvider,
) -> Result<(), ProviderError> {
    registry
        .register(Arc::new(provider))
        .map_err(|error| ProviderError::InvalidResponse {
            provider: PROVIDER_ID.to_owned(),
            message: format!("registration failed: {error}"),
        })
}

impl fmt::Debug for GitProvider {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GitProvider")
            .field("id", &self.id)
            .field("cache_dir", &self.config.cache_dir)
            .field("max_blob_bytes", &self.config.max_blob_bytes)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_and_title_helpers_are_bounded() {
        assert_eq!(short_commit(&"a".repeat(40)), "aaaaaaaaaaaa");
        assert_eq!(repository_title("https://example.org/org/pack.git"), "pack");
        assert_eq!(repository_title("C:\\repos\\pack"), "pack");
    }

    #[test]
    fn credentials_in_repository_urls_are_rejected() {
        assert!(validate_repository("https://user:pass@example.org/a.git").is_err());
        assert!(validate_repository("https://example.org/a.git?x=1").is_err());
        assert!(validate_repository("https://example.org/a.git").is_ok());
        assert!(validate_repository("C:\\repos\\a").is_ok());
    }
}
