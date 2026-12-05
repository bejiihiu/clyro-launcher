//! Minecraft asset objects, index files and the two legacy asset trees.
//!
//! Modern versions leave objects in `assets/objects/<ab>/<full sha1>` and pass
//! `--assetIndex`. Old versions do not understand that layout, so their index
//! carries one of two flags:
//!
//! - `virtual: true` (1.6.x, the `legacy` index) wants every object copied to
//!   `assets/virtual/<index>/<logical path>`;
//! - `map_to_resources: true` (pre-1.6) wants a copy under
//!   `<game>/resources/<logical path>`.
//!
//! Both flags are parsed from the index itself, never from the version JSON.
//! Everything here is offline: a plan describes what exists, what is missing
//! and what a later downloader would have to fetch. Materialization only links
//! or copies objects that are already present and verified.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use launcher_utils::fs::read;
use launcher_utils::{ContentHash, HashAlgorithm, atomic_write, safe_join, verify_file};
use serde::{Deserialize, Serialize};

use crate::error::StorageError;
use crate::layout::{asset_index_path, asset_index_relative_path, asset_path};
use crate::links::{LinkPolicy, link_into};

/// Default file name suffix of an asset index.
pub const ASSET_INDEX_EXTENSION: &str = "json";

/// Directory (under the assets root) that holds legacy virtual trees.
pub const VIRTUAL_DIR: &str = "virtual";

/// Directory (under a game directory) that holds pre-1.6 resources.
pub const RESOURCES_DIR: &str = "resources";

/// One logical asset entry from an index.
///
/// `name` is the logical path (`minecraft/sounds/...`) and is validated before
/// it is ever joined onto a filesystem root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetObject {
    /// Logical path inside the index.
    pub name: String,
    /// Object digest (SHA-1 for every Mojang index seen so far, SHA-256 accepted).
    pub hash: ContentHash,
    /// Declared object size in bytes.
    pub size: u64,
}

impl AssetObject {
    /// Build and validate one object entry.
    pub fn new(
        name: impl Into<String>,
        hash: ContentHash,
        size: u64,
    ) -> Result<Self, StorageError> {
        let object = Self {
            name: name.into(),
            hash,
            size,
        };
        object.validate()?;
        Ok(object)
    }

    /// Reject a path that could escape a tree or a hash the store cannot use.
    pub fn validate(&self) -> Result<(), StorageError> {
        validate_logical_path(&self.name)?;
        self.hash
            .validate()
            .map_err(|error| StorageError::InvalidPath {
                path: self.hash.to_string(),
                reason: error.to_string(),
            })?;
        if !matches!(
            self.hash.algorithm,
            HashAlgorithm::Sha1 | HashAlgorithm::Sha256
        ) {
            return Err(StorageError::UnsupportedHashAlgorithm {
                algorithm: self.hash.algorithm.as_str().to_owned(),
            });
        }
        Ok(())
    }

    /// Absolute object path under an assets root.
    pub fn object_path(&self, assets_root: impl AsRef<Path>) -> Result<PathBuf, StorageError> {
        self.validate()?;
        asset_path(assets_root, &self.hash)
    }
}

/// A parsed asset index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetIndex {
    id: String,
    virtual_tree: bool,
    map_to_resources: bool,
    objects: Vec<AssetObject>,
}

impl AssetIndex {
    /// Parse an index document.
    ///
    /// Unknown fields are ignored on purpose: Mojang has added keys over the
    /// years and the metadata crate owns the richer model. This parser only
    /// needs the object map and the two legacy flags.
    pub fn parse(id: impl Into<String>, bytes: &[u8]) -> Result<Self, StorageError> {
        let id = id.into();
        validate_index_id(&id)?;
        let raw: RawAssetIndex =
            serde_json::from_slice(bytes).map_err(|error| StorageError::Corrupt {
                path: PathBuf::from(format!("{id}.{ASSET_INDEX_EXTENSION}")),
                reason: format!("asset index is not valid JSON: {error}"),
            })?;

        let mut objects = Vec::with_capacity(raw.objects.len());
        for (name, entry) in raw.objects {
            let hash = ContentHash::parse(&entry.hash).map_err(|error| StorageError::Corrupt {
                path: PathBuf::from(&name),
                reason: format!("asset entry has an invalid hash: {error}"),
            })?;
            objects.push(AssetObject::new(name, hash, entry.size)?);
        }
        // BTreeMap already sorted by logical name, which keeps plans and tests
        // deterministic without another sort.
        Ok(Self {
            id,
            virtual_tree: raw.virtual_tree,
            map_to_resources: raw.map_to_resources,
            objects,
        })
    }

