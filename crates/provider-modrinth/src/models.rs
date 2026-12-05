//! Wire models for Modrinth API v2.
//!
//! These structs mirror the JSON, not our domain model. Unknown fields are
//! ignored on purpose (Modrinth adds fields over time), while the fields we do
//! read are typed. Mapping into the provider contract lives in [`crate::provider`].
//!
//! Field names follow the API (`project_id`, `version_number`, ...) so the
//! parser stays readable next to the docs.

use std::fmt;

use pack_core::{EnvironmentMatrix, EnvironmentSupport, Side};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// One Modrinth project.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    /// Stable project id (base62).
    pub id: String,
    /// Human slug; can change, so never use it as the only key.
    #[serde(default)]
    pub slug: String,
    /// Display title.
    #[serde(default)]
    pub title: String,
    /// One-line summary.
    #[serde(default)]
    pub description: String,
    /// Long description (markdown). Not used by the resolver.
    #[serde(default)]
    pub body: String,
    /// `mod`, `modpack`, `resourcepack` or `shader`.
    #[serde(default)]
    pub project_type: String,
    /// Featured categories, loaders included.
    #[serde(default)]
    pub categories: Vec<String>,
    /// Extra categories the project opted into.
    #[serde(default)]
    pub additional_categories: Vec<String>,
    /// Environments any version of this project supports.
    #[serde(default)]
    pub environment: Vec<Environment>,
    /// Every game version the project supports.
    #[serde(default)]
    pub game_versions: Vec<String>,
    /// Every loader the project supports.
    #[serde(default)]
    pub loaders: Vec<String>,
    /// License block.
    #[serde(default)]
    pub license: Option<License>,
    /// Version ids, newest first as the API returns them.
    #[serde(default)]
    pub versions: Vec<String>,
    /// Total downloads.
    #[serde(default)]
    pub downloads: u64,
    /// Follower count.
    #[serde(default)]
    pub followers: u64,
    /// Icon URL.
    #[serde(default)]
    pub icon_url: Option<String>,
    /// Source repository.
    #[serde(default)]
    pub source_url: Option<String>,
    /// Issue tracker.
    #[serde(default)]
    pub issues_url: Option<String>,
    /// Wiki.
    #[serde(default)]
    pub wiki_url: Option<String>,
    /// Discord invite.
    #[serde(default)]
    pub discord_url: Option<String>,
}

/// SPDX license block on a project.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct License {
    /// SPDX id such as `MIT`.
    #[serde(default)]
    pub id: String,
    /// Human-readable name.
    #[serde(default)]
    pub name: String,
    /// License URL.
    #[serde(default)]
    pub url: Option<String>,
}

/// One search response.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResult {
    /// Result page.
    #[serde(default)]
    pub hits: Vec<SearchHit>,
    /// Offset the page started at.
    #[serde(default)]
    pub offset: usize,
    /// Requested page size.
    #[serde(default)]
    pub limit: usize,
    /// Total matches, not just this page.
    #[serde(default)]
    pub total_hits: u64,
}

/// One project in a search page.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    /// Stable project id.
    pub project_id: String,
    /// Project kind for search (`mod`, `modpack`, `resourcepack`, `shader`).
    #[serde(default)]
    pub project_type: String,
    /// Human slug.
    #[serde(default)]
    pub slug: String,
    /// Display title.
    #[serde(default)]
    pub title: String,
    /// Summary.
    #[serde(default)]
    pub description: String,
    /// Author username.
    #[serde(default)]
    pub author: String,
    /// Featured categories, loaders included.
    #[serde(default)]
    pub categories: Vec<String>,
    /// Categories shown by the site.
    #[serde(default)]
    pub display_categories: Vec<String>,
    /// Supported game versions.
    #[serde(default)]
    pub versions: Vec<String>,
    /// Downloads.
    #[serde(default)]
    pub downloads: u64,
    /// Followers.
    #[serde(default)]
    pub follows: u64,
    /// Icon URL.
    #[serde(default)]
    pub icon_url: Option<String>,
    /// Creation timestamp, ISO-8601.
    #[serde(default)]
    pub date_created: Option<String>,
    /// Last update timestamp, ISO-8601.
    #[serde(default)]
    pub date_modified: Option<String>,
    /// Latest version id.
    #[serde(default)]
    pub latest_version: Option<String>,
    /// SPDX license id.
    #[serde(default)]
    pub license: Option<String>,
    /// Environments any version supports.
    #[serde(default)]
    pub environment: Vec<Environment>,
}

