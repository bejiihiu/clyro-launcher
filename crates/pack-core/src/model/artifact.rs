//! Artifacts: the unit of content that ends up inside an instance.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::PackError;
use crate::model::hashes::ArtifactHashes;
use crate::model::ids::ArtifactId;
use crate::model::side::Side;
use crate::model::source::ArtifactSource;

/// What an artifact is, from the point of view of the game directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    /// A mod jar.
    Mod,
    /// A loose file that is not covered by a more specific kind.
    File,
    /// A resource pack.
    #[serde(rename = "resourcepack")]
    ResourcePack,
    /// A shader pack.
    #[serde(rename = "shaderpack")]
    ShaderPack,
    /// A data pack.
    Datapack,
    /// A configuration file.
    Config,
    /// A script, only ever installed with explicit user consent.
    Script,
    /// An asset file.
    Asset,
    /// Anything else.
    Other,
}

impl ArtifactKind {
    /// Wire token.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mod => "mod",
            Self::File => "file",
            Self::ResourcePack => "resourcepack",
            Self::ShaderPack => "shaderpack",
            Self::Datapack => "datapack",
            Self::Config => "config",
            Self::Script => "script",
            Self::Asset => "asset",
            Self::Other => "other",
        }
    }

    /// Every known kind, in wire order.
    pub const ALL: &'static [Self] = &[
        Self::Mod,
        Self::File,
        Self::ResourcePack,
        Self::ShaderPack,
        Self::Datapack,
        Self::Config,
        Self::Script,
        Self::Asset,
        Self::Other,
    ];
}

impl fmt::Display for ArtifactKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for ArtifactKind {
    type Err = PackError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|kind| kind.as_str() == value)
            .ok_or_else(|| PackError::UnknownRequiredFeature {
                feature: format!("artifact.kind={value}"),
            })
    }
}

/// Free-form information about an artifact, shown in install and update reviews.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactMetadata {
    /// Human readable project or file name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Author or publisher as reported by the source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// License identifier, when the source reports one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    /// Link to the project page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_url: Option<String>,
    /// Version string the source used, kept so a human can compare it with the hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_version: Option<String>,
}

impl ArtifactMetadata {
    /// True when nothing was recorded.
    pub fn is_empty(&self) -> bool {
        self.name.is_none()
            && self.author.is_none()
            && self.license.is_none()
            && self.project_url.is_none()
            && self.provider_version.is_none()
    }
}

/// One fully resolved file of a pack.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artifact {
    /// Stable id inside this pack.
    pub id: ArtifactId,
    /// Content kind.
    pub kind: ArtifactKind,
    /// Instance-relative destination path.
    pub target: String,
    /// Environment applicability.
    pub side: Side,
    /// Whether the pack can be installed without this file.
    pub required: bool,
    /// Exact size in bytes.
    pub size: u64,
    /// Verification hashes.
    pub hashes: ArtifactHashes,
    /// Where to fetch the bytes.
    pub source: ArtifactSource,
    /// Optional descriptive metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<ArtifactMetadata>,
}

impl Artifact {
    /// Name used in validation and UI messages: the id, or the metadata name when
    /// the id alone is not descriptive.
    pub fn label(&self) -> String {
        match self.metadata.as_ref().and_then(|meta| meta.name.as_deref()) {
            Some(name) if !name.is_empty() => format!("{} ({})", self.id, name),
            _ => self.id.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_tokens_match_the_wire() {
        assert_eq!(ArtifactKind::ResourcePack.as_str(), "resourcepack");
        assert_eq!(ArtifactKind::ShaderPack.as_str(), "shaderpack");
        assert_eq!(ArtifactKind::Datapack.as_str(), "datapack");
        for kind in ArtifactKind::ALL {
            let text = serde_json::to_string(kind).expect("serialize");
            assert_eq!(text, format!("\"{}\"", kind.as_str()));
            assert_eq!(kind.as_str().parse::<ArtifactKind>().expect("parse"), *kind);
        }
    }

    #[test]
    fn display_kind_tokens_are_stable() {
        assert_eq!(ArtifactKind::Mod.to_string(), "mod");
        assert_eq!(ArtifactKind::Other.to_string(), "other");
    }

    #[test]
    fn unknown_kind_is_a_typed_feature_error() {
        let error = "binary".parse::<ArtifactKind>().expect_err("unknown");
        assert_eq!(error.code(), "unknown_required_feature");
    }
}