    /// Index id (the `<id>.json` stem).
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Whether the index wants the legacy `virtual/<index>/` tree.
    pub const fn is_virtual(&self) -> bool {
        self.virtual_tree
    }

    /// Whether the index wants the pre-1.6 `<game>/resources/` tree.
    pub const fn maps_to_resources(&self) -> bool {
        self.map_to_resources
    }

    /// Every object, sorted by logical path.
    pub fn objects(&self) -> &[AssetObject] {
        &self.objects
    }

    /// Number of objects the index requires.
    pub fn len(&self) -> usize {
        self.objects.len()
    }

    /// True when the index has no objects (rare, but legal).
    pub fn is_empty(&self) -> bool {
        self.objects.is_empty()
    }
}

/// Store an index document atomically after checking that it parses.
pub fn store_index(
    assets_root: impl AsRef<Path>,
    index_id: &str,
    bytes: &[u8],
) -> Result<PathBuf, StorageError> {
    // parse first so a broken index never becomes the stored one
    AssetIndex::parse(index_id, bytes)?;
    let path = asset_index_path(assets_root, index_id)?;
    atomic_write(&path, bytes).map_err(StorageError::from)?;
    Ok(path)
}

/// Read an index document without replacing the stored file.
pub fn read_index_bytes(
    assets_root: impl AsRef<Path>,
    index_id: &str,
) -> Result<Vec<u8>, StorageError> {
    let path = asset_index_path(assets_root, index_id)?;
    read(&path).map_err(StorageError::from)
}

/// Load and parse a stored index.
pub fn load_index(
    assets_root: impl AsRef<Path>,
    index_id: &str,
) -> Result<AssetIndex, StorageError> {
    let bytes = read_index_bytes(assets_root, index_id)?;
    AssetIndex::parse(index_id, &bytes)
}

/// Presence snapshot for one index.
///
/// A file counts as present only when it exists and its size matches the index.
/// Hashing is deliberately not part of planning; use [`verify_object`] when the
/// caller needs byte-level proof.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetPlan {
    /// Index this plan was built for.
    pub index_id: String,
    /// Every object the index requires.
    pub required: Vec<AssetObject>,
    /// Objects that exist with the expected size.
    pub present: Vec<AssetObject>,
    /// Objects that are absent or have the wrong size.
    pub missing: Vec<AssetObject>,
}

impl AssetPlan {
    /// True when every required object is present.
    pub fn is_complete(&self) -> bool {
        self.missing.is_empty()
    }

    /// Number of missing objects.
    pub fn missing_count(&self) -> usize {
        self.missing.len()
    }
}

/// Build a presence plan for an index.
pub fn plan(assets_root: impl AsRef<Path>, index: &AssetIndex) -> Result<AssetPlan, StorageError> {
    let root = assets_root.as_ref();
    let mut present = Vec::new();
    let mut missing = Vec::new();
    for object in &index.objects {
        if object_present(root, object)? {
            present.push(object.clone());
        } else {
            missing.push(object.clone());
        }
    }
    Ok(AssetPlan {
        index_id: index.id.clone(),
        required: index.objects.clone(),
        present,
        missing,
    })
}

/// Check one object's size and digest on disk.
pub fn verify_object(
    assets_root: impl AsRef<Path>,
    object: &AssetObject,
) -> Result<bool, StorageError> {
    let path = object.object_path(assets_root)?;
    let metadata = match std::fs::metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(StorageError::io(path, error)),
    };
    if !metadata.is_file() || metadata.len() != object.size {
        return Ok(false);
    }
    verify_file(&path, &object.hash).map_err(StorageError::from)
}

