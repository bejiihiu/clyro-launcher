//! Forge loader adapter.
//!
//! Forge is not a "download one JSON" loader. The Maven repository publishes a
//! `-installer.jar` whose `install_profile.json` describes the data mappings,
//! installer libraries and processor programs needed to build the launch profile,
//! and whose `version.json` is the launch overlay. This adapter fetches that jar,
//! verifies it against the Maven `.sha1` sidecar, validates the archive and hands
//! both documents to the plan.
//!
//! Resolution is the only place that touches the installer bytes. The plan records
//! the installer's storage-relative path and digest, so execution and resume never
//! depend on Maven being reachable and never trust a changed jar.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use launcher_core::LoaderId;
use launcher_download::{DownloadManager, DownloadPriority, DownloadState, DownloadTask};
use launcher_metadata::{
    DownloadInfo, ForgeMetadata, InstallerArchive, InstallerArtifact, InstallerVersionJson,
    LoaderChannel, LoaderHashes, LoaderVersion, MetadataError, VersionJson, forge_loader_version,
    forge_maven_version,
};
use launcher_resolver::{MavenCoordinate, MergedVersion};
use launcher_storage::{LinkPolicy, LocalStorage, StorageCategory, StorageManager};
use launcher_utils::{ContentHash, HashAlgorithm, safe_join, verify_file};

use crate::adapter::{
    InstallerContext, LoaderAdapter, LoaderOverlayDocument, PlanContext, ResolvedLoader,
};
use crate::error::InstallError;
use crate::loader_profile::installer_profile;
use crate::plan::{InstallPlan, LoaderRef, PlannedInstaller, PlannedProfile};
use crate::request::{InstallRequest, InstallSide};
use crate::vanilla::{LoaderPlanExtra, compose_with};

/// Forge adapter.
#[derive(Clone)]
pub struct ForgeAdapter {
    metadata: Arc<ForgeMetadata>,
    downloads: Arc<DownloadManager>,
    storage: LocalStorage,
}

impl ForgeAdapter {
    /// Wrap a Forge metadata client plus the shared download/storage layers.
    pub fn new(
        metadata: Arc<ForgeMetadata>,
        downloads: Arc<DownloadManager>,
        storage: LocalStorage,
    ) -> Self {
        Self {
            metadata,
            downloads,
            storage,
        }
    }

    /// Metadata client behind this adapter.
    pub fn metadata(&self) -> &ForgeMetadata {
        &self.metadata
    }

    async fn ensure_game(&self, game: &str) -> Result<Vec<String>, InstallError> {
        let versions = self.metadata.versions_for_game(game).await?;
        if versions.is_empty() {
            return Err(MetadataError::UnknownGameVersion {
                loader: "forge",
                game: game.to_owned(),
            }
            .into());
        }
        Ok(versions)
    }
}

/// Build the plan extras shared by Forge and NeoForge.
pub(crate) fn plan_extra_for(
    loader: &str,
    context: &PlanContext<'_>,
    installer: &InstallerContext,
) -> Result<LoaderPlanExtra, InstallError> {
    let profile = installer.archive.install_profile();
    let side = match context.request.side {
        InstallSide::Client => launcher_metadata::ProcessorSide::Client,
        InstallSide::Server => launcher_metadata::ProcessorSide::Server,
    };
    let processors = profile.processor_specs(side)?;
    let planned_installer = PlannedInstaller {
        loader: loader.to_owned(),
        relative_path: installer.relative_path.clone(),
        sha1: crate::plan::PlannedHash::new(HashAlgorithm::Sha1, &installer.sha1)?,
        maven_version: installer.maven_version.clone(),
    };
    Ok(LoaderPlanExtra {
        installer: Some(planned_installer),
        installer_libraries: context.dependencies.installer_libraries.clone(),
        processor_indices: processors.iter().map(|spec| spec.index).collect(),
    })
}

