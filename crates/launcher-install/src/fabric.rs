//! Fabric loader adapter (meta v2).
//!
//! Fabric is installed from the launcher profile endpoint, never by running
//! `fabric-installer.jar`. The adapter validates the game and loader against the
//! published lists, fetches the profile for the exact pair, and writes an overlay-only
//! derived profile whose parent is the vanilla version.
//!
//! Profile libraries normally carry all four digests plus a size. Fabric's own
//! `fabric-loader` entry (and sometimes `intermediary`) is hashless; the resolver marks
//! it with a Maven `.sha1` sidecar, and the engine verifies the download through that
//! sidecar before recording our own SHA-256.

use std::sync::Arc;

use async_trait::async_trait;
use launcher_core::LoaderId;
use launcher_metadata::{FabricMetadata, LoaderProfile, LoaderVersion, MetadataError, VersionJson};
use launcher_resolver::MergedVersion;

use crate::adapter::{LoaderAdapter, PlanContext, ResolvedLoader};
use crate::error::InstallError;
use crate::loader_profile::overlay_profile;
use crate::plan::{InstallPlan, LoaderRef, PlannedProfile};
use crate::request::InstallRequest;
use crate::vanilla::compose_plan;

/// Fabric adapter.
#[derive(Debug)]
pub struct FabricAdapter {
    metadata: Arc<FabricMetadata>,
}

impl FabricAdapter {
    /// Wrap a Fabric metadata client.
    pub fn new(metadata: Arc<FabricMetadata>) -> Self {
        Self { metadata }
    }

    /// Metadata client behind this adapter.
    pub fn metadata(&self) -> &FabricMetadata {
        &self.metadata
    }

    async fn ensure_game(&self, game: &str) -> Result<(), InstallError> {
        let games = self.metadata.game_versions().await?;
        if !games.iter().any(|entry| entry.version == game) {
            return Err(MetadataError::UnknownGameVersion {
                loader: "fabric",
                game: game.to_owned(),
            }
            .into());
        }
        Ok(())
    }

    async fn ensure_loader(&self, version: &str) -> Result<(), InstallError> {
        let loaders = self.metadata.loader_versions().await?;
        if !loaders.iter().any(|entry| entry.version == version) {
            return Err(InstallError::request(format!(
                "fabric does not publish loader version `{version}`"
            )));
        }
        Ok(())
    }

    /// Newest loader Fabric explicitly marked stable.
    pub async fn latest_stable_loader(&self) -> Result<Option<LoaderVersion>, InstallError> {
        Ok(self.metadata.latest_stable_loader().await?)
    }
}

#[async_trait]
impl LoaderAdapter for FabricAdapter {
    fn id(&self) -> &'static str {
        "fabric"
    }

    async fn available_versions(
        &self,
        game_version: &str,
    ) -> Result<Vec<LoaderVersion>, InstallError> {
        self.ensure_game(game_version).await?;
        Ok(self.metadata.loader_versions().await?)
    }

    async fn resolve(
        &self,
        request: &InstallRequest,
        game: &VersionJson,
    ) -> Result<ResolvedLoader, InstallError> {
        let loader = request.loader.as_ref().ok_or_else(|| {
            InstallError::request("the fabric adapter needs a pinned loader request")
        })?;
        if loader.id.as_str() != self.id() {
            return Err(InstallError::request(format!(
                "the fabric adapter cannot resolve loader `{}`",
                loader.id.as_str()
            )));
        }
        if game.id.as_str() != request.game.version {
            return Err(InstallError::request(format!(
                "metadata returned `{}` for requested `{}`",
                game.id, request.game.version
            )));
        }

        self.ensure_game(&request.game.version).await?;
        self.ensure_loader(&loader.version).await?;
        let profile: LoaderProfile = self
            .metadata
            .profile(&request.game.version, &loader.version)
            .await?;
        let java_major = u16::try_from(game.java_major())
            .map_err(|_| InstallError::request("Fabric Java requirement is out of range"))?;
        let id = LoaderId::parse(self.id())
            .map_err(|error| InstallError::request(format!("invalid loader id: {error}")))?;

        Ok(ResolvedLoader {
            loader: Some(LoaderRef {
                id,
                version: loader.version.clone(),
            }),
            overlay: Some(crate::adapter::LoaderOverlayDocument::Profile(Box::new(
                profile,
            ))),
            java_major: Some(java_major),
            installer: None,
        })
    }

    fn profile(
        &self,
        request: &InstallRequest,
        game: &VersionJson,
        _merged: &MergedVersion,
        resolved: &ResolvedLoader,
    ) -> Result<PlannedProfile, InstallError> {
        overlay_profile(self.id(), request, game, resolved)
    }

    fn plan(&self, context: &PlanContext<'_>) -> Result<InstallPlan, InstallError> {
        compose_plan(context)
    }
}