/// Status of a derived legacy tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeStatus {
    /// The index does not need this tree.
    NotRequired,
    /// Every entry is present with the expected size.
    Ready,
    /// At least one entry is missing or has the wrong size.
    Incomplete,
}

/// Offline availability of an index plus its legacy trees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetAvailability {
    /// Object-level plan.
    pub plan: AssetPlan,
    /// State of `assets/virtual/<index>/`, when the index asks for it.
    pub virtual_tree: Option<TreeStatus>,
    /// State of `<game>/resources/`, when the index asks for it.
    pub resources: Option<TreeStatus>,
}

impl AssetAvailability {
    /// True when objects and every required legacy tree are ready.
    pub fn is_available_offline(&self) -> bool {
        self.plan.is_complete()
            && self
                .virtual_tree
                .is_none_or(|status| status == TreeStatus::Ready)
            && self
                .resources
                .is_none_or(|status| status == TreeStatus::Ready)
    }
}

/// Check whether a launch can run without the network.
///
/// `game_dir` is required when the index carries `map_to_resources`; passing
/// `None` reports that tree as incomplete instead of inventing a path.
pub fn offline_availability(
    assets_root: impl AsRef<Path>,
    index: &AssetIndex,
    game_dir: Option<&Path>,
) -> Result<AssetAvailability, StorageError> {
    let root = assets_root.as_ref();
    let plan = plan(root, index)?;

    let virtual_tree = if index.virtual_tree {
        let destination = virtual_asset_root(root, &index.id)?;
        Some(tree_status(&destination, index)?)
    } else {
        None
    };

    let resources = if index.map_to_resources {
        match game_dir {
            Some(game_dir) => {
                let destination = resources_root(game_dir);
                Some(tree_status(&destination, index)?)
            }
            None => Some(TreeStatus::Incomplete),
        }
    } else {
        None
    };

    Ok(AssetAvailability {
        plan,
        virtual_tree,
        resources,
    })
}

/// One object that could not be placed into a legacy tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetFailure {
    /// Logical asset path.
    pub name: String,
    /// Why it was skipped.
    pub reason: String,
}

/// Result of materializing a legacy tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetMaterialization {
    /// Index id that was materialized.
    pub index_id: String,
    /// Destination root of the tree.
    pub destination: PathBuf,
    /// Objects newly linked or copied.
    pub copied: usize,
    /// Objects that were already correct.
    pub already_present: usize,
    /// Objects that existed with different bytes and were replaced.
    pub replaced: usize,
    /// Objects that could not be placed because the stored object is broken.
    pub failures: Vec<AssetFailure>,
}

impl AssetMaterialization {
    /// True when every object was placed or already present.
    pub fn is_complete(&self) -> bool {
        self.failures.is_empty()
    }
}

/// Materialize the `virtual/<index>/` tree for a legacy index.
pub fn materialize_virtual(
    assets_root: impl AsRef<Path>,
    index: &AssetIndex,
    policy: LinkPolicy,
) -> Result<AssetMaterialization, StorageError> {
    if !index.virtual_tree {
        return Err(StorageError::Unsupported {
            operation: "materialize_virtual".to_owned(),
            reason: format!("asset index `{}` does not set `virtual`", index.id),
        });
    }
    let root = assets_root.as_ref();
    let destination = virtual_asset_root(root, &index.id)?;
    materialize_tree(root, &destination, index, policy)
}

/// Materialize the pre-1.6 `<game>/resources/` tree.
pub fn materialize_resources(
    assets_root: impl AsRef<Path>,
    game_dir: impl AsRef<Path>,
    index: &AssetIndex,
    policy: LinkPolicy,
) -> Result<AssetMaterialization, StorageError> {
    if !index.map_to_resources {
        return Err(StorageError::Unsupported {
            operation: "materialize_resources".to_owned(),
            reason: format!("asset index `{}` does not set `map_to_resources`", index.id),
        });
    }
    let root = assets_root.as_ref();
    let destination = resources_root(game_dir.as_ref());
    materialize_tree(root, &destination, index, policy)
}

