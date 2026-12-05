//! Wire model for `manifest.json` v1.
//!
//! The types stay close to the published CurseForge format so a reader can compare
//! them with the spec line by line. CurseForge writes `projectID`/`fileID` with a
//! capital `ID`, which is not what `camelCase` produces, so those two fields are
//! renamed explicitly. Mapping into `pack-core` lives in `mapping.rs`.

use serde::{Deserialize, Serialize};

/// File name of the manifest at the archive root.
pub const MANIFEST_FILE: &str = "manifest.json";
/// Only manifest version this build reads and writes.
pub const SUPPORTED_MANIFEST_VERSION: u32 = 1;
/// The only `manifestType` this format uses.
pub const MANIFEST_TYPE: &str = "minecraftModpack";
/// Default folder copied over the instance root.
pub const DEFAULT_OVERRIDES_DIR: &str = "overrides";

/// The parsed `manifest.json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CurseForgeManifest {
    /// Minecraft version and loaders.
    pub minecraft: MinecraftSection,
    /// Always `minecraftModpack`.
    pub manifest_type: String,
    /// Format version, currently always `1`.
    pub manifest_version: u32,
    /// Human readable pack name.
    pub name: String,
    /// Pack version chosen by the author.
    pub version: String,
    /// Single author string; the format has no author list.
    #[serde(default)]
    pub author: String,
    /// Files resolved through the CurseForge API.
    #[serde(default)]
    pub files: Vec<ManifestFile>,
    /// Directory copied over the instance root.
    #[serde(default = "default_overrides_dir")]
    pub overrides: String,
}

/// The `minecraft` object.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MinecraftSection {
    /// Minecraft version, for example `1.20.1`.
    pub version: String,
    /// Loader entries. Empty means vanilla.
    #[serde(default)]
    pub mod_loaders: Vec<ModLoader>,
}

/// One loader entry, for example `{ "id": "forge-47.2.0", "primary": true }`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModLoader {
    /// `forge-`, `neoforge-`, `fabric-` or `quilt-` followed by the build version.
    pub id: String,
    /// Whether this is the loader the pack was built for.
    #[serde(default)]
    pub primary: bool,
}

/// One `files[]` entry. Only ids and a required hint; the provider resolves the rest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestFile {
    /// CurseForge project id.
    #[serde(rename = "projectID")]
    pub project_id: u64,
    /// CurseForge file id.
    #[serde(rename = "fileID")]
    pub file_id: u64,
    /// Per-file hint, not a client/server side model. Defaults to required.
    #[serde(default = "default_required")]
    pub required: bool,
}

fn default_overrides_dir() -> String {
    DEFAULT_OVERRIDES_DIR.to_owned()
}

fn default_required() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_names_match_the_published_shape() {
        let manifest: CurseForgeManifest = serde_json::from_str(
            r#"{
                "minecraft": {"version": "1.20.1", "modLoaders": [{"id": "forge-47.2.0", "primary": true}]},
                "manifestType": "minecraftModpack",
                "manifestVersion": 1,
                "name": "Example",
                "version": "1.0.0",
                "author": "Author",
                "files": [{"projectID": 123, "fileID": 456, "required": true}],
                "overrides": "overrides"
            }"#,
        )
        .expect("parse");
        assert_eq!(manifest.files[0].project_id, 123);
        assert_eq!(manifest.files[0].file_id, 456);
        assert!(manifest.minecraft.mod_loaders[0].primary);
    }

    #[test]
    fn missing_optional_fields_take_safe_defaults() {
        let manifest: CurseForgeManifest = serde_json::from_str(
            r#"{
                "minecraft": {"version": "1.21.1"},
                "manifestType": "minecraftModpack",
                "manifestVersion": 1,
                "name": "Example",
                "version": "1.0.0"
            }"#,
        )
        .expect("parse");
        assert!(manifest.files.is_empty());
        assert!(manifest.minecraft.mod_loaders.is_empty());
        assert_eq!(manifest.overrides, DEFAULT_OVERRIDES_DIR);
    }

    #[test]
    fn file_required_defaults_to_true() {
        let file: ManifestFile =
            serde_json::from_str(r#"{"projectID": 1, "fileID": 2}"#).expect("parse");
        assert!(file.required);
    }
}
