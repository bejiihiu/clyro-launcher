//! Quilt loader adapter (meta v3).
//!
//! Quilt is its own adapter, not a Fabric alias. Its loader list has no `stable` flag,
//! so a version's channel stays unknown instead of being guessed, and every profile
//! library is hashless.
//!
//! Hashless libraries are not pretended to have hashes. The resolver gives each one a
//! Maven `.sha1` sidecar URL; the engine fetches that sidecar, verifies the jar against
//! it, computes our own SHA-256 and ingests the bytes into the CAS under that digest.

use std::sync::Arc;

use async_trait::async_trait;
use launcher_core::LoaderId;
use launcher_metadata::{LoaderProfile, LoaderVersion, MetadataError, QuiltMetadata, VersionJson};
use launcher_resolver::MergedVersion;

use crate::adapter::{LoaderAdapter, PlanContext, ResolvedLoader};
use crate::error::InstallError;
use crate::loader_profile::overlay_profile;
use crate::plan::{InstallPlan, LoaderRef, PlannedProfile};
use crate::request::InstallRequest;
use crate::vanilla::compose_plan;

/// Quilt adapter.
#[derive(Debug)]
pub struct QuiltAdapter {
    metadata: Arc<QuiltMetadata>,
}

impl QuiltAdapter {
    /// Wrap a Quilt metadata client.
    pub fn new(metadata: Arc<QuiltMetadata>) -> Self {
        Self { metadata }
    }

    /// Metadata client behind this adapter.
    pub fn metadata(&self) -> &QuiltMetadata {
        &self.metadata
    }

    async fn ensure_game(&self, game: &str) -> Result<(), InstallError> {
        let games = self.metadata.game_versions().await?;
        if !games.iter().any(|entry| entry.version == game) {
            return Err(MetadataError::UnknownGameVersion {
                loader: "quilt",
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
                "quilt does not publish loader version `{version}`"
            )));
        }
        Ok(())
    }
}

#[async_trait]
impl LoaderAdapter for QuiltAdapter {
    fn id(&self) -> &'static str {
        "quilt"
    }

    async fn available_versions(
        &self,
        game_version: &str,
    ) -> Result<Vec<LoaderVersion>, InstallError> {
        self.ensure_game(game_version).await?;
        // Quilt does not publish a stability flag for loaders; the entries stay
        // `LoaderChannel::Unknown` and the caller must not treat them as stable.
        Ok(self.metadata.loader_versions().await?)
    }

    async fn resolve(
        &self,
        request: &InstallRequest,
        game: &VersionJson,
    ) -> Result<ResolvedLoader, InstallError> {
        let loader = request.loader.as_ref().ok_or_else(|| {
            InstallError::request("the quilt adapter needs a pinned loader request")
        })?;
        if loader.id.as_str() != self.id() {
            return Err(InstallError::request(format!(
                "the quilt adapter cannot resolve loader `{}`",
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
            .map_err(|_| InstallError::request("Quilt Java requirement is out of range"))?;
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
