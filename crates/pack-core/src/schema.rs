//! Schema versions, supported capabilities and the compatibility rules that decide
//! what happens when a document comes from another build.
//!
//! The rules are deliberately asymmetric:
//!
//! - an older document is migrated forward before it is deserialized;
//! - the current version parses with unknown *optional* fields ignored, so a newer
//!   writer that only added fields keeps working;
//! - anything that would change what gets installed and that this build does not
//!   understand is an error: an unknown required feature, an unknown loader, an
//!   unknown artifact source, an unknown artifact kind;
//! - a document from a future schema version is rejected instead of guessed at.
//!
//! Capabilities are the explicit channel for "this document needs more than the
//! schema version implies". A pack that lists `sources.embedded` will not be
//! installed by a build that does not know embedded sources, even though the field
//! itself would parse fine.

use std::collections::BTreeSet;

use crate::error::{FormatKind, PackError};
use crate::model::dependency::DependencyKind;
use crate::model::manifest::PackManifest;
use crate::model::runtime::LoaderType;

/// Current `pack.toml` schema version.
pub const MANIFEST_SCHEMA_VERSION: u32 = 1;
/// Current `pack.lock.json` schema version.
pub const LOCK_SCHEMA_VERSION: u32 = 1;

/// Manifest versions this build can read, ascending.
pub const SUPPORTED_MANIFEST_VERSIONS: &[u32] = &[0, MANIFEST_SCHEMA_VERSION];
/// Lock versions this build can read, ascending.
pub const SUPPORTED_LOCK_VERSIONS: &[u32] = &[0, LOCK_SCHEMA_VERSION];

/// Capability identifiers understood by this build.
pub const KNOWN_CAPABILITIES: &[&str] = &[
    "sides.optional",
    "overrides.client",
    "overrides.server",
    "sources.direct",
    "sources.git",
    "sources.artifact_store",
    "sources.embedded",
    "distribution.fork",
    "java.minimum_major",
    "channels.custom",
    "dependencies.incompatible",
    "release.git_tag",
    "release.min_launcher_version",
];

/// Artifact source tags understood by this build.
pub const KNOWN_SOURCE_TAGS: &[&str] = &[
    "modrinth",
    "curseforge",
    "direct",
    "git",
    "artifact_store",
    "embedded",
];

/// The feature set of one build. Tests and older builds can narrow it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SupportedCapabilities {
    features: BTreeSet<String>,
}

impl SupportedCapabilities {
    /// Everything this build implements.
    pub fn current() -> Self {
        Self {
            features: KNOWN_CAPABILITIES
                .iter()
                .map(|id| (*id).to_owned())
                .collect(),
        }
    }

    /// An empty set, useful to test the gate itself.
    pub fn none() -> Self {
        Self {
            features: BTreeSet::new(),
        }
    }

    /// Adds a project-specific capability.
    pub fn with_feature(mut self, feature: impl Into<String>) -> Self {
        self.features.insert(feature.into());
        self
    }

    /// Whether this build implements `feature`.
    pub fn supports(&self, feature: &str) -> bool {
        self.features.contains(feature)
    }

    /// Iterates the supported features in sorted order.
    pub fn features(&self) -> impl Iterator<Item = &str> {
        self.features.iter().map(String::as_str)
    }

    /// Errors when `feature` is not supported.
    pub fn require(&self, feature: &str) -> Result<(), PackError> {
        if self.supports(feature) {
            Ok(())
        } else {
            Err(PackError::UnknownRequiredFeature {
                feature: feature.to_owned(),
            })
        }
    }

    /// Checks everything a parsed manifest declared.
    pub fn require_manifest(&self, manifest: &PackManifest) -> Result<(), PackError> {
        for feature in &manifest.requires {
            self.require(feature)?;
        }
        Ok(())
    }
}

impl Default for SupportedCapabilities {
    fn default() -> Self {
        Self::current()
    }
}

fn check_version(format: FormatKind, found: u32, supported: &[u32]) -> Result<(), PackError> {
    if supported.contains(&found) {
        Ok(())
    } else {
        Err(PackError::UnsupportedFormatVersion {
            format,
            found,
            supported: supported.to_vec(),
        })
    }
}

