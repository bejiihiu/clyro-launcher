//! Runtime facts the pack depends on: game version, mod loader and Java.
//!
//! These are deliberately plain strings for Minecraft and loader versions. Neither
//! follows Semantic Versioning (snapshots look like `24w14a`, Forge builds like
//! `47.2.0`), so parsing them as semver would reject valid data.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::PackError;

/// Target game, normally Minecraft.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameRef {
    /// Game identifier, always a slug.
    #[serde(default = "default_game_id")]
    pub id: String,
    /// Exact game version.
    pub version: String,
}

fn default_game_id() -> String {
    "minecraft".to_owned()
}

impl GameRef {
    /// Builds a Minecraft reference.
    pub fn minecraft(version: impl Into<String>) -> Self {
        Self {
            id: default_game_id(),
            version: version.into(),
        }
    }
}

/// Supported mod loaders.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum LoaderType {
    /// No loader, plain Minecraft.
    Vanilla,
    /// Fabric.
    Fabric,
    /// Quilt.
    Quilt,
    /// Forge.
    Forge,
    /// NeoForge.
    NeoForge,
}

impl LoaderType {
    /// Wire token, also used as a directory and log field.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Vanilla => "vanilla",
            Self::Fabric => "fabric",
            Self::Quilt => "quilt",
            Self::Forge => "forge",
            Self::NeoForge => "neoforge",
        }
    }
}

impl fmt::Display for LoaderType {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for LoaderType {
    type Err = PackError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "vanilla" => Ok(Self::Vanilla),
            "fabric" => Ok(Self::Fabric),
            "quilt" => Ok(Self::Quilt),
            "forge" => Ok(Self::Forge),
            "neoforge" => Ok(Self::NeoForge),
            other => Err(PackError::UnknownRequiredFeature {
                feature: format!("loader.type={other}"),
            }),
        }
    }
}

impl TryFrom<String> for LoaderType {
    type Error = PackError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<LoaderType> for String {
    fn from(value: LoaderType) -> Self {
        value.as_str().to_owned()
    }
}

/// Loader and its exact build.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoaderRef {
    /// Loader family.
    #[serde(rename = "type")]
    pub loader_type: LoaderType,
    /// Exact loader build string, provider specific.
    pub version: String,
}

impl LoaderRef {
    /// Builds a loader reference.
    pub fn new(loader_type: LoaderType, version: impl Into<String>) -> Self {
        Self {
            loader_type,
            version: version.into(),
        }
    }
}

/// Java requirement of the pack.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JavaRequirement {
    /// Java major version the pack was built against.
    pub major: u32,
    /// Oldest Java major that can still run the pack.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimum_major: Option<u32>,
}

impl JavaRequirement {
    /// Requires exactly this major version.
    pub const fn exact(major: u32) -> Self {
        Self {
            major,
            minimum_major: Some(major),
        }
    }

    /// True when `available` satisfies both the build target and the floor.
    pub const fn is_satisfied_by(self, available: u32) -> bool {
        available >= self.floor()
    }

    /// The effective minimum major version.
    pub const fn floor(self) -> u32 {
        match self.minimum_major {
            Some(minimum) if minimum > self.major => minimum,
            _ => self.major,
        }
    }
}

/// Runtime block of the lock: everything needed to reproduce the environment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockedRuntime {
    /// Game version.
    pub game: GameRef,
    /// Loader build, absent for vanilla.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader: Option<LoaderRef>,
    /// Java requirement, absent when the pack does not care.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub java: Option<JavaRequirement>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_loader_is_a_typed_feature_error() {
        let error = "rift".parse::<LoaderType>().expect_err("unknown loader");
        assert_eq!(error.code(), "unknown_required_feature");
        assert!(error.to_string().contains("loader.type=rift"));
    }

    #[test]
    fn loader_roundtrips_through_string() {
        for loader in [
            LoaderType::Vanilla,
            LoaderType::Fabric,
            LoaderType::Quilt,
            LoaderType::Forge,
            LoaderType::NeoForge,
        ] {
            let text = serde_json::to_string(&loader).expect("serialize");
            let back: LoaderType = serde_json::from_str(&text).expect("deserialize");
            assert_eq!(loader, back);
        }
    }

    #[test]
    fn java_floor_wins_over_build_target() {
        let requirement = JavaRequirement {
            major: 21,
            minimum_major: Some(17),
        };
        assert_eq!(requirement.floor(), 21);
        assert!(requirement.is_satisfied_by(21));
        assert!(!requirement.is_satisfied_by(17));
    }
}