/// Fetch, verify and place one installer jar, then open it safely.
pub(crate) async fn fetch_installer(
    downloads: &DownloadManager,
    storage: &LocalStorage,
    artifact: &InstallerArtifact,
) -> Result<(String, PathBuf, InstallerArchive), InstallError> {
    let relative = artifact.installer.path();
    let root = storage.category_root(StorageCategory::Installers).await?;
    let final_path = safe_join(&root, Path::new(&relative))
        .map_err(|error| InstallError::request(format!("installer path is unsafe: {error}")))?;
    let expected = ContentHash::new(HashAlgorithm::Sha1, &artifact.installer_sha1)?;

    if !verify_file(&final_path, &expected).unwrap_or(false) {
        if let Some(parent) = final_path.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|error| {
                InstallError::Storage(Box::new(launcher_storage::StorageError::io(parent, error)))
            })?;
        }
        let cas = storage.cas();
        let linked = cas
            .verify_and_link_many(
                &expected,
                std::slice::from_ref(&final_path),
                LinkPolicy::Auto,
            )
            .await?;
        if linked.is_none() {
            download_installer(downloads, storage, artifact, &expected, &root).await?;
            cas.link_into(&expected, &final_path, LinkPolicy::Auto)
                .await?;
        }
    }

    let path_for_hash = final_path.clone();
    let actual = tokio::task::spawn_blocking(move || {
        launcher_utils::hash_file(HashAlgorithm::Sha1, &path_for_hash)
    })
    .await
    .map_err(|error| InstallError::request(format!("installer hash join failed: {error}")))??;
    if !actual.eq_ignore_ascii_case(&artifact.installer_sha1) {
        return Err(InstallError::Integrity {
            artifact: relative.clone(),
            expected: format!("sha1:{}", artifact.installer_sha1.to_ascii_lowercase()),
            actual: format!("sha1:{actual}"),
        });
    }

    let archive =
        InstallerArchive::from_reader(std::fs::File::open(&final_path).map_err(|error| {
            InstallError::Storage(Box::new(launcher_storage::StorageError::io(
                &final_path,
                error,
            )))
        })?)?;
    Ok((relative, final_path, archive))
}

async fn download_installer(
    downloads: &DownloadManager,
    storage: &LocalStorage,
    artifact: &InstallerArtifact,
    expected: &ContentHash,
    root: &Path,
) -> Result<(), InstallError> {
    let scratch = root.join(".scratch");
    tokio::fs::create_dir_all(&scratch).await.map_err(|error| {
        InstallError::Storage(Box::new(launcher_storage::StorageError::io(
            &scratch, error,
        )))
    })?;
    let name = artifact
        .installer
        .path()
        .rsplit('/')
        .next()
        .unwrap_or("installer.jar")
        .to_owned();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |value| value.as_nanos());
    let temp = scratch.join(format!(
        "{}-{}-{stamp}.part",
        std::process::id(),
        launcher_utils::sanitize_file_name(&name)
    ));

    let task = DownloadTask::new(artifact.installer_url.as_str(), temp.clone())
        .with_priority(DownloadPriority::Critical)
        .with_expected_sha1(expected.hex.clone());
    let task_id = downloads.enqueue(task).await?;
    let state = downloads.wait(&task_id).await?;
    match state {
        DownloadState::Completed => {}
        DownloadState::Cancelled => {
            let _ = tokio::fs::remove_file(&temp).await;
            return Err(InstallError::Cancelled);
        }
        other => {
            let _ = tokio::fs::remove_file(&temp).await;
            let detail = downloads
                .snapshot(&task_id)
                .await
                .and_then(|progress| progress.error)
                .unwrap_or_else(|| "download failed".to_owned());
            return Err(InstallError::Download {
                category: crate::error::InstallErrorCategory::Download,
                message: format!(
                    "installer `{}` ended in state `{}`: {detail}",
                    artifact.maven_version,
                    other.as_str()
                ),
                recoverable: true,
            });
        }
    }

    let temp_for_hash = temp.clone();
    let expected_for_hash = expected.clone();
    let verified = tokio::task::spawn_blocking(move || {
        verify_file(&temp_for_hash, &expected_for_hash).unwrap_or(false)
    })
    .await
    .map_err(|error| InstallError::request(format!("installer verify join failed: {error}")))?;
    if !verified {
        let _ = tokio::fs::remove_file(&temp).await;
        return Err(InstallError::Integrity {
            artifact: artifact.installer.path(),
            expected: expected.to_prefixed_string(),
            actual: "download did not match the Maven sidecar".to_owned(),
        });
    }
    storage.cas().put_file(&temp, Some(expected)).await?;
    let _ = tokio::fs::remove_file(&temp).await;
    Ok(())
}

