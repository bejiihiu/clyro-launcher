//! Asset index to plain asset references.
//!
//! Asset path logic belongs to the metadata layer ([`launcher_metadata::AssetIndex`]) because it
//! knows the three historical layouts. This module only attaches the SHA-1 identity and the
//! content URL, producing values the storage/download layers can consume without depending on
//! storage types (which would create a dependency cycle: storage already owns asset
//! materialization).
//!
//! Every object is keyed by SHA-1 on disk, but its *destination* differs:
//! `objects/<2>/<hash>` for modern versions, `virtual/<index>/<logical>` for 1.6.x, and
//! `resources/<logical>` for pre-1.6. [`AssetReference::path`] is the destination relative to the
//! assets root (or the game directory for the legacy resources form).

use std::path::PathBuf;

use launcher_metadata::{AssetIndex, AssetLayout};
use launcher_utils::{ContentHash, HashAlgorithm};
use url::Url;

use crate::error::{ResolverError, Result};

/// Mojang's asset object host.
pub const RESOURCES_BASE: &str = "https://resources.download.minecraft.net";

/// One asset ready to download and materialize.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetReference {
    /// Logical name from the index (`minecraft/lang/en_us.json`).
    pub logical: String,
    /// SHA-1 identity, also the object file name.
    pub hash: ContentHash,
    /// Size in bytes.
    pub size: u64,
    /// Destination relative to the assets root (or game dir for `Resources`).
    pub path: PathBuf,
    /// Layout that produced [`Self::path`].
    pub layout: AssetLayout,
    /// Content-addressed download URL.
    pub url: Url,
}

impl AssetReference {
    /// The object URL for a SHA-1 digest.
    pub fn object_url(hash: &ContentHash) -> Result<Url> {
        if hash.algorithm != HashAlgorithm::Sha1 {
            return Err(ResolverError::InvalidStructure {
                message: format!("asset objects are SHA-1 keyed, got {}", hash.algorithm),
            });
        }
        let prefix = hash.hex.get(..2).unwrap_or_default();
        let value = format!("{RESOURCES_BASE}/{prefix}/{}", hash.hex);
        Url::parse(&value).map_err(|source| ResolverError::InvalidUrl { value, source })
    }
}

/// Resolve every object in an index to a deterministic list.
///
/// `index_id` is the version's asset-index id (`26`, `legacy`, `pre-1.6`); it is only used by
/// the virtual layout but is validated for every layout by the metadata layer.
pub fn resolve_assets(index: &AssetIndex, index_id: &str) -> Result<Vec<AssetReference>> {
    let mut assets = Vec::with_capacity(index.objects.len());
    for (logical, _object) in index.entries() {
        let resolved = index
            .resolve(index_id, logical)
            .map_err(|source| ResolverError::Asset {
                logical: logical.to_owned(),
                source,
            })?;
        let hash = ContentHash::new(HashAlgorithm::Sha1, &resolved.hash).map_err(|source| {
            ResolverError::Hash {
                context: format!("asset `{logical}`"),
                source,
            }
        })?;
        let url = AssetReference::object_url(&hash)?;
        assets.push(AssetReference {
            logical: resolved.logical,
            hash,
            size: resolved.size,
            path: resolved.path,
            layout: resolved.layout,
            url,
        });
    }
    Ok(assets)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    const HASH_A: &str = "0123456789abcdef0123456789abcdef01234567";
    const HASH_B: &str = "89abcdef0123456789abcdef0123456789abcdef";

    fn index(body: &str) -> AssetIndex {
        AssetIndex::parse(body).unwrap()
    }

    #[test]
    fn modern_objects_are_sharded_and_sorted() {
        let body = format!(
            r#"{{"objects":{{
                "minecraft/sounds/a.ogg":{{"hash":"{HASH_B}","size":2}},
                "minecraft/lang/en_us.json":{{"hash":"{HASH_A}","size":1}}
            }}}}"#
        );
        let assets = resolve_assets(&index(&body), "26").unwrap();
        assert_eq!(assets.len(), 2);
        // BTreeMap order: logical `minecraft/lang...` before `minecraft/sounds...`.
        assert_eq!(assets[0].logical, "minecraft/lang/en_us.json");
        assert_eq!(assets[0].path, Path::new("objects").join("01").join(HASH_A));
        assert_eq!(assets[0].layout, AssetLayout::Objects);
        assert_eq!(
            assets[0].url.as_str(),
            format!("https://resources.download.minecraft.net/01/{HASH_A}")
        );
        assert_eq!(assets[0].hash.hex, HASH_A);
    }

    #[test]
    fn legacy_virtual_and_pre_1_6_layouts() {
        let virtual_body = format!(
            r#"{{"virtual":true,"objects":{{"minecraft/lang/en_us.json":{{"hash":"{HASH_A}","size":1}}}}}}"#
        );
        let assets = resolve_assets(&index(&virtual_body), "legacy").unwrap();
        assert_eq!(
            assets[0].path,
            Path::new("virtual")
                .join("legacy")
                .join("minecraft/lang/en_us.json")
        );
        assert_eq!(assets[0].layout, AssetLayout::Virtual);

        let resources_body = format!(
            r#"{{"map_to_resources":true,"objects":{{"sound/a.ogg":{{"hash":"{HASH_B}","size":2}}}}}}"#
        );
        let assets = resolve_assets(&index(&resources_body), "pre-1.6").unwrap();
        assert_eq!(assets[0].path, Path::new("resources").join("sound/a.ogg"));
        assert_eq!(assets[0].layout, AssetLayout::Resources);
        // the source object URL is still content-addressed
        assert!(assets[0].url.as_str().ends_with(HASH_B));
    }

    #[test]
    fn hostile_index_id_is_a_typed_error() {
        let body = format!(
            r#"{{"virtual":true,"objects":{{"minecraft/lang/en_us.json":{{"hash":"{HASH_A}","size":1}}}}}}"#
        );
        let error = resolve_assets(&index(&body), "../escape").unwrap_err();
        assert!(matches!(error, ResolverError::Asset { .. }));
    }

    #[test]
    fn asset_url_requires_sha1() {
        let sha256 = ContentHash::new(HashAlgorithm::Sha256, "a".repeat(64)).unwrap();
        assert!(AssetReference::object_url(&sha256).is_err());
    }
}