/// One version of a project.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Version {
    /// Stable version id.
    pub id: String,
    /// Owning project id.
    pub project_id: String,
    /// Author user id.
    #[serde(default)]
    pub author_id: String,
    /// Display name.
    #[serde(default)]
    pub name: String,
    /// Version string, semver-ish but not guaranteed.
    #[serde(default)]
    pub version_number: String,
    /// Changelog, omitted when `include_changelog=false`.
    #[serde(default)]
    pub changelog: Option<String>,
    /// Publish timestamp, ISO-8601.
    #[serde(default)]
    pub date_published: Option<String>,
    /// Download count.
    #[serde(default)]
    pub downloads: u64,
    /// `release`, `beta` or `alpha`.
    #[serde(default)]
    pub version_type: String,
    /// Moderation status (`listed`, `archived`, `draft`, ...).
    #[serde(default)]
    pub status: String,
    /// Featured flag.
    #[serde(default)]
    pub featured: bool,
    /// Supported game versions.
    #[serde(default)]
    pub game_versions: Vec<String>,
    /// Supported loaders.
    #[serde(default)]
    pub loaders: Vec<String>,
    /// Environment string, see [`Environment`].
    #[serde(default)]
    pub environment: Option<Environment>,
    /// Files belonging to this version.
    #[serde(default)]
    pub files: Vec<VersionFile>,
    /// Declared dependencies.
    #[serde(default)]
    pub dependencies: Vec<Dependency>,
}

/// One downloadable file of a version.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionFile {
    /// Published hashes.
    #[serde(default)]
    pub hashes: FileHashes,
    /// Official CDN URL.
    #[serde(default)]
    pub url: String,
    /// File name as published.
    #[serde(default)]
    pub filename: String,
    /// Whether Modrinth marks this as the version's primary file.
    #[serde(default)]
    pub primary: bool,
    /// Exact size in bytes.
    #[serde(default)]
    pub size: u64,
    /// Optional role (`sources-jar`, `required-resource-pack`, ...).
    #[serde(default)]
    pub file_type: Option<String>,
}

/// Hash map as published by Modrinth.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileHashes {
    /// SHA-1, lowercase hex.
    #[serde(default)]
    pub sha1: Option<String>,
    /// SHA-512, lowercase hex.
    #[serde(default)]
    pub sha512: Option<String>,
    /// SHA-256, currently not published but tolerated for future/foreign fixtures.
    #[serde(default)]
    pub sha256: Option<String>,
}

impl VersionFile {
    /// File name, or the last URL segment when the name is empty.
    pub fn effective_name(&self) -> &str {
        if !self.filename.is_empty() {
            &self.filename
        } else {
            self.url.rsplit('/').next().unwrap_or_default()
        }
    }
}

/// One declared dependency.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dependency {
    /// Exact version id, when pinned.
    #[serde(default)]
    pub version_id: Option<String>,
    /// Target project id.
    #[serde(default)]
    pub project_id: Option<String>,
    /// Display file name, mostly for external dependencies.
    #[serde(default)]
    pub file_name: Option<String>,
    /// `required`, `optional`, `incompatible` or `embedded`.
    #[serde(default)]
    pub dependency_type: String,
}

/// Loader tag.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Loader {
    /// Loader token (`fabric`, `forge`, ...).
    #[serde(default)]
    pub name: String,
    /// Project types this loader can host.
    #[serde(default)]
    pub supported_project_types: Vec<String>,
}

/// Game version tag.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameVersion {
    /// Version string (`1.21.1`, `24w14a`, ...).
    #[serde(default)]
    pub version: String,
    /// `release`, `snapshot`, `old_beta` or `old_alpha`.
    #[serde(default)]
    pub version_type: String,
    /// Release date, ISO-8601.
    #[serde(default)]
    pub date: String,
    /// Whether this is a major version.
    #[serde(default)]
    pub major: bool,
}

/// Category tag.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Category {
    /// Category name.
    #[serde(default)]
    pub name: String,
    /// Project type the category applies to.
    #[serde(default)]
    pub project_type: String,
    /// Grouping header.
    #[serde(default)]
    pub header: String,
    /// Icon name.
    #[serde(default)]
    pub icon: String,
}

/// Environment a version supports.
///
/// Modrinth moved from the old `client_side`/`server_side` pair to this string
/// enum in 2026. Unknown tokens are preserved instead of failing the parse: a new
/// value must not break the whole catalogue.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Environment {
    /// Works on both sides.
    ClientAndServer,
    /// Client only.
    ClientOnly,
    /// Client only, but a server may still accept it.
    ClientOnlyServerOptional,
    /// Singleplayer only.
    SingleplayerOnly,
    /// Dedicated server only.
    ServerOnly,
    /// Server only, but a client may still accept it.
    ServerOnlyClientOptional,
    /// Dedicated server only.
    DedicatedServerOnly,
    /// Either side, not both at once.
    ClientOrServer,
    /// Either side, preferably both.
    ClientOrServerPrefersBoth,
    /// Unrecognised token from a newer API revision.
    Unknown(String),
}