/// Fill in launch-library download info that old installers omit.
///
/// Legacy `versionInfo` blocks list libraries by name only. The jar may be
/// published at a Maven URL, listed in `install_profile.json` with a digest, or
/// embedded in the installer's `maven/` tree. This normalizes every entry that
/// can be resolved into a piston-style `downloads.artifact`; entries that still
/// have no digest keep their original shape so the resolver reports a precise
/// conflict instead of a guessed URL.
pub(crate) fn normalize_launch_libraries(
    version: &mut InstallerVersionJson,
    archive: &InstallerArchive,
    installer_path: &Path,
) -> Result<(), InstallError> {
    if version.libraries.is_empty() {
        return Ok(());
    }
    let mut zip = zip::ZipArchive::new(std::fs::File::open(installer_path).map_err(|error| {
        InstallError::Storage(Box::new(launcher_storage::StorageError::io(
            installer_path,
            error,
        )))
    })?)
    .map_err(|error| {
        InstallError::Metadata(Box::new(MetadataError::Archive {
            document: "installer archive",
            message: error.to_string(),
        }))
    })?;

    for library in &mut version.libraries {
        let has_full_download = library
            .downloads
            .artifact
            .as_ref()
            .is_some_and(|artifact| !artifact.url.trim().is_empty() && artifact.sha1.is_some());
        if has_full_download {
            continue;
        }
        let coordinate = match MavenCoordinate::parse(&library.name) {
            Ok(coordinate) => coordinate,
            Err(_) => continue,
        };
        let relative = coordinate.path();
        let profile = archive
            .install_profile()
            .libraries
            .iter()
            .find(|candidate| candidate.name == library.name)
            .and_then(|candidate| candidate.downloads.artifact.as_ref());
        let embedded = embedded_digest(&mut zip, &relative)?;

        let sha1 = library
            .downloads
            .artifact
            .as_ref()
            .and_then(|artifact| artifact.sha1.clone())
            .or_else(|| profile.and_then(|artifact| artifact.sha1.clone()))
            .or_else(|| embedded.as_ref().map(|(_, sha1)| sha1.clone()));
        let Some(sha1) = sha1 else {
            continue;
        };
        let size = library
            .downloads
            .artifact
            .as_ref()
            .and_then(|artifact| artifact.size)
            .or_else(|| profile.and_then(|artifact| artifact.size))
            .or_else(|| embedded.as_ref().map(|(size, _)| *size));

        let url = library
            .downloads
            .artifact
            .as_ref()
            .map(|artifact| artifact.url.trim().to_owned())
            .filter(|url| !url.is_empty())
            .or_else(|| {
                profile
                    .map(|artifact| artifact.url.trim().to_owned())
                    .filter(|url| !url.is_empty())
            });
        let url = match url {
            Some(url) => url,
            None if embedded.is_some() => String::new(),
            None => library
                .url
                .as_deref()
                .filter(|base| !base.trim().is_empty())
                .map(|base| format!("{}/{}", base.trim_end_matches('/'), relative))
                .unwrap_or_default(),
        };
        library.downloads.artifact = Some(DownloadInfo {
            sha1: Some(sha1.to_ascii_lowercase()),
            size,
            url,
            path: Some(relative),
        });
    }
    Ok(())
}

fn embedded_digest(
    archive: &mut zip::ZipArchive<std::fs::File>,
    relative: &str,
) -> Result<Option<(u64, String)>, InstallError> {
    use std::io::Read;

    const MAX_ENTRY: u64 = 256 * 1024 * 1024;
    let entry_name = format!("maven/{relative}");
    let mut entry = match archive.by_name(&entry_name) {
        Ok(entry) => entry,
        Err(zip::result::ZipError::FileNotFound) => return Ok(None),
        Err(error) => {
            return Err(InstallError::Metadata(Box::new(MetadataError::Archive {
                document: "installer archive",
                message: error.to_string(),
            })));
        }
    };
    if entry.is_dir() || entry.is_symlink() || entry.encrypted() || entry.size() > MAX_ENTRY {
        return Ok(None);
    }
    let mut bytes = Vec::with_capacity(usize::try_from(entry.size()).unwrap_or(0));
    entry
        .by_ref()
        .take(MAX_ENTRY + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| InstallError::Integrity {
            artifact: relative.to_owned(),
            expected: "a readable installer entry".to_owned(),
            actual: error.to_string(),
        })?;
    if bytes.len() as u64 > MAX_ENTRY {
        return Ok(None);
    }
    let sha1 =
        launcher_utils::hash_reader(HashAlgorithm::Sha1, bytes.as_slice()).map_err(|error| {
            InstallError::Integrity {
                artifact: relative.to_owned(),
                expected: "a hashable installer entry".to_owned(),
                actual: error.to_string(),
            }
        })?;
    Ok(Some((bytes.len() as u64, sha1)))
}