/// Checks a manifest schema version against what this build reads.
pub fn check_manifest_version(found: u32) -> Result<(), PackError> {
    check_version(FormatKind::Manifest, found, SUPPORTED_MANIFEST_VERSIONS)
}

/// Checks a lock schema version against what this build reads.
pub fn check_lock_version(found: u32) -> Result<(), PackError> {
    check_version(FormatKind::Lock, found, SUPPORTED_LOCK_VERSIONS)
}

/// Reads the schema version of a manifest value.
pub fn manifest_schema_version(value: &toml::Value) -> Result<u32, PackError> {
    let raw = value
        .get("schema_version")
        .ok_or_else(|| PackError::InvalidManifest {
            detail: "missing `schema_version`".to_owned(),
        })?;
    let number = raw.as_integer().ok_or_else(|| PackError::InvalidManifest {
        detail: "`schema_version` must be an integer".to_owned(),
    })?;
    u32::try_from(number).map_err(|_| PackError::InvalidManifest {
        detail: format!("`schema_version` {number} is out of range"),
    })
}

/// Reads the schema version of a lock value.
pub fn lock_schema_version(value: &serde_json::Value) -> Result<u32, PackError> {
    let raw = value
        .get("schemaVersion")
        .ok_or_else(|| PackError::InvalidLock {
            detail: "missing `schemaVersion`".to_owned(),
        })?;
    let number = raw.as_u64().ok_or_else(|| PackError::InvalidLock {
        detail: "`schemaVersion` must be a non-negative integer".to_owned(),
    })?;
    u32::try_from(number).map_err(|_| PackError::InvalidLock {
        detail: format!("`schemaVersion` {number} is out of range"),
    })
}

fn check_declared_capabilities(
    value: &toml::Value,
    capabilities: &SupportedCapabilities,
) -> Result<(), PackError> {
    let Some(requires) = value.get("requires") else {
        return Ok(());
    };
    let Some(items) = requires.as_array() else {
        return Err(PackError::InvalidManifest {
            detail: "`requires` must be an array of feature identifiers".to_owned(),
        });
    };
    for item in items {
        let feature = item.as_str().ok_or_else(|| PackError::InvalidManifest {
            detail: "`requires` entries must be strings".to_owned(),
        })?;
        capabilities.require(feature)?;
    }
    Ok(())
}

fn check_manifest_required_values(
    value: &toml::Value,
    capabilities: &SupportedCapabilities,
) -> Result<(), PackError> {
    check_declared_capabilities(value, capabilities)?;

    if let Some(loader) = value.get("loader")
        && let Some(loader_type) = loader.get("type").and_then(toml::Value::as_str)
    {
        let _: LoaderType = loader_type.parse()?;
    }

    if let Some(dependencies) = value.get("dependencies") {
        let items = dependencies
            .as_array()
            .ok_or_else(|| PackError::InvalidManifest {
                detail: "`dependencies` must be an array of tables".to_owned(),
            })?;
        for item in items {
            if let Some(kind) = item.get("type").and_then(toml::Value::as_str) {
                let _: DependencyKind = kind.parse()?;
            }
        }
    }
    Ok(())
}

/// Reads and checks the manifest schema version from a TOML value, before typed
/// deserialization. Unknown loaders, dependency kinds and declared capabilities are
/// reported here with their typed errors.
pub fn inspect_manifest(
    value: &toml::Value,
    capabilities: &SupportedCapabilities,
) -> Result<u32, PackError> {
    let version = manifest_schema_version(value)?;
    check_manifest_version(version)?;
    if version == MANIFEST_SCHEMA_VERSION {
        check_manifest_required_values(value, capabilities)?;
    }
    Ok(version)
}

