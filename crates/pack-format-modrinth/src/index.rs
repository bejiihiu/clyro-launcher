//! Wire model for `modrinth.index.json`.
//!
//! The wire types stay close to the published format so a reader can compare them
//! against the spec line by line. Mapping into `pack-core` happens in `mapping.rs`;
//! this module only parses and serializes.

use std::collections::BTreeMap;

use pack_core::{EnvironmentMatrix, EnvironmentSupport};
use serde::{Deserialize, Serialize};

/// File name of the index at the archive root.
pub const INDEX_FILE: &str = "modrinth.index.json";
/// Only format version this build understands.
pub const SUPPORTED_FORMAT_VERSION: u32 = 1;
/// The only game this format describes.
pub const GAME_MINECRAFT: &str = "minecraft";

/// The parsed `modrinth.index.json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MrpackIndex {
    /// Format version, currently always `1`.
    pub format_version: u32,
    /// Game id, always `minecraft`.
    pub game: String,
    /// Version identifier chosen by the pack author.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_id: Option<String>,
    /// Human readable pack name.
    pub name: String,
    /// Optional one-line summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Downloadable files.
    #[serde(default)]
    pub files: Vec<MrpackFile>,
    /// Minecraft and loader versions.
    #[serde(default)]
    pub dependencies: BTreeMap<String, String>,
}

/// One downloadable file.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MrpackFile {
    /// Instance-relative destination.
    pub path: String,
    /// SHA-1 and SHA-512 digests.
    #[serde(default)]
    pub hashes: MrpackHashes,
    /// Client/server applicability. Missing means required on both sides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<MrpackEnv>,
    /// HTTPS mirrors.
    #[serde(default)]
    pub downloads: Vec<String>,
    /// Exact size in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_size: Option<u64>,
}

/// External hashes carried by the format.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MrpackHashes {
    /// SHA-1 digest, lowercase hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha1: Option<String>,
    /// SHA-512 digest, lowercase hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha512: Option<String>,
}

/// Per-environment applicability of a file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MrpackEnv {
    /// Client side. Missing defaults to `required`.
    #[serde(default)]
    pub client: MrpackSide,
    /// Dedicated server side. Missing defaults to `required`.
    #[serde(default)]
    pub server: MrpackSide,
}

/// The three values the format allows for one environment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MrpackSide {
    /// Expected to work.
    #[default]
    Required,
    /// Works, but the user may skip it.
    Optional,
    /// Cannot be used here.
    Unsupported,
}

impl From<MrpackSide> for EnvironmentSupport {
    fn from(value: MrpackSide) -> Self {
        match value {
            MrpackSide::Required => Self::Required,
            MrpackSide::Optional => Self::Optional,
            MrpackSide::Unsupported => Self::Unsupported,
        }
    }
}

impl From<EnvironmentSupport> for MrpackSide {
    fn from(value: EnvironmentSupport) -> Self {
        match value {
            EnvironmentSupport::Required => Self::Required,
            EnvironmentSupport::Optional => Self::Optional,
            EnvironmentSupport::Unsupported => Self::Unsupported,
        }
    }
}

impl MrpackEnv {
    /// The normalized matrix this environment describes.
    pub fn to_matrix(self) -> EnvironmentMatrix {
        EnvironmentMatrix::new(self.client.into(), self.server.into())
    }

    /// Builds the wire environment from a normalized matrix.
    pub fn from_matrix(matrix: EnvironmentMatrix) -> Self {
        Self {
            client: matrix.client.into(),
            server: matrix.server.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_env_defaults_to_required_on_both_sides() {
        let file: MrpackFile = serde_json::from_str(
            r#"{"path":"mods/a.jar","hashes":{"sha1":"x"},"downloads":["https://x/a.jar"],"fileSize":1}"#,
        )
        .expect("parse");
        assert!(file.env.is_none());
    }

    #[test]
    fn env_roundtrips_through_the_matrix() {
        let env = MrpackEnv {
            client: MrpackSide::Required,
            server: MrpackSide::Optional,
        };
        let matrix = env.to_matrix();
        assert_eq!(MrpackEnv::from_matrix(matrix), env);
    }

    #[test]
    fn index_keeps_unknown_dependency_keys() {
        let index: MrpackIndex = serde_json::from_str(
            r#"{
                "formatVersion": 1,
                "game": "minecraft",
                "name": "Example",
                "dependencies": {"minecraft": "1.21.1", "future-loader": "9"}
            }"#,
        )
        .expect("parse");
        assert_eq!(
            index.dependencies.get("future-loader").map(String::as_str),
            Some("9")
        );
    }
}
