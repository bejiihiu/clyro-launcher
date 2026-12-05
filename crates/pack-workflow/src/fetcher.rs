//! The real [`pack_sync::ContentFetcher`] for pack updates.
//!
//! One fetcher covers every source family the lock can name:
//!
//! - a provider-resolved artifact (Modrinth, CurseForge, direct HTTP, Git, an
//!   artifact store) is resolved through the provider registry;
//! - a provider that materialized the bytes itself is copied from `local_path`;
//! - an embedded artifact or an override is read from the remote pack at the
//!   release commit;
//! - bytes already in the CAS are linked instead of transferred.
//!
//! Every fetched file is ingested into the CAS, which is what makes rollback to
//! an earlier release possible without keeping a second copy of the pack.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use launcher_download::{DownloadManager, DownloadPriority, DownloadState, DownloadTask};
use launcher_install::CancelToken;
use launcher_storage::{LinkPolicy, LocalStorage};
use launcher_utils::{ContentHash, HashAlgorithm, OperationId, copy_atomic, create_dir_all};
use pack_core::ArtifactSource;
use pack_resolver::{ProviderFile, ProviderRegistry, provider_id_for_source};
use pack_sync::{ContentFetcher, ContentSide, SyncAction, SyncError};
use tokio::io::AsyncReadExt;

use crate::remote::{PackRemote, ResolvedRemote};

/// A fetcher backed by the provider registry, the download manager and the CAS.
pub struct ProviderContentFetcher {
    storage: LocalStorage,
    downloads: DownloadManager,
    providers: ProviderRegistry,
    remote: Arc<dyn PackRemote>,
    release: ResolvedRemote,
    cancellation: CancelToken,
    temp_root: PathBuf,
}

impl ProviderContentFetcher {
    /// Builds a fetcher for one target release.
    pub fn new(
        storage: LocalStorage,
        downloads: DownloadManager,
        providers: ProviderRegistry,
        remote: Arc<dyn PackRemote>,
        release: ResolvedRemote,
        cancellation: CancelToken,
        temp_root: impl Into<PathBuf>,
    ) -> Self {
        Self {
            storage,
            downloads,
            providers,
            remote,
            release,
            cancellation,
            temp_root: temp_root.into(),
        }
    }

    /// Target release this fetcher serves.
    pub fn release(&self) -> &ResolvedRemote {
        &self.release
    }

    fn ensure_parent(path: &Path) -> Result<(), SyncError> {
        if let Some(parent) = path.parent() {
            create_dir_all(parent)?;
        }
        Ok(())
    }

    fn expected_hash(action: &SyncAction) -> Option<ContentHash> {
        let hex = action
            .download
            .as_ref()
            .and_then(|spec| spec.sha256.clone())
            .or_else(|| {
                action
                    .remote
                    .as_ref()
                    .and_then(|remote| remote.sha256.clone())
            })?;
        ContentHash::new(HashAlgorithm::Sha256, hex).ok()
    }

    async fn cas_hit(&self, hash: &ContentHash, destination: &Path) -> Result<bool, SyncError> {
        let contains = self
            .storage
            .cas()
            .contains(hash)
            .await
            .map_err(|error| sync_storage(destination, error))?;
        if !contains {
            return Ok(false);
        }
        self.storage
            .cas()
            .link_into(hash, destination, LinkPolicy::Auto)
            .await
            .map_err(|error| sync_storage(destination, error))?;
        Ok(true)
    }

    async fn source_bytes(&self, source: &ArtifactSource) -> Result<Vec<u8>, SyncError> {
        match source {
            ArtifactSource::Embedded { path } => self
                .remote
                .read_pack_file(&self.release, path)
                .await
                .map_err(|error| sync_error("embedded content", error)),
            _ => {
                let provider_file = self.resolve(source).await?;
                self.bytes_from_provider(&provider_file).await
            }
        }
    }

    async fn resolve(&self, source: &ArtifactSource) -> Result<ProviderFile, SyncError> {
        let provider_id = provider_id_for_source(source);
        let provider =
            self.providers
                .get(provider_id.as_str())
                .ok_or_else(|| SyncError::Unsupported {
                    feature: format!("no `{provider_id}` provider is registered"),
                })?;
        provider
            .resolve_file(source)
            .await
            .map_err(|error| sync_error("provider resolution", error))
    }