impl Environment {
    /// Map a wire token. Never fails.
    pub fn from_wire(value: &str) -> Self {
        match value {
            "client_and_server" => Self::ClientAndServer,
            "client_only" => Self::ClientOnly,
            "client_only_server_optional" => Self::ClientOnlyServerOptional,
            "singleplayer_only" => Self::SingleplayerOnly,
            "server_only" => Self::ServerOnly,
            "server_only_client_optional" => Self::ServerOnlyClientOptional,
            "dedicated_server_only" => Self::DedicatedServerOnly,
            "client_or_server" => Self::ClientOrServer,
            "client_or_server_prefers_both" => Self::ClientOrServerPrefersBoth,
            other => Self::Unknown(other.to_owned()),
        }
    }

    /// Wire token for this value.
    pub fn as_wire(&self) -> &str {
        match self {
            Self::ClientAndServer => "client_and_server",
            Self::ClientOnly => "client_only",
            Self::ClientOnlyServerOptional => "client_only_server_optional",
            Self::SingleplayerOnly => "singleplayer_only",
            Self::ServerOnly => "server_only",
            Self::ServerOnlyClientOptional => "server_only_client_optional",
            Self::DedicatedServerOnly => "dedicated_server_only",
            Self::ClientOrServer => "client_or_server",
            Self::ClientOrServerPrefersBoth => "client_or_server_prefers_both",
            Self::Unknown(value) => value,
        }
    }

    /// Side this environment implies for pack-core.
    ///
    /// "Optional on one side" becomes an explicit matrix instead of a plain
    /// `Side`, so the resolver can still show why a file is not installed.
    pub fn side(&self) -> Side {
        match self {
            Self::ClientAndServer => Side::Both,
            Self::ClientOnly | Self::SingleplayerOnly => Side::Client,
            Self::ServerOnly | Self::DedicatedServerOnly => Side::Server,
            Self::ClientOnlyServerOptional => Side::Optional(EnvironmentMatrix::new(
                EnvironmentSupport::Required,
                EnvironmentSupport::Optional,
            )),
            Self::ServerOnlyClientOptional => Side::Optional(EnvironmentMatrix::new(
                EnvironmentSupport::Optional,
                EnvironmentSupport::Required,
            )),
            Self::ClientOrServer | Self::ClientOrServerPrefersBoth => Side::Optional(
                EnvironmentMatrix::new(EnvironmentSupport::Optional, EnvironmentSupport::Optional),
            ),
            Self::Unknown(_) => Side::Both,
        }
    }
}

impl fmt::Display for Environment {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_wire())
    }
}

impl Serialize for Environment {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_wire())
    }
}

impl<'de> Deserialize<'de> for Environment {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Ok(Self::from_wire(&value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn environment_unknown_tokens_survive_a_roundtrip() {
        let value: Environment = serde_json::from_str("\"future_side_mode\"").expect("parse");
        assert_eq!(value, Environment::Unknown("future_side_mode".to_owned()));
        let text = serde_json::to_string(&value).expect("serialize");
        assert_eq!(text, "\"future_side_mode\"");
    }

    #[test]
    fn environment_maps_to_sides() {
        assert_eq!(Environment::ClientOnly.side(), Side::Client);
        assert_eq!(Environment::ServerOnly.side(), Side::Server);
        assert_eq!(Environment::ClientAndServer.side(), Side::Both);
        assert!(Environment::ClientOnlyServerOptional.side().is_optional());
    }

    #[test]
    fn unknown_json_fields_are_ignored() {
        let project: Project = serde_json::from_str(
            r#"{"id":"AABBCCDD","slug":"demo","title":"Demo","project_type":"mod","brand_new_field":42}"#,
        )
        .expect("parse");
        assert_eq!(project.id, "AABBCCDD");
        assert_eq!(project.title, "Demo");
    }

    #[test]
    fn version_file_prefers_the_published_name() {
        let file = VersionFile {
            filename: "foo.jar".into(),
            url: "https://cdn.example.org/bar.jar".into(),
            ..VersionFile::default()
        };
        assert_eq!(file.effective_name(), "foo.jar");
        let fallback = VersionFile {
            url: "https://cdn.example.org/bar.jar".into(),
            ..VersionFile::default()
        };
        assert_eq!(fallback.effective_name(), "bar.jar");
    }
}