fn check_lock_required_values(
    value: &serde_json::Value,
    capabilities: &SupportedCapabilities,
) -> Result<(), PackError> {
    if let Some(requires) = value.get("requires") {
        let items = requires.as_array().ok_or_else(|| PackError::InvalidLock {
            detail: "`requires` must be an array of feature identifiers".to_owned(),
        })?;
        for item in items {
            let feature = item.as_str().ok_or_else(|| PackError::InvalidLock {
                detail: "`requires` entries must be strings".to_owned(),
            })?;
            capabilities.require(feature)?;
        }
    }

    if let Some(artifacts) = value.get("artifacts") {
        let items = artifacts.as_array().ok_or_else(|| PackError::InvalidLock {
            detail: "`artifacts` must be an array".to_owned(),
        })?;
        for artifact in items {
            if let Some(kind) = artifact.get("kind").and_then(serde_json::Value::as_str) {
                let _: crate::model::artifact::ArtifactKind = kind.parse()?;
            }
            if let Some(source) = artifact.get("source")
                && let Some(tag) = source.get("type").and_then(serde_json::Value::as_str)
                && !KNOWN_SOURCE_TAGS.contains(&tag)
            {
                return Err(PackError::UnknownArtifactSource {
                    value: tag.to_owned(),
                });
            }
        }
    }
    Ok(())
}

/// Reads and checks the lock schema version from a JSON value, before typed
/// deserialization.
pub fn inspect_lock(
    value: &serde_json::Value,
    capabilities: &SupportedCapabilities,
) -> Result<u32, PackError> {
    let version = lock_schema_version(value)?;
    check_lock_version(version)?;
    if version == LOCK_SCHEMA_VERSION {
        check_lock_required_values(value, capabilities)?;
    }
    Ok(version)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_capabilities_cover_the_known_list() {
        let capabilities = SupportedCapabilities::current();
        for feature in KNOWN_CAPABILITIES {
            assert!(capabilities.supports(feature), "{feature}");
        }
        assert_eq!(capabilities.features().count(), KNOWN_CAPABILITIES.len());
    }

    #[test]
    fn unknown_capability_is_rejected() {
        let capabilities = SupportedCapabilities::none();
        let error = capabilities
            .require("sources.embedded")
            .expect_err("unknown");
        assert_eq!(error.code(), "unknown_required_feature");
    }

    #[test]
    fn future_version_is_rejected() {
        let error = check_manifest_version(2).expect_err("future");
        assert!(matches!(
            error,
            PackError::UnsupportedFormatVersion { found: 2, .. }
        ));
        assert!(check_manifest_version(0).is_ok());
        assert!(check_lock_version(1).is_ok());
        assert!(check_lock_version(9).is_err());
    }

    #[test]
    fn inspect_manifest_flags_unknown_loader_and_capabilities() {
        let capabilities = SupportedCapabilities::current();

        let value: toml::Value =
            toml::from_str("schema_version = 1\n[loader]\ntype = \"rift\"\nversion = \"1\"\n")
                .expect("toml");
        let error = inspect_manifest(&value, &capabilities).expect_err("loader");
        assert_eq!(error.code(), "unknown_required_feature");

        let value: toml::Value =
            toml::from_str("schema_version = 1\nrequires = [\"teleporters\"]\n").expect("toml");
        let error = inspect_manifest(&value, &capabilities).expect_err("capability");
        assert!(error.to_string().contains("teleporters"));
    }

    #[test]
    fn inspect_lock_flags_unknown_source_tags() {
        let capabilities = SupportedCapabilities::current();
        let value = serde_json::json!({
            "schemaVersion": 1,
            "artifacts": [{ "kind": "mod", "source": { "type": "ftp" } }]
        });
        let error = inspect_lock(&value, &capabilities).expect_err("source");
        assert_eq!(error.code(), "unknown_artifact_source");
    }

    #[test]
    fn missing_versions_are_typed() {
        let capabilities = SupportedCapabilities::current();
        let error = inspect_manifest(&toml::Value::Table(Default::default()), &capabilities)
            .expect_err("missing");
        assert_eq!(error.code(), "invalid_manifest");
        let error = inspect_lock(&serde_json::json!({}), &capabilities).expect_err("missing");
        assert_eq!(error.code(), "invalid_lock");
    }
}