    async fn bytes_from_provider(&self, file: &ProviderFile) -> Result<Vec<u8>, SyncError> {
        if let Some(local_path) = &file.local_path {
            return tokio::fs::read(local_path)
                .await
                .map_err(|error| SyncError::Io {
                    path: local_path.clone(),
                    source: error,
                });
        }
        let url = file.url.as_deref().ok_or_else(|| SyncError::Unsupported {
            feature: format!(
                "provider `{}` returned neither a URL nor a local file",
                file.provider
            ),
        })?;
        let temp = self.temp_path();
        self.download(file, url, &temp).await?;
        let bytes = tokio::fs::read(&temp)
            .await
            .map_err(|error| SyncError::Io {
                path: temp.clone(),
                source: error,
            })?;
        let _ = tokio::fs::remove_file(&temp).await;
        Ok(bytes)
    }

    fn temp_path(&self) -> PathBuf {
        self.temp_root.join(format!("{}.part", OperationId::new()))
    }

    async fn download(
        &self,
        file: &ProviderFile,
        url: &str,
        destination: &Path,
    ) -> Result<(), SyncError> {
        Self::ensure_parent(destination)?;
        let mut task =
            DownloadTask::new(url, destination).with_priority(DownloadPriority::Critical);
        if file.size > 0 {
            task = task.with_expected_size(file.size);
        }
        if let Some(sha256) = file.hashes.sha256.as_deref() {
            task = task.with_expected_sha256(sha256);
        } else if let Some(sha1) = file.hashes.sha1.as_deref() {
            task = task.with_expected_sha1(sha1);
        }
        self.transfer(task).await
    }

    async fn transfer(&self, task: DownloadTask) -> Result<(), SyncError> {
        if self.cancellation.is_cancelled() {
            return Err(SyncError::Cancelled);
        }
        self.downloads.start().map_err(|error| SyncError::Io {
            path: self.temp_root.clone(),
            source: io::Error::other(error.to_string()),
        })?;
        let id = self
            .downloads
            .enqueue(task)
            .await
            .map_err(|error| sync_error("download enqueue", error))?;
        let wait = self.downloads.wait(&id);
        tokio::pin!(wait);
        let state: DownloadState = tokio::select! {
            result = &mut wait => result.map_err(|error| sync_error("download", error))?,
            _ = self.cancellation.cancelled() => {
                let _ = self.downloads.cancel(&id).await;
                return Err(SyncError::Cancelled);
            }
        };
        if state != DownloadState::Completed {
            let detail = self
                .downloads
                .snapshot(&id)
                .await
                .and_then(|progress| progress.error)
                .unwrap_or_else(|| state.as_str().to_owned());
            return Err(SyncError::Io {
                path: self.temp_root.clone(),
                source: io::Error::other(format!("download ended in {}: {detail}", state.as_str())),
            });
        }
        if self.cancellation.is_cancelled() {
            return Err(SyncError::Cancelled);
        }
        Ok(())
    }

    async fn ingest(&self, path: &Path, expected: Option<ContentHash>) -> Result<(), SyncError> {
        self.storage
            .cas()
            .put_file(path, expected.as_ref())
            .await
            .map_err(|error| sync_storage(path, error))?;
        Ok(())
    }

    async fn fetch_artifact(
        &self,
        source: &ArtifactSource,
        destination: &Path,
    ) -> Result<(), SyncError> {
        match source {
            ArtifactSource::Embedded { path } => {
                let bytes = self
                    .remote
                    .read_pack_file(&self.release, path)
                    .await
                    .map_err(|error| sync_error("embedded content", error))?;
                Self::ensure_parent(destination)?;
                tokio::fs::write(destination, bytes)
                    .await
                    .map_err(|error| SyncError::Io {
                        path: destination.to_path_buf(),
                        source: error,
                    })?;
            }
            _ => {
                let file = self.resolve(source).await?;
                if let Some(local_path) = &file.local_path {
                    Self::ensure_parent(destination)?;
                    copy_atomic(local_path, destination)?;
                } else if let Some(url) = file.url.as_deref() {
                    self.download(&file, url, destination).await?;
                } else {
                    return Err(SyncError::Unsupported {
                        feature: format!(
                            "provider `{}` returned neither a URL nor a local file",
                            file.provider
                        ),
                    });
                }
            }
        }
        Ok(())
    }
}

