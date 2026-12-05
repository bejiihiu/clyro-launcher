//! Asset-index planning, verification and legacy tree materialization.
//!
//! The plan stores the index id, the layout and one entry per logical asset.
//! Object bytes are content addressed by SHA-1 (Mojang) and land in the shared
//! `assets/objects` tree; the 1.6.x `virtual/` and pre-1.6 `resources/` trees are
//! rebuilt from those objects after the downloads finish.

use std::path::{Path, PathBuf};

use launcher_metadata::{AssetIndex, AssetLayout};
use launcher_resolver::resolve_assets;
use launcher_storage::LinkPolicy;
use launcher_storage::assets as storage_assets;
use launcher_utils::{ContentHash, safe_join, verify_file};
use serde::{Deserialize, Serialize};

use crate::error::InstallError;
use crate::plan::PlannedHash;

/// Historical asset layout recorded in the plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanAssetLayout {
    /// Modern `objects/<2>/<hash>` layout.
    Objects,
    /// 1.6.x `virtual/<index>/<logical>` layout.
    Virtual,
    /// Pre-1.6 `<game>/resources/<logical>` layout.
    Resources,
}

impl PlanAssetLayout {
    fn from_metadata(layout: AssetLayout) -> Self {
        match layout {
            AssetLayout::Objects => Self::Objects,
            AssetLayout::Virtual => Self::Virtual,
            AssetLayout::Resources => Self::Resources,
        }
    }
}

/// One asset object in the plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedAssetRef {
    /// Logical name from the index.
    pub logical: String,
    /// SHA-1 digest.
    pub hash: PlannedHash,
    /// Size in bytes.
    pub size: u64,
    /// Destination relative to the assets root (or game dir for resources).
    pub relative_path: String,
    /// Content-addressed object URL.
    pub url: String,
}

/// Asset index plus every object it requires.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedAssets {
    /// Index id (`test`, `legacy`, `pre-1.6`, ...).
    pub index_id: String,
    /// Layout implied by the index flags.
    pub layout: PlanAssetLayout,
    /// Objects in logical order.
    pub objects: Vec<PlannedAssetRef>,
    /// Sum of object sizes.
    pub total_size: u64,
}

impl PlannedAssets {
    /// Number of objects.
    pub fn len(&self) -> usize {
        self.objects.len()
    }

    /// True when the index has no objects.
    pub fn is_empty(&self) -> bool {
        self.objects.is_empty()
    }

    /// Validate paths, hashes and sizes.
    pub fn validate(&self) -> Result<(), InstallError> {
        if self.index_id.trim().is_empty() {
            return Err(InstallError::request("asset index id is empty"));
        }
        let mut total = 0u64;
        for object in &self.objects {
            if object.logical.trim().is_empty() {
                return Err(InstallError::request("asset logical name is empty"));
            }
            object.hash.to_content_hash()?;
            launcher_utils::validate_relative_path(Path::new(&object.relative_path)).map_err(
                |error| {
                    InstallError::request(format!(
                        "asset path `{}` is unsafe: {error}",
                        object.relative_path
                    ))
                },
            )?;
            let url = object.url.trim();
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                return Err(InstallError::request(format!(
                    "asset `{}` has a non-http url",
                    object.logical
                )));
            }
            total = total.saturating_add(object.size);
        }
        if total != self.total_size {
            return Err(InstallError::request(format!(
                "asset plan total {total} does not match declared {}",
                self.total_size
            )));
        }
        Ok(())
    }
}

/// Build the asset plan from a parsed index.
///
/// `resources_base` is the host that serves `objects/<2>/<hash>` (Mojang in
/// production, a local mirror in tests). The base is used verbatim, so callers
/// pass a URL without a trailing slash.
pub fn plan_assets(
    index: &AssetIndex,
    index_id: &str,
    resources_base: &str,
) -> Result<PlannedAssets, InstallError> {
    let base = resources_base.trim().trim_end_matches('/');
    if !(base.starts_with("http://") || base.starts_with("https://")) {
        return Err(InstallError::request("asset resources base is not http(s)"));
    }
    let references = resolve_assets(index, index_id)?;
    let mut objects = Vec::with_capacity(references.len());
    let mut total_size = 0u64;
    for reference in references {
        if reference.hash.algorithm != launcher_utils::HashAlgorithm::Sha1 {
            return Err(InstallError::unsupported(format!(
                "asset `{}` is not SHA-1 keyed",
                reference.logical
            )));
        }
        let hash = PlannedHash::new(reference.hash.algorithm, &reference.hash.hex)?;
        let relative_path = reference.path.to_string_lossy().replace('\\', "/");
        launcher_utils::validate_relative_path(Path::new(&relative_path))?;
        total_size = total_size.saturating_add(reference.size);
        let prefix = hash.hex.get(..2).unwrap_or(&hash.hex);
        objects.push(PlannedAssetRef {
            logical: reference.logical,
            url: format!("{base}/{prefix}/{}", hash.hex),
            hash,
            size: reference.size,
            relative_path,
        });
    }

    Ok(PlannedAssets {
        index_id: index_id.to_owned(),
        layout: PlanAssetLayout::from_metadata(index.layout()),
        objects,
        total_size,
    })
}