#[async_trait]
impl LoaderAdapter for ForgeAdapter {
    fn id(&self) -> &'static str {
        "forge"
    }

    async fn available_versions(
        &self,
        game_version: &str,
    ) -> Result<Vec<LoaderVersion>, InstallError> {
        let versions = self.ensure_game(game_version).await?;
        let recommended = self.metadata.recommended(game_version).await.ok().flatten();
        Ok(versions
            .into_iter()
            .map(|maven_version| {
                let loader = forge_loader_version(game_version, &maven_version)
                    .unwrap_or(maven_version.as_str())
                    .to_owned();
                let channel = if recommended.as_deref() == Some(maven_version.as_str()) {
                    LoaderChannel::Stable
                } else {
                    LoaderChannel::Unknown
                };
                LoaderVersion {
                    version: loader,
                    maven: format!("net.minecraftforge:forge:{maven_version}"),
                    channel,
                    build: None,
                    separator: None,
                    file_size: None,
                    hashes: LoaderHashes::default(),
                }
            })
            .collect())
    }

    async fn resolve(
        &self,
        request: &InstallRequest,
        game: &VersionJson,
    ) -> Result<ResolvedLoader, InstallError> {
        let loader = request.loader.as_ref().ok_or_else(|| {
            InstallError::request("the forge adapter needs a pinned loader request")
        })?;
        if loader.id.as_str() != self.id() {
            return Err(InstallError::request(format!(
                "the forge adapter cannot resolve loader `{}`",
                loader.id.as_str()
            )));
        }
        if game.id.as_str() != request.game.version {
            return Err(InstallError::request(format!(
                "metadata returned `{}` for requested `{}`",
                game.id, request.game.version
            )));
        }

        let versions = self.ensure_game(&request.game.version).await?;
        let maven_version = forge_maven_version(&request.game.version, &loader.version)?;
        if !versions.iter().any(|version| version == &maven_version) {
            return Err(InstallError::request(format!(
                "forge does not publish `{}` for Minecraft {}",
                loader.version, request.game.version
            )));
        }

        let artifact = self
            .metadata
            .installer(&request.game.version, &loader.version)
            .await?;
        let (relative_path, path, archive) =
            fetch_installer(&self.downloads, &self.storage, &artifact).await?;

        let profile = archive.install_profile();
        if profile.minecraft_version() != Some(game.id.as_str()) {
            return Err(InstallError::request(format!(
                "installer targets Minecraft `{}`, not `{}`",
                profile.minecraft_version().unwrap_or("<missing>"),
                game.id
            )));
        }
        if archive.version_json().parent()? != game.id.as_str() {
            return Err(InstallError::request(format!(
                "installer launch profile inherits from `{}`, not `{}`",
                archive
                    .version_json()
                    .inherits_from
                    .as_deref()
                    .unwrap_or("<missing>"),
                game.id
            )));
        }

        let mut version = archive.version_json().clone();
        normalize_launch_libraries(&mut version, &archive, &path)?;
        // real installers ship `"logging": {}`; leaving that Some would shadow the
        // vanilla log4j file during the launch merge. None means "inherit".
        if version
            .logging
            .as_ref()
            .is_some_and(|logging| logging.client.is_none())
        {
            version.logging = None;
        }

        let id = LoaderId::parse(self.id())
            .map_err(|error| InstallError::request(format!("invalid loader id: {error}")))?;
        let java_major = u16::try_from(game.java_major())
            .map_err(|_| InstallError::request("Forge Java requirement is out of range"))?;
        let context = InstallerContext {
            archive,
            relative_path,
            sha1: artifact.installer_sha1.to_ascii_lowercase(),
            maven_version: artifact.maven_version.clone(),
        };
        Ok(ResolvedLoader {
            loader: Some(LoaderRef {
                id,
                version: artifact.loader.clone(),
            }),
            overlay: Some(LoaderOverlayDocument::Installer(Box::new(version))),
            java_major: Some(java_major),
            installer: Some(Box::new(context)),
        })
    }

    fn profile(
        &self,
        request: &InstallRequest,
        game: &VersionJson,
        _merged: &MergedVersion,
        resolved: &ResolvedLoader,
    ) -> Result<PlannedProfile, InstallError> {
        installer_profile(self.id(), request, game, resolved)
    }

    fn plan(&self, context: &PlanContext<'_>) -> Result<InstallPlan, InstallError> {
        let installer = context.resolved.installer().ok_or_else(|| {
            InstallError::request("the forge plan needs a resolved installer archive")
        })?;
        let extra = plan_extra_for(self.id(), context, installer)?;
        compose_with(context, extra)
    }
}