#[async_trait]
impl ContentFetcher for ProviderContentFetcher {
    async fn fetch(&self, action: &SyncAction, destination: &Path) -> Result<(), SyncError> {
        if self.cancellation.is_cancelled() {
            return Err(SyncError::Cancelled);
        }
        let spec = action
            .download
            .as_ref()
            .ok_or_else(|| SyncError::Unsupported {
                feature: format!("`{}` has no download source", action.path),
            })?;
        let expected = Self::expected_hash(action);
        if let Some(hash) = &expected
            && self.cas_hit(hash, destination).await?
        {
            return Ok(());
        }
        Self::ensure_parent(destination)?;

        match &spec.source {
            pack_sync::ContentSource::Override { scope, path } => {
                let bytes = self
                    .remote
                    .read_override(&self.release, *scope, path)
                    .await
                    .map_err(|error| sync_error("override content", error))?;
                tokio::fs::write(destination, bytes)
                    .await
                    .map_err(|error| SyncError::Io {
                        path: destination.to_path_buf(),
                        source: error,
                    })?;
            }
            pack_sync::ContentSource::Artifact { source } => {
                self.fetch_artifact(source, destination).await?;
            }
        }
        self.ingest(destination, expected).await?;
        Ok(())
    }

    async fn read(&self, side: ContentSide, action: &SyncAction) -> Result<Vec<u8>, SyncError> {
        match side {
            ContentSide::Base => {
                let hash = action
                    .merge
                    .as_ref()
                    .and_then(|merge| merge.base.sha256.clone())
                    .ok_or_else(|| SyncError::MissingContent {
                        path: action.path.clone(),
                        side: "base",
                    })?;
                self.read_cas(&hash).await
            }
            ContentSide::Remote => {
                // a merge side that is already stored is byte-identical to the
                // remote copy, and reading it here is what lets a rollback run
                // without re-fetching a release that is no longer attached
                if let Some(hash) = action
                    .merge
                    .as_ref()
                    .and_then(|merge| merge.remote.sha256.as_deref())
                    && self.cas_contains(hash).await?
                {
                    return self.read_cas(hash).await;
                }
                let Some(spec) = action.download.as_ref() else {
                    return Err(SyncError::MissingContent {
                        path: action.path.clone(),
                        side: "remote",
                    });
                };
                match &spec.source {
                    pack_sync::ContentSource::Override { scope, path } => self
                        .remote
                        .read_override(&self.release, *scope, path)
                        .await
                        .map_err(|error| sync_error("override content", error)),
                    pack_sync::ContentSource::Artifact { source } => {
                        self.source_bytes(source).await
                    }
                }
            }
            ContentSide::Local => Err(SyncError::MissingContent {
                path: action.path.clone(),
                side: "local",
            }),
        }
    }
}

impl ProviderContentFetcher {
    async fn cas_contains(&self, hex: &str) -> Result<bool, SyncError> {
        let hash = ContentHash::new(HashAlgorithm::Sha256, hex)?;
        self.storage
            .cas()
            .contains(&hash)
            .await
            .map_err(|error| sync_storage(&self.temp_root, error))
    }

    async fn read_cas(&self, hash: &str) -> Result<Vec<u8>, SyncError> {
        let hash = ContentHash::new(HashAlgorithm::Sha256, hash)?;
        let mut reader = self
            .storage
            .cas()
            .open_reader(&hash)
            .await
            .map_err(|error| sync_storage(&self.temp_root, error))?;
        let size = reader
            .metadata()
            .await
            .map_err(|error| SyncError::Io {
                path: self.temp_root.clone(),
                source: error,
            })?
            .len();
        if size > 64 * 1024 * 1024 {
            return Err(SyncError::Unsupported {
                feature: "merge content is too large".to_owned(),
            });
        }
        let mut bytes = Vec::with_capacity(size as usize);
        reader
            .read_to_end(&mut bytes)
            .await
            .map_err(|error| SyncError::Io {
                path: self.temp_root.clone(),
                source: error,
            })?;
        Ok(bytes)
    }
}

fn sync_error(boundary: &'static str, error: impl std::fmt::Display) -> SyncError {
    SyncError::Io {
        path: PathBuf::from(boundary),
        source: io::Error::other(error.to_string()),
    }
}

fn sync_storage(path: &Path, error: impl std::fmt::Display) -> SyncError {
    SyncError::Io {
        path: path.to_path_buf(),
        source: io::Error::other(error.to_string()),
    }
}
