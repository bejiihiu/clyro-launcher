//! The Mojang `version_manifest_v2.json` model.
//!
//! The manifest is the entry point for everything else: it names the current release/snapshot
//! and carries one URL plus SHA-1 per version. Version ids are opaque (`26.3`, `26.4-rc-1`,
//! `23w01a`, `rd-132211` all live side by side), and the array order is the only ordering the
//! file promises.

use std::fmt;

use launcher_utils::parse_timestamp;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use url::Url;

use crate::error::{Result, parse_json, parse_url, schema};
use crate::id::VersionId;

/// Document name used in parse/schema errors.
const DOCUMENT: &str = "version manifest";

/// Mojang's version channel (`type` field).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum VersionType {
    /// A full release.
    Release,
    /// A snapshot.
    Snapshot,
    /// A beta from the old launcher era.
    OldBeta,
    /// An alpha from the old launcher era.
    OldAlpha,
    /// A channel we have never seen. Kept verbatim so a future Mojang channel does not break
    /// the manifest.
    Other(String),
}

impl VersionType {
    /// Wire spelling.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Release => "release",
            Self::Snapshot => "snapshot",
            Self::OldBeta => "old_beta",
            Self::OldAlpha => "old_alpha",
            Self::Other(value) => value,
        }
    }

    /// Whether this is one of the two pre-1.0 channels.
    pub fn is_legacy(&self) -> bool {
        matches!(self, Self::OldBeta | Self::OldAlpha)
    }

    /// Whether the channel is one of the four Mojang channels we know.
    pub fn is_known(&self) -> bool {
        !matches!(self, Self::Other(_))
    }
}

impl fmt::Display for VersionType {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for VersionType {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Ok(match raw.as_str() {
            "release" => Self::Release,
            "snapshot" => Self::Snapshot,
            "old_beta" => Self::OldBeta,
            "old_alpha" => Self::OldAlpha,
            _ => Self::Other(raw),
        })
    }
}

impl Serialize for VersionType {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

/// `latest` block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatestVersions {
    /// Newest release id.
    pub release: VersionId,
    /// Newest snapshot id.
    pub snapshot: VersionId,
}

/// One `versions[]` entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionEntry {
    /// Opaque version id.
    pub id: VersionId,
    /// Channel.
    #[serde(rename = "type")]
    pub version_type: VersionType,
    /// Per-version JSON URL. Hosts differ between eras, so this is never rewritten.
    pub url: String,
    /// Last modification time as sent by Mojang (RFC 3339).
    #[serde(default)]
    pub time: String,
    /// Release time as sent by Mojang (RFC 3339).
    #[serde(default)]
    pub release_time: String,
    /// SHA-1 of the per-version JSON.
    #[serde(default)]
    pub sha1: Option<String>,
    /// Launcher compliance level (0 before 1.16.4-pre2, 1 after).
    #[serde(default)]
    pub compliance_level: Option<u32>,
    /// Optional security block; kept as JSON because its shape is not documented and varies.
    #[serde(default)]
    pub security: Option<serde_json::Map<String, serde_json::Value>>,
}

impl VersionEntry {
    /// Parse the per-version JSON URL with a typed error.
    pub fn parsed_url(&self) -> Result<Url> {
        parse_url(&self.url)
    }

    /// `releaseTime` as unix seconds.
    pub fn release_time_unix(&self) -> Result<i64> {
        parse_timestamp(&self.release_time).map_err(|error| {
            schema(
                DOCUMENT,
                format!("version `{}` has an invalid releaseTime: {error}", self.id),
            )
        })
    }

    /// Small listing row for the UI.
    pub fn summary(&self) -> VersionSummary {
        VersionSummary {
            id: self.id.clone(),
            version_type: self.version_type.clone(),
            release_time: self.release_time.clone(),
        }
    }
}

/// A compact manifest row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionSummary {
    /// Opaque version id.
    pub id: VersionId,
    /// Channel.
    pub version_type: VersionType,
    /// Release time as sent by Mojang.
    pub release_time: String,
}

/// `version_manifest_v2.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VersionManifest {
    /// Newest release and snapshot.
    pub latest: LatestVersions,
    /// All versions, newest first.
    #[serde(default)]
    pub versions: Vec<VersionEntry>,
}

impl VersionManifest {
    /// Parse and validate a manifest body.
    pub fn parse(body: &str) -> Result<Self> {
        let manifest: Self = parse_json(DOCUMENT, body)?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Look up a version by its exact, opaque id.
    pub fn find(&self, id: &VersionId) -> Option<&VersionEntry> {
        self.versions.iter().find(|entry| &entry.id == id)
    }

    /// The entry named by `latest.release`, when the manifest is internally consistent.
    pub fn latest_release(&self) -> Option<&VersionEntry> {
        self.find(&self.latest.release)
    }

    /// The entry named by `latest.snapshot`, when the manifest is internally consistent.
    pub fn latest_snapshot(&self) -> Option<&VersionEntry> {
        self.find(&self.latest.snapshot)
    }

    /// Releases in manifest order (newest first).
    pub fn releases(&self) -> impl Iterator<Item = &VersionEntry> + '_ {
        self.of_type(VersionType::Release)
    }

    /// Snapshots in manifest order.
    pub fn snapshots(&self) -> impl Iterator<Item = &VersionEntry> + '_ {
        self.of_type(VersionType::Snapshot)
    }

    /// Old beta/alpha versions in manifest order.
    pub fn legacy(&self) -> impl Iterator<Item = &VersionEntry> + '_ {
        self.versions
            .iter()
            .filter(|entry| entry.version_type.is_legacy())
    }

    /// All entries of one channel.
    pub fn of_type<'a>(
        &'a self,
        version_type: VersionType,
    ) -> impl Iterator<Item = &'a VersionEntry> + 'a {
        self.versions
            .iter()
            .filter(move |entry| entry.version_type == version_type)
    }

    /// Compact rows for the UI.
    pub fn summaries(&self) -> Vec<VersionSummary> {
        self.versions.iter().map(VersionEntry::summary).collect()
    }

    fn validate(&self) -> Result<()> {
        if self.versions.is_empty() {
            return Err(schema(DOCUMENT, "versions[] is empty"));
        }
        for (index, entry) in self.versions.iter().enumerate() {
            if entry.id.as_str().trim().is_empty() {
                return Err(schema(
                    DOCUMENT,
                    format!("versions[{index}] has a blank id"),
                ));
            }
            if entry.url.trim().is_empty() {
                return Err(schema(
                    DOCUMENT,
                    format!("version `{}` has an empty url", entry.id),
                ));
            }
            if let Err(error) = parse_url(&entry.url) {
                return Err(schema(
                    DOCUMENT,
                    format!("version `{}` has an invalid url: {error}", entry.id),
                ));
            }
        }
        Ok(())
    }
}
