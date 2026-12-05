//! Asset index model and path resolution.
//!
//! The index document is a map of logical name -> `{hash, size}` plus two legacy flags that
//! live *inside the index* (not in the version JSON):
//!
//! - `virtual: true` (1.6.x, `legacy`): assets are copied to `virtual/<index>/<logical>`.
//! - `map_to_resources: true` (pre-1.6): assets are copied to `<game>/resources/<logical>`.
//! - otherwise: objects stay in `objects/<first two hash chars>/<hash>`.
//!
//! Nothing here downloads anything. The paths returned are relative to the assets root so the
//! storage/download layers can join them onto a real root and own transport, retries and hashing.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use launcher_utils::normalize_relative;
use serde::{Deserialize, Serialize};

use crate::error::{MetadataError, Result, parse_json};

/// Document name used in parse/schema errors.
const DOCUMENT: &str = "asset index";

/// One asset in an index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetObject {
    /// SHA-1 digest; also the object file name.
    pub hash: String,
    /// Size in bytes.
    #[serde(default)]
    pub size: u64,
}

/// Where an index expects its files on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AssetLayout {
    /// Modern layout: `objects/<2>/<hash>`.
    Objects,
    /// 1.6.x legacy layout: `virtual/<index id>/<logical>`.
    Virtual,
    /// Pre-1.6 layout: `<game>/resources/<logical>`.
    Resources,
}

impl AssetLayout {
    /// Mojang spelling for logs/diagnostics.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Objects => "objects",
            Self::Virtual => "virtual",
            Self::Resources => "resources",
        }
    }
}

/// A parsed asset index.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetIndex {
    /// Logical path -> object.
    #[serde(default)]
    pub objects: BTreeMap<String, AssetObject>,
    /// 1.6.x virtual layout flag.
    #[serde(rename = "virtual", default)]
    pub is_virtual: bool,
    /// Pre-1.6 resources layout flag.
    #[serde(default)]
    pub map_to_resources: bool,
}

impl AssetIndex {
    /// Parse and validate an index body.
    pub fn parse(body: &str) -> Result<Self> {
        let index: Self = parse_json(DOCUMENT, body)?;
        index.validate()?;
        Ok(index)
    }

    /// Layout implied by the legacy flags. `map_to_resources` wins if both are set, matching the
    /// old launcher's pre-1.6 behaviour.
    pub fn layout(&self) -> AssetLayout {
        if self.map_to_resources {
            AssetLayout::Resources
        } else if self.is_virtual {
            AssetLayout::Virtual
        } else {
            AssetLayout::Objects
        }
    }

    /// Resolve one logical asset to its relative path.
    ///
    /// `index_id` is the id from the version JSON (`legacy`, `pre-1.6`, `26`, ...). It is only
    /// used by the virtual layout, but it is validated either way so a hostile id cannot become
    /// a path escape.
    pub fn resolve(&self, index_id: &str, logical: &str) -> Result<AssetPath> {
        validate_index_id(index_id)?;
        validate_logical(logical)?;
        let object = self
            .objects
            .get(logical)
            .ok_or_else(|| MetadataError::UnknownAsset {
                logical: logical.to_owned(),
            })?;
        validate_hash(&object.hash)?;
        let path = match self.layout() {
            AssetLayout::Objects => object_path(&object.hash)?,
            AssetLayout::Virtual => virtual_path(index_id, logical)?,
            AssetLayout::Resources => resource_path(logical)?,
        };
        Ok(AssetPath {
            logical: logical.to_owned(),
            hash: object.hash.clone(),
            size: object.size,
            path,
            layout: self.layout(),
        })
    }

    /// Objects in deterministic logical order.
    pub fn entries(&self) -> impl Iterator<Item = (&str, &AssetObject)> {
        self.objects
            .iter()
            .map(|(logical, object)| (logical.as_str(), object))
    }

    fn validate(&self) -> Result<()> {
        for (logical, object) in &self.objects {
            validate_logical(logical)?;
            validate_hash(&object.hash)?;
        }
        Ok(())
    }
}

/// One resolved asset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetPath {
    /// Logical name from the index.
    pub logical: String,
    /// SHA-1 object hash.
    pub hash: String,
    /// Size in bytes.
    pub size: u64,
    /// Relative path under the assets root (or game dir for `Resources`).
    pub path: PathBuf,
    /// Which layout produced the path.
    pub layout: AssetLayout,
}

/// Relative path of an object in the modern layout.
pub fn object_path(hash: &str) -> Result<PathBuf> {
    validate_hash(hash)?;
    let prefix = hash.get(..2).unwrap_or(hash);
    Ok(Path::new("objects").join(prefix).join(hash))
}

/// Relative path of a virtualised asset.
pub fn virtual_path(index_id: &str, logical: &str) -> Result<PathBuf> {
    validate_index_id(index_id)?;
    validate_logical(logical)?;
    Ok(Path::new("virtual").join(index_id).join(logical))
}

/// Relative path of a pre-1.6 resource.
pub fn resource_path(logical: &str) -> Result<PathBuf> {
    validate_logical(logical)?;
    Ok(Path::new("resources").join(logical))
}

fn validate_index_id(index_id: &str) -> Result<()> {
    let components =
        normalize_relative(Path::new(index_id)).map_err(|_| MetadataError::InvalidIndexId {
            id: index_id.to_owned(),
        })?;
    if components.len() != 1 {
        return Err(MetadataError::InvalidIndexId {
            id: index_id.to_owned(),
        });
    }
    Ok(())
}

fn validate_logical(logical: &str) -> Result<()> {
    launcher_utils::validate_relative_path(Path::new(logical)).map_err(|source| {
        MetadataError::AssetPath {
            path: logical.to_owned(),
            source,
        }
    })
}

fn validate_hash(hash: &str) -> Result<()> {
    if hash.len() != 40 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(MetadataError::InvalidAssetHash {
            hash: hash.to_owned(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn object_path_is_sharded() {
        assert_eq!(
            object_path(HASH).unwrap(),
            Path::new("objects").join("01").join(HASH)
        );
    }

    #[test]
    fn legacy_layouts() {
        assert_eq!(
            virtual_path("legacy", "minecraft/lang/en_us.json").unwrap(),
            Path::new("virtual")
                .join("legacy")
                .join("minecraft/lang/en_us.json")
        );
        assert_eq!(
            resource_path("sound/step/grass1.ogg").unwrap(),
            Path::new("resources").join("sound/step/grass1.ogg")
        );
    }
}