/// Absolute path of one planned asset under the assets root.
pub fn asset_path(assets_root: &Path, object: &PlannedAssetRef) -> Result<PathBuf, InstallError> {
    safe_join(assets_root, Path::new(&object.relative_path))
        .map_err(|error| InstallError::request(format!("asset path is unsafe: {error}")))
}

/// Verify every object's size and digest.
pub async fn verify_assets(assets_root: &Path, assets: &PlannedAssets) -> Result<(), InstallError> {
    let root = assets_root.to_path_buf();
    let objects = assets.objects.clone();
    tokio::task::spawn_blocking(move || verify_objects_blocking(&root, &objects))
        .await
        .map_err(|error| {
            InstallError::request(format!("asset verification join failed: {error}"))
        })?
}

fn verify_objects_blocking(
    assets_root: &Path,
    objects: &[PlannedAssetRef],
) -> Result<(), InstallError> {
    for object in objects {
        let path = safe_join(assets_root, Path::new(&object.relative_path))
            .map_err(|error| InstallError::request(format!("asset path is unsafe: {error}")))?;
        let metadata = match std::fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(InstallError::Integrity {
                    artifact: object.logical.clone(),
                    expected: "present".to_owned(),
                    actual: "missing".to_owned(),
                });
            }
            Err(error) => {
                return Err(InstallError::Storage(Box::new(
                    launcher_storage::StorageError::io(&path, error),
                )));
            }
        };
        if metadata.len() != object.size {
            return Err(InstallError::Integrity {
                artifact: object.logical.clone(),
                expected: format!("{} bytes", object.size),
                actual: format!("{} bytes", metadata.len()),
            });
        }
        let expected: ContentHash = object.hash.to_content_hash()?;
        if !verify_file(&path, &expected).map_err(|error| {
            InstallError::Storage(Box::new(launcher_storage::StorageError::from(error)))
        })? {
            return Err(InstallError::Integrity {
                artifact: object.logical.clone(),
                expected: object.hash.prefixed(),
                actual: "digest differs".to_owned(),
            });
        }
    }
    Ok(())
}

/// Rebuild the legacy tree for a virtual/resources index.
///
/// Objects must already be present under `assets/objects`. A modern index needs
/// no extra tree and returns immediately.
pub async fn materialize_legacy(
    assets_root: &Path,
    game_dir: Option<&Path>,
    index_id: &str,
    layout: PlanAssetLayout,
) -> Result<(), InstallError> {
    if layout == PlanAssetLayout::Objects {
        return Ok(());
    }
    let root = assets_root.to_path_buf();
    let index_id = index_id.to_owned();
    let game_dir = game_dir.map(Path::to_path_buf);
    tokio::task::spawn_blocking(move || -> Result<(), InstallError> {
        let bytes = storage_assets::read_index_bytes(&root, &index_id)?;
        let index = storage_assets::AssetIndex::parse(index_id, &bytes)?;
        match layout {
            PlanAssetLayout::Virtual => {
                storage_assets::materialize_virtual(&root, &index, LinkPolicy::Auto)?;
            }
            PlanAssetLayout::Resources => {
                let game_dir = game_dir.ok_or_else(|| {
                    InstallError::request("resources layout needs a game directory")
                })?;
                storage_assets::materialize_resources(&root, &game_dir, &index, LinkPolicy::Auto)?;
            }
            PlanAssetLayout::Objects => {}
        }
        Ok(())
    })
    .await
    .map_err(|error| InstallError::request(format!("asset tree join failed: {error}")))?
}
