//! Common seam for metadata sources.
//!
//! Mojang, Fabric, Quilt and Forge differ in URLs and document shapes, not in what callers ask
//! them for: a version list, one version profile and an asset index. Keeping the seam narrow
//! means `launcher-api` can hold a source behind `Arc<dyn MetadataSource>` without knowing which
//! provider it is.

use async_trait::async_trait;

use crate::error::Result;
use crate::id::VersionId;
use crate::mojang::assets::AssetIndex;
use crate::mojang::manifest::VersionManifest;
use crate::mojang::version::{AssetIndexRef, VersionJson};

/// A provider of Minecraft version metadata.
#[async_trait]
pub trait MetadataSource: Send + Sync {
    /// Fetch the provider's version manifest.
    async fn manifest(&self) -> Result<VersionManifest>;

    /// Fetch one version profile by its opaque id.
    async fn version(&self, id: &VersionId) -> Result<VersionJson>;

    /// Fetch an asset index by the reference carried in a version profile.
    async fn asset_index(&self, index: &AssetIndexRef) -> Result<AssetIndex>;
}