/// What a repair pass would need to fetch or place, without doing any network
/// or disk writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetRepairPlan {
    /// Index being repaired.
    pub index_id: String,
    /// Objects missing from `assets/objects/`.
    pub missing_objects: Vec<AssetObject>,
    /// Logical paths missing from the virtual tree.
    pub virtual_missing: Vec<String>,
    /// Logical paths missing from the resources tree.
    pub resources_missing: Vec<String>,
}

impl AssetRepairPlan {
    /// True when nothing has to be fetched or copied.
    pub fn is_complete(&self) -> bool {
        self.missing_objects.is_empty()
            && self.virtual_missing.is_empty()
            && self.resources_missing.is_empty()
    }
}

/// Build a repair plan for an index. No network, no writes.
pub fn repair_plan(
    assets_root: impl AsRef<Path>,
    index: &AssetIndex,
    game_dir: Option<&Path>,
) -> Result<AssetRepairPlan, StorageError> {
    let root = assets_root.as_ref();
    let plan = plan(root, index)?;

    let virtual_missing = if index.virtual_tree {
        let destination = virtual_asset_root(root, &index.id)?;
        missing_names(&destination, index)?
    } else {
        Vec::new()
    };

    let resources_missing = if index.map_to_resources {
        match game_dir {
            Some(game_dir) => missing_names(&resources_root(game_dir), index)?,
            None => index
                .objects
                .iter()
                .map(|object| object.name.clone())
                .collect(),
        }
    } else {
        Vec::new()
    };

    Ok(AssetRepairPlan {
        index_id: index.id.clone(),
        missing_objects: plan.missing,
        virtual_missing,
        resources_missing,
    })
}

/// Absolute root of a legacy virtual tree (`<assets>/virtual/<index>`).
pub fn virtual_asset_root(
    assets_root: impl AsRef<Path>,
    index_id: &str,
) -> Result<PathBuf, StorageError> {
    validate_index_id(index_id)?;
    safe_join(assets_root, Path::new(VIRTUAL_DIR).join(index_id)).map_err(|error| {
        StorageError::InvalidPath {
            path: format!("{VIRTUAL_DIR}/{index_id}"),
            reason: error.to_string(),
        }
    })
}

/// Absolute root of a pre-1.6 resources tree (`<game>/resources`).
pub fn resources_root(game_dir: impl AsRef<Path>) -> PathBuf {
    game_dir.as_ref().join(RESOURCES_DIR)
}

