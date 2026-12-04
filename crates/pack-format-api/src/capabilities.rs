//! What a target format can and cannot express.
//!
//! An exporter answers this before it is asked to write anything. The caller can
//! then show a compatibility table, refuse a lossy target, or explain why a pack
//! needs two separate exports instead of one. Every entry is a boolean plus an
//! optional human explanation, so a format can say "yes, but only X" without
//! inventing another enum.

use serde::{Deserialize, Serialize};

/// A single capability flag with an optional explanation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capability {
    /// Whether the format supports the capability at all.
    pub supported: bool,
    /// Extra qualification, shown in the export review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl Capability {
    /// Fully supported, no caveat.
    pub const fn yes() -> Self {
        Self {
            supported: true,
            detail: None,
        }
    }

    /// Not supported by the format.
    pub const fn no() -> Self {
        Self {
            supported: false,
            detail: None,
        }
    }

    /// Supported with a caveat.
    pub fn limited(detail: impl Into<String>) -> Self {
        Self {
            supported: true,
            detail: Some(detail.into()),
        }
    }

    /// Supported, but with a machine-readable note attached.
    pub fn with_detail(self, detail: impl Into<String>) -> Self {
        Self {
            supported: self.supported,
            detail: Some(detail.into()),
        }
    }

    /// True when the capability is usable, even if qualified.
    pub const fn is_usable(&self) -> bool {
        self.supported
    }
}

impl Default for Capability {
    fn default() -> Self {
        Self::no()
    }
}

/// Which artifact source families the format can carry through an export.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderSourceSupport {
    /// Modrinth project/version/file ids.
    pub modrinth: Capability,
    /// CurseForge numeric project and file ids.
    pub curseforge: Capability,
    /// Plain HTTPS download URLs.
    pub direct: Capability,
    /// Git repositories pinned to a commit.
    pub git: Capability,
    /// Content-addressed artifact stores.
    pub artifact_store: Capability,
    /// Files carried inside the pack itself.
    pub embedded: Capability,
}

/// Which client/server rules the format understands.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SideRuleSupport {
    /// Client-only entries.
    pub client: Capability,
    /// Server-only entries.
    pub server: Capability,
    /// Entries that apply to both sides.
    pub both: Capability,
    /// Explicit per-environment support matrices.
    pub optional_matrix: Capability,
}

/// Which override layers the format can represent.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OverrideSupport {
    /// Overrides applied everywhere.
    pub common: Capability,
    /// Overrides layered on for clients.
    pub client: Capability,
    /// Overrides layered on for servers.
    pub server: Capability,
}

/// Full capability matrix of one format.
///
/// The field list mirrors the conversion matrix in the format specification so a
/// reviewer can compare two formats side by side without guessing.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FormatCapabilities {
    /// Pack name, version, authors, links and description.
    pub metadata: Capability,
    /// Exact file versions and hashes instead of ranges or "latest".
    pub exact_pins: Capability,
    /// Source identifiers per content provider.
    pub provider_sources: ProviderSourceSupport,
    /// Client/server applicability rules.
    pub side_rules: SideRuleSupport,
    /// Common, client and server override layers.
    pub overrides: OverrideSupport,
    /// Git history or repository structure around the pack.
    pub git_history: Capability,
    /// Named release channels.
    pub channels: Capability,
    /// Per-file merge rules for user edits.
    pub merge_rules: Capability,
    /// Files embedded in the pack archive itself.
    pub embedded_files: Capability,
    /// Release signatures over metadata or the lock digest.
    pub signatures: Capability,
    /// Free-form notes that do not fit a flag.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

impl FormatCapabilities {
    /// All flags unsupported; useful as a base for explicit construction.
    pub fn none() -> Self {
        Self::default()
    }

    /// True when every capability in the matrix is supported.
    pub fn is_complete(&self) -> bool {
        self.metadata.is_usable()
            && self.exact_pins.is_usable()
            && self.provider_sources.modrinth.is_usable()
            && self.provider_sources.curseforge.is_usable()
            && self.provider_sources.direct.is_usable()
            && self.provider_sources.git.is_usable()
            && self.provider_sources.artifact_store.is_usable()
            && self.provider_sources.embedded.is_usable()
            && self.side_rules.client.is_usable()
            && self.side_rules.server.is_usable()
            && self.side_rules.both.is_usable()
            && self.side_rules.optional_matrix.is_usable()
            && self.overrides.common.is_usable()
            && self.overrides.client.is_usable()
            && self.overrides.server.is_usable()
            && self.git_history.is_usable()
            && self.channels.is_usable()
            && self.merge_rules.is_usable()
            && self.embedded_files.is_usable()
            && self.signatures.is_usable()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_roundtrip_through_json() {
        let mut capabilities = FormatCapabilities::none();
        capabilities.metadata = Capability::yes();
        capabilities.overrides.client = Capability::limited("client layer only");
        capabilities.notes.push("test fixture".to_owned());

        let json = serde_json::to_string(&capabilities).expect("serialize");
        let back: FormatCapabilities = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, capabilities);
        assert!(back.metadata.supported);
        assert_eq!(
            back.overrides.client.detail.as_deref(),
            Some("client layer only")
        );
    }

    #[test]
    fn empty_matrix_is_incomplete() {
        assert!(!FormatCapabilities::none().is_complete());
    }

    #[test]
    fn partial_support_still_counts_as_usable() {
        let capability = Capability::limited("only with hashes");
        assert!(capability.is_usable());
        assert_eq!(capability.detail.as_deref(), Some("only with hashes"));
    }
}
