//! NeoForge loader adapter.
//!
//! NeoForge reuses Forge's installer profile and processor model but not its
//! coordinates: 1.20.1 is a legacy fork published as `net.neoforged:forge`, and
//! 1.20.2+ versions encode the Minecraft version (`21.1.268` = MC 1.21.1,
//! `26.3.0.119` = MC 26.3). The metadata client owns that mapping; this adapter
//! only resolves the pair, fetches/verifies the installer and plans.
//!
//! NeoForge 21.x processors declare no `outputs`, which the processor engine
//! already handles through its journal. They are still listed as `RunProcessor`
//! steps and still require explicit consent.

use std::sync::Arc;

use async_trait::async_trait;
use launcher_core::LoaderId;
use launcher_download::DownloadManager;
use launcher_metadata::{
    LoaderChannel, LoaderHashes, LoaderVersion, MetadataError, NeoForgeCoordinate,
    NeoForgeMetadata, VersionJson,
};
use launcher_resolver::MergedVersion;
use launcher_storage::LocalStorage;

use crate::adapter::{LoaderAdapter, LoaderOverlayDocument, PlanContext, ResolvedLoader};
use crate::error::InstallError;
use crate::forge::{fetch_installer, normalize_launch_libraries, plan_extra_for};
use crate::loader_profile::installer_profile;
use crate::plan::{InstallPlan, LoaderRef, PlannedProfile};
use crate::request::InstallRequest;

/// NeoForge adapter.
#[derive(Clone)]
pub struct NeoForgeAdapter {
    metadata: Arc<NeoForgeMetadata>,
    downloads: Arc<DownloadManager>,
    storage: LocalStorage,
}

impl NeoForgeAdapter {
    /// Wrap a NeoForge metadata client plus the shared download/storage layers.
    pub fn new(
        metadata: Arc<NeoForgeMetadata>,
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
    pub fn metadata(&self) -> &NeoForgeMetadata {
        &self.metadata
    }

    async fn ensure_game(&self, game: &str) -> Result<Vec<String>, InstallError> {
        let versions = self.metadata.versions_for_game(game).await?;
        if versions.is_empty() {
            return Err(MetadataError::UnknownGameVersion {
                loader: "neoforge",
                game: game.to_owned(),
            }
            .into());
        }
        Ok(versions)
    }
}

#[async_trait]
impl LoaderAdapter for NeoForgeAdapter {
    fn id(&self) -> &'static str {
        "neoforge"
    }

    async fn available_versions(
        &self,
        game_version: &str,
    ) -> Result<Vec<LoaderVersion>, InstallError> {
        let versions = self.ensure_game(game_version).await?;
        Ok(versions
            .into_iter()
            .filter_map(|version| {
                let coordinate = NeoForgeCoordinate::for_pair(game_version, &version).ok()?;
                Some(LoaderVersion {
                    version: coordinate.loader.clone(),
                    maven: format!(
                        "{}:{}:{}",
                        coordinate.artifact.group, coordinate.artifact.artifact, coordinate.version
                    ),
                    channel: LoaderChannel::Unknown,
                    build: None,
                    separator: None,
                    file_size: None,
                    hashes: LoaderHashes::default(),
                })
            })
            .collect())
    }

    async fn resolve(
        &self,
        request: &InstallRequest,
        game: &VersionJson,
    ) -> Result<ResolvedLoader, InstallError> {
        let loader = request.loader.as_ref().ok_or_else(|| {
            InstallError::request("the neoforge adapter needs a pinned loader request")
        })?;
        if loader.id.as_str() != self.id() {
            return Err(InstallError::request(format!(
                "the neoforge adapter cannot resolve loader `{}`",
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
        let coordinate = NeoForgeCoordinate::for_pair(&request.game.version, &loader.version)?;
        if !versions
            .iter()
            .any(|version| version == &coordinate.version)
        {
            return Err(InstallError::request(format!(
                "neoforge does not publish `{}` for Minecraft {}",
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
            .map_err(|_| InstallError::request("NeoForge Java requirement is out of range"))?;
        let context = crate::adapter::InstallerContext {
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
            InstallError::request("the neoforge plan needs a resolved installer archive")
        })?;
        let extra = plan_extra_for(self.id(), context, installer)?;
        crate::vanilla::compose_with(context, extra)
    }
}