fn materialize_tree(
    assets_root: &Path,
    destination: &Path,
    index: &AssetIndex,
    policy: LinkPolicy,
) -> Result<AssetMaterialization, StorageError> {
    std::fs::create_dir_all(destination).map_err(|error| StorageError::io(destination, error))?;

    let mut report = AssetMaterialization {
        index_id: index.id.clone(),
        destination: destination.to_path_buf(),
        copied: 0,
        already_present: 0,
        replaced: 0,
        failures: Vec::new(),
    };

    for object in &index.objects {
        let source = match object.object_path(assets_root) {
            Ok(path) => path,
            Err(error) => {
                report.failures.push(AssetFailure {
                    name: object.name.clone(),
                    reason: error.to_string(),
                });
                continue;
            }
        };

        match std::fs::metadata(&source) {
            Ok(metadata) if metadata.is_file() && metadata.len() == object.size => {}
            Ok(_) => {
                report.failures.push(AssetFailure {
                    name: object.name.clone(),
                    reason: format!(
                        "stored object has the wrong size (expected {} bytes)",
                        object.size
                    ),
                });
                continue;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                report.failures.push(AssetFailure {
                    name: object.name.clone(),
                    reason: "stored object is missing".to_owned(),
                });
                continue;
            }
            Err(error) => return Err(StorageError::io(&source, error)),
        }

        if !verify_file(&source, &object.hash).map_err(StorageError::from)? {
            report.failures.push(AssetFailure {
                name: object.name.clone(),
                reason: "stored object hash does not match the index".to_owned(),
            });
            continue;
        }

        let target = safe_join(destination, Path::new(&object.name)).map_err(|error| {
            StorageError::InvalidPath {
                path: object.name.clone(),
                reason: error.to_string(),
            }
        })?;

        let existed = match std::fs::metadata(&target) {
            Ok(metadata) => {
                if !metadata.is_file() {
                    report.failures.push(AssetFailure {
                        name: object.name.clone(),
                        reason: "destination exists and is not a regular file".to_owned(),
                    });
                    continue;
                }
                if verify_file(&target, &object.hash).map_err(StorageError::from)? {
                    report.already_present += 1;
                    continue;
                }
                true
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(StorageError::io(&target, error)),
        };

        link_into(&source, &target, policy)?;
        if existed {
            report.replaced += 1;
        } else {
            report.copied += 1;
        }
    }

    Ok(report)
}

fn tree_status(destination: &Path, index: &AssetIndex) -> Result<TreeStatus, StorageError> {
    if missing_names(destination, index)?.is_empty() {
        Ok(TreeStatus::Ready)
    } else {
        Ok(TreeStatus::Incomplete)
    }
}

fn missing_names(destination: &Path, index: &AssetIndex) -> Result<Vec<String>, StorageError> {
    let mut missing = Vec::new();
    for object in &index.objects {
        let target = safe_join(destination, Path::new(&object.name)).map_err(|error| {
            StorageError::InvalidPath {
                path: object.name.clone(),
                reason: error.to_string(),
            }
        })?;
        let ok = match std::fs::metadata(&target) {
            Ok(metadata) => metadata.is_file() && metadata.len() == object.size,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(StorageError::io(&target, error)),
        };
        if !ok {
            missing.push(object.name.clone());
        }
    }
    Ok(missing)
}

fn object_present(assets_root: &Path, object: &AssetObject) -> Result<bool, StorageError> {
    let path = object.object_path(assets_root)?;
    match std::fs::metadata(&path) {
        Ok(metadata) => Ok(metadata.is_file() && metadata.len() == object.size),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(StorageError::io(path, error)),
    }
}

fn validate_index_id(index_id: &str) -> Result<(), StorageError> {
    asset_index_relative_path(index_id).map(|_| ())
}

fn validate_logical_path(name: &str) -> Result<(), StorageError> {
    if name.is_empty() {
        return Err(StorageError::InvalidPath {
            path: name.to_owned(),
            reason: "asset name is empty".to_owned(),
        });
    }
    if name.contains('\\') {
        return Err(StorageError::InvalidPath {
            path: name.to_owned(),
            reason: "asset names use forward slashes only".to_owned(),
        });
    }
    launcher_utils::validate_relative_path(Path::new(name)).map_err(|error| {
        StorageError::InvalidPath {
            path: name.to_owned(),
            reason: error.to_string(),
        }
    })
}

#[derive(Debug, Deserialize)]
struct RawAssetIndex {
    #[serde(default)]
    objects: BTreeMap<String, RawAssetEntry>,
    #[serde(default, rename = "virtual")]
    virtual_tree: bool,
    #[serde(default)]
    map_to_resources: bool,
}

#[derive(Debug, Deserialize)]
struct RawAssetEntry {
    hash: String,
    size: u64,
}

/// SHA-1 of a byte slice, used by callers that build index fixtures.
#[cfg(test)]
fn sha1_bytes(bytes: &[u8]) -> Result<ContentHash, StorageError> {
    let hex = launcher_utils::hash_reader(HashAlgorithm::Sha1, bytes)
        .map_err(|error| StorageError::io("<asset bytes>", error))?;
    ContentHash::new(HashAlgorithm::Sha1, hex).map_err(StorageError::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use launcher_utils::HashAlgorithm;

    const OGG: &[u8] = b"fake ogg bytes";
    const PNG: &[u8] = b"fake png bytes";

    fn write_object(root: &Path, name: &str, bytes: &[u8]) -> AssetObject {
        let hash = sha1_bytes(bytes).expect("hash");
        let object = AssetObject::new(name, hash.clone(), bytes.len() as u64).expect("object");
        let path = asset_path(root, &hash).expect("path");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, bytes).expect("write object");
        object
    }

    fn index_json(
        objects: &[(&str, &AssetObject)],
        virtual_tree: bool,
        resources: bool,
    ) -> Vec<u8> {
        let mut map = serde_json::Map::new();
        for (name, object) in objects {
            map.insert(
                (*name).to_owned(),
                serde_json::json!({
                    "hash": object.hash.hex,
                    "size": object.size,
                }),
            );
        }
        let mut root = serde_json::json!({ "objects": map });
        if virtual_tree {
            root["virtual"] = serde_json::Value::Bool(true);
        }
        if resources {
            root["map_to_resources"] = serde_json::Value::Bool(true);
        }
        serde_json::to_vec(&root).expect("json")
    }

    #[test]
    fn index_round_trips_and_plan_separates_present_and_missing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let first = write_object(root, "minecraft/sounds/a.ogg", OGG);
        let second = AssetObject::new(
            "minecraft/textures/b.png",
            sha1_bytes(PNG).expect("hash"),
            PNG.len() as u64,
        )
        .expect("object");

        let bytes = index_json(
            &[
                ("minecraft/sounds/a.ogg", &first),
                ("minecraft/textures/b.png", &second),
            ],
            false,
            false,
        );
        let path = store_index(root, "1.21", &bytes).expect("store");
        assert!(path.ends_with("indexes/1.21.json"));

        let index = load_index(root, "1.21").expect("load");
        assert_eq!(index.len(), 2);
        assert!(!index.is_virtual());
        assert!(!index.maps_to_resources());

        let plan = plan(root, &index).expect("plan");
        assert_eq!(plan.required.len(), 2);
        assert_eq!(plan.present.len(), 1);
        assert_eq!(plan.missing.len(), 1);
        assert!(!plan.is_complete());
        assert!(verify_object(root, &first).expect("verify present"));
        assert!(!verify_object(root, &second).expect("verify missing"));
    }

    #[test]
    fn wrong_size_or_hash_is_not_present() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let object = AssetObject::new(
            "minecraft/sounds/a.ogg",
            sha1_bytes(OGG).expect("hash"),
            OGG.len() as u64,
        )
        .expect("object");

        let path = object.object_path(root).expect("path");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, b"short").expect("write");
        assert!(!object_present(root, &object).expect("size check"));
        assert!(!verify_object(root, &object).expect("verify size"));

        std::fs::write(&path, OGG).expect("write right size");
        assert!(object_present(root, &object).expect("size check"));
        assert!(verify_object(root, &object).expect("verify good"));
    }

    #[test]
    fn virtual_tree_is_materialized_and_idempotent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let object = write_object(root, "minecraft/sounds/a.ogg", OGG);
        let bytes = index_json(&[("minecraft/sounds/a.ogg", &object)], true, false);
        let index = AssetIndex::parse("legacy", &bytes).expect("index");

        let report = materialize_virtual(root, &index, LinkPolicy::Auto).expect("virtual");
        assert_eq!(report.copied, 1);
        assert!(report.is_complete());
        let target = report.destination.join("minecraft/sounds/a.ogg");
        assert_eq!(std::fs::read(&target).expect("read"), OGG);

        let second = materialize_virtual(root, &index, LinkPolicy::Auto).expect("second");
        assert_eq!(second.copied, 0);
        assert_eq!(second.already_present, 1);
        assert!(second.is_complete());
    }

    #[test]
    fn resources_tree_maps_into_the_game_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let game = dir.path().join("game");
        let object = write_object(root, "sound/a.ogg", OGG);
        let bytes = index_json(&[("sound/a.ogg", &object)], false, true);
        let index = AssetIndex::parse("pre-1.6", &bytes).expect("index");

        let report =
            materialize_resources(root, &game, &index, LinkPolicy::Copy).expect("resources");
        assert_eq!(report.destination, game.join(RESOURCES_DIR));
        assert_eq!(
            std::fs::read(game.join("resources/sound/a.ogg")).expect("read"),
            OGG
        );

        let availability = offline_availability(root, &index, Some(&game)).expect("availability");
        assert_eq!(availability.resources, Some(TreeStatus::Ready));
        assert!(availability.is_available_offline());
    }

    #[test]
    fn availability_reports_missing_trees_and_repair_lists_them() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let object = write_object(root, "minecraft/sounds/a.ogg", OGG);
        let bytes = index_json(&[("minecraft/sounds/a.ogg", &object)], true, true);
        let index = AssetIndex::parse("legacy", &bytes).expect("index");
        let game = dir.path().join("game");

        let availability = offline_availability(root, &index, Some(&game)).expect("availability");
        assert_eq!(availability.virtual_tree, Some(TreeStatus::Incomplete));
        assert_eq!(availability.resources, Some(TreeStatus::Incomplete));
        assert!(!availability.is_available_offline());

        let repair = repair_plan(root, &index, Some(&game)).expect("repair");
        assert!(repair.missing_objects.is_empty());
        assert_eq!(
            repair.virtual_missing,
            vec!["minecraft/sounds/a.ogg".to_owned()]
        );
        assert_eq!(
            repair.resources_missing,
            vec!["minecraft/sounds/a.ogg".to_owned()]
        );
        assert!(!repair.is_complete());
    }

    #[test]
    fn materialization_skips_a_corrupt_object_without_writing_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let object = AssetObject::new(
            "minecraft/sounds/a.ogg",
            sha1_bytes(OGG).expect("hash"),
            OGG.len() as u64,
        )
        .expect("object");
        let path = object.object_path(root).expect("path");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, b"different but same length").expect("write");
        // pad/truncate to the declared size so the size gate passes and the hash gate has to catch it
        let mut bytes = b"different but same length".to_vec();
        bytes.resize(OGG.len(), b'x');
        std::fs::write(&path, bytes).expect("write sized");

        let bytes = index_json(&[("minecraft/sounds/a.ogg", &object)], true, false);
        let index = AssetIndex::parse("legacy", &bytes).expect("index");
        let report = materialize_virtual(root, &index, LinkPolicy::Copy).expect("virtual");
        assert_eq!(report.copied, 0);
        assert_eq!(report.failures.len(), 1);
        assert!(!report.is_complete());
        assert!(!report.destination.join("minecraft/sounds/a.ogg").exists());
    }

    #[test]
    fn hostile_index_paths_and_ids_are_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let object = AssetObject::new(
            "../escape.ogg",
            sha1_bytes(OGG).expect("hash"),
            OGG.len() as u64,
        );
        assert!(matches!(object, Err(StorageError::InvalidPath { .. })));

        let bytes = index_json(
            &[(
                "minecraft/sounds/a.ogg",
                &AssetObject::new(
                    "minecraft/sounds/a.ogg",
                    sha1_bytes(OGG).expect("hash"),
                    OGG.len() as u64,
                )
                .expect("object"),
            )],
            false,
            false,
        );
        assert!(store_index(root, "../index", &bytes).is_err());

        let hostile = serde_json::json!({
            "objects": {
                "../escape.ogg": { "hash": sha1_bytes(OGG).expect("hash").hex, "size": 3 }
            }
        });
        let hostile = serde_json::to_vec(&hostile).expect("json");
        assert!(AssetIndex::parse("legacy", &hostile).is_err());
    }

    #[test]
    fn materialize_refuses_an_index_without_the_flag() {
        let dir = tempfile::tempdir().expect("tempdir");
        let index = AssetIndex::parse("1.21", br#"{"objects":{}}"#).expect("index");
        let error =
            materialize_virtual(dir.path(), &index, LinkPolicy::Copy).expect_err("no virtual flag");
        assert!(matches!(error, StorageError::Unsupported { .. }));
        assert_eq!(
            HashAlgorithm::Sha1,
            sha1_bytes(b"x").expect("hash").algorithm
        );
    }
}
