//! CurseForge wire models.
//!
//! The API is tolerant in practice: optional fields disappear, booleans come
//! back as `null`, and numeric enums are plain integers. Every model here keeps
//! the raw enum value so an unknown future member survives instead of becoming a
//! parse error. Only `id` is required; everything else is defaulted, and a
//! missing required detail becomes a typed provider error where it matters.

use pack_core::{ArtifactHashes, LoaderType, ReleaseChannel, Side};
use pack_resolver::{ProviderDependency, ProviderDependencyKind};
use serde::{Deserialize, Serialize};

/// Envelope used by every non-paginated CurseForge response.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ApiResponse<T> {
    /// Payload.
    pub data: T,
}

/// Envelope used by list endpoints with a pagination block.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Paginated<T> {
    /// Page items.
    #[serde(default)]
    pub data: Vec<T>,
    /// Paging information. The API always sends it, but tests and mirrors may not.
    #[serde(default)]
    pub pagination: Pagination,
}

/// One page of results.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Pagination {
    /// Zero-based index of the first item.
    #[serde(default)]
    pub index: u32,
    /// Requested page size.
    #[serde(default)]
    pub page_size: u32,
    /// Items actually returned.
    #[serde(default)]
    pub result_count: u32,
    /// Total number of matching items.
    #[serde(default)]
    pub total_count: u64,
}

/// Project links reported by CurseForge.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModLinks {
    /// Project page.
    #[serde(default)]
    pub website_url: Option<String>,
    /// Wiki page.
    #[serde(default)]
    pub wiki_url: Option<String>,
    /// Issue tracker.
    #[serde(default)]
    pub issues_url: Option<String>,
    /// Source repository.
    #[serde(default)]
    pub source_url: Option<String>,
}

/// One project author.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModAuthor {
    /// Author id.
    #[serde(default)]
    pub id: u64,
    /// Display name.
    #[serde(default)]
    pub name: String,
    /// Profile URL.
    #[serde(default)]
    pub url: String,
}

/// One CurseForge category or class entry.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Category {
    /// Category id.
    #[serde(default)]
    pub id: u32,
    /// Game id.
    #[serde(default)]
    pub game_id: u64,
    /// Display name.
    #[serde(default)]
    pub name: String,
    /// URL slug.
    #[serde(default)]
    pub slug: String,
    /// Category page.
    #[serde(default)]
    pub url: String,
    /// Icon image.
    #[serde(default)]
    pub icon_url: Option<String>,
    /// Last modification time.
    #[serde(default)]
    pub date_modified: String,
    /// True for a top-level class entry.
    #[serde(default)]
    pub is_class: Option<bool>,
    /// Class this category belongs to.
    #[serde(default)]
    pub class_id: Option<u32>,
    /// Parent category.
    #[serde(default)]
    pub parent_category_id: Option<u32>,
    /// Display order.
    #[serde(default)]
    pub display_index: Option<u32>,
}

/// One hash published by CurseForge.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileHash {
    /// Lowercase hexadecimal digest.
    #[serde(default)]
    pub value: String,
    /// CurseForge `HashAlgo` value: 1 = SHA-1, 2 = MD5.
    #[serde(default)]
    pub algo: u32,
}

impl FileHash {
    /// CurseForge `HashAlgo::Sha1`.
    pub const ALGO_SHA1: u32 = 1;
    /// CurseForge `HashAlgo::Md5`.
    pub const ALGO_MD5: u32 = 2;

    /// Whether this is a SHA-1 digest.
    pub const fn is_sha1(&self) -> bool {
        self.algo == Self::ALGO_SHA1
    }

    /// Whether this is an MD5 digest.
    pub const fn is_md5(&self) -> bool {
        self.algo == Self::ALGO_MD5
    }
}

/// One dependency declared by a file.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileDependency {
    /// Target project id.
    #[serde(default)]
    pub mod_id: u64,
    /// [`FileRelationType`](https://docs.curseforge.com/rest-api/#file-relation-type).
    #[serde(default)]
    pub relation_type: u32,
}

impl FileDependency {
    /// CurseForge `FileRelationType::EmbeddedLibrary`.
    pub const RELATION_EMBEDDED_LIBRARY: u32 = 1;
    /// CurseForge `FileRelationType::OptionalDependency`.
    pub const RELATION_OPTIONAL: u32 = 2;
    /// CurseForge `FileRelationType::RequiredDependency`.
    pub const RELATION_REQUIRED: u32 = 3;
    /// CurseForge `FileRelationType::Tool`.
    pub const RELATION_TOOL: u32 = 4;
    /// CurseForge `FileRelationType::Incompatible`.
    pub const RELATION_INCOMPATIBLE: u32 = 5;
    /// CurseForge `FileRelationType::Include`.
    pub const RELATION_INCLUDE: u32 = 6;

    /// Maps the numeric relation to the resolver's dependency kind.
    pub const fn provider_kind(&self) -> ProviderDependencyKind {
        match self.relation_type {
            Self::RELATION_EMBEDDED_LIBRARY => ProviderDependencyKind::Embedded,
            Self::RELATION_INCOMPATIBLE => ProviderDependencyKind::Incompatible,
            Self::RELATION_REQUIRED | Self::RELATION_INCLUDE => ProviderDependencyKind::Required,
            // Tool is a build-time aid and unknown values are safer as optional.
            _ => ProviderDependencyKind::Optional,
        }
    }

    /// Resolver dependency, keeping the target project id when it is usable.
    pub fn to_provider_dependency(&self) -> ProviderDependency {
        ProviderDependency {
            project_id: (self.mod_id != 0).then(|| self.mod_id.to_string()),
            version_id: None,
            kind: self.provider_kind(),
            name: None,
        }
    }
}

/// Latest-file index entry.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileIndex {
    /// Game version string, e.g. `1.20.1`.
    #[serde(default)]
    pub game_version: String,
    /// File id.
    #[serde(default)]
    pub file_id: u64,
    /// File name.
    #[serde(default)]
    pub filename: String,
    /// Release type enum value.
    #[serde(default)]
    pub release_type: u32,
    /// Game version type id, when present.
    #[serde(default)]
    pub game_version_type_id: Option<u32>,
    /// [`ModLoaderType`](https://docs.curseforge.com/rest-api/#mod-loader-type) value.
    #[serde(default)]
    pub mod_loader: Option<u32>,
}

/// One downloadable file.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModFile {
    /// File id.
    pub id: u64,
    /// Game id.
    #[serde(default)]
    pub game_id: u64,
    /// Owning project id.
    #[serde(default)]
    pub mod_id: u64,
    /// Whether the file is available for download.
    #[serde(default)]
    pub is_available: bool,
    /// Human display name.
    #[serde(default)]
    pub display_name: String,
    /// Exact published file name.
    #[serde(default)]
    pub file_name: String,
    /// [`FileReleaseType`](https://docs.curseforge.com/rest-api/#file-release-type) value.
    #[serde(default)]
    pub release_type: u32,
    /// [`FileStatus`](https://docs.curseforge.com/rest-api/#file-status) value.
    #[serde(default)]
    pub file_status: u32,
    /// SHA-1 and/or MD5 hashes.
    #[serde(default)]
    pub hashes: Vec<FileHash>,
    /// Publication timestamp.
    #[serde(default)]
    pub file_date: String,
    /// Exact size in bytes.
    #[serde(default)]
    pub file_length: u64,
    /// Download counter.
    #[serde(default)]
    pub download_count: u64,
    /// Direct download URL, when the author allowed one.
    #[serde(default)]
    pub download_url: Option<String>,
    /// Game/loader tokens such as `1.20.1`, `Forge`, `Client`.
    #[serde(default)]
    pub game_versions: Vec<String>,
    /// Declared dependencies.
    #[serde(default)]
    pub dependencies: Vec<FileDependency>,
    /// Whether this is a server pack.
    #[serde(default)]
    pub is_server_pack: Option<bool>,
    /// Companion server pack file id.
    #[serde(default)]
    pub server_pack_file_id: Option<u64>,
    /// Whether this is early-access content.
    #[serde(default)]
    pub is_early_access_content: Option<bool>,
    /// CurseForge fingerprint.
    #[serde(default)]
    pub file_fingerprint: u64,
}

impl ModFile {
    /// CurseForge `FileReleaseType::Release`.
    pub const RELEASE_TYPE_RELEASE: u32 = 1;
    /// CurseForge `FileReleaseType::Beta`.
    pub const RELEASE_TYPE_BETA: u32 = 2;
    /// CurseForge `FileReleaseType::Alpha`.
    pub const RELEASE_TYPE_ALPHA: u32 = 3;

    /// Published SHA-1 digest, when the API sent one.
    pub fn sha1(&self) -> Option<&str> {
        self.hashes
            .iter()
            .find(|hash| hash.is_sha1())
            .map(|hash| hash.value.as_str())
            .filter(|value| !value.is_empty())
    }

    /// Published MD5 digest, when the API sent one.
    ///
    /// Kept here because the lock model has no MD5 slot; it is still useful for
    /// an explicit cross-check against a local file.
    pub fn md5(&self) -> Option<&str> {
        self.hashes
            .iter()
            .find(|hash| hash.is_md5())
            .map(|hash| hash.value.as_str())
            .filter(|value| !value.is_empty())
    }

    /// Hashes the lock can carry. SHA-256 is computed after the download.
    pub fn artifact_hashes(&self) -> ArtifactHashes {
        ArtifactHashes {
            sha1: self.sha1().map(str::to_owned),
            ..ArtifactHashes::default()
        }
    }

    /// Release channel for this file.
    pub const fn release_channel(&self) -> ReleaseChannel {
        match self.release_type {
            Self::RELEASE_TYPE_RELEASE => ReleaseChannel::Stable,
            Self::RELEASE_TYPE_BETA => ReleaseChannel::Beta,
            Self::RELEASE_TYPE_ALPHA => ReleaseChannel::Alpha,
            _ => ReleaseChannel::Development,
        }
    }

    /// Version label used in the neutral provider contract.
    pub fn version_number(&self) -> String {
        if self.display_name.is_empty() {
            self.file_name.clone()
        } else {
            self.display_name.clone()
        }
    }

    /// Side inferred from the `Client`/`Server` tokens in `gameVersions`.
    ///
    /// CurseForge puts these in the same array as game versions and loaders.
    pub fn side(&self) -> Side {
        let mut client = false;
        let mut server = false;
        for token in &self.game_versions {
            if token.eq_ignore_ascii_case("client") {
                client = true;
            } else if token.eq_ignore_ascii_case("server") {
                server = true;
            }
        }
        match (client, server) {
            (true, false) => Side::Client,
            (false, true) => Side::Server,
            _ => Side::Both,
        }
    }

    /// Loaders named in the `gameVersions` array.
    pub fn loaders(&self) -> Vec<LoaderType> {
        let mut loaders = Vec::new();
        for token in &self.game_versions {
            if let Some(loader) = loader_from_token(token)
                && !loaders.contains(&loader)
            {
                loaders.push(loader);
            }
        }
        loaders
    }

    /// Game versions from the token array, without loader and side markers.
    pub fn game_versions(&self) -> Vec<String> {
        let mut versions = Vec::new();
        for token in &self.game_versions {
            if token.is_empty()
                || loader_from_token(token).is_some()
                || token.eq_ignore_ascii_case("client")
                || token.eq_ignore_ascii_case("server")
                || versions.iter().any(|known| known == token)
            {
                continue;
            }
            versions.push(token.clone());
        }
        versions
    }

    /// Dependencies in the neutral provider shape.
    pub fn provider_dependencies(&self) -> Vec<ProviderDependency> {
        self.dependencies
            .iter()
            .filter(|dependency| dependency.mod_id != 0)
            .map(FileDependency::to_provider_dependency)
            .collect()
    }
}

/// A CurseForge project.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Mod {
    /// Project id.
    pub id: u64,
    /// Game id.
    #[serde(default)]
    pub game_id: u64,
    /// Display name.
    #[serde(default)]
    pub name: String,
    /// URL slug.
    #[serde(default)]
    pub slug: String,
    /// Project links.
    #[serde(default)]
    pub links: ModLinks,
    /// One-line summary.
    #[serde(default)]
    pub summary: String,
    /// [`ModStatus`](https://docs.curseforge.com/rest-api/#mod-status) value.
    #[serde(default)]
    pub status: u32,
    /// Download counter.
    #[serde(default)]
    pub download_count: u64,
    /// Whether the project is featured.
    #[serde(default)]
    pub is_featured: bool,
    /// Primary category id chosen by the author.
    #[serde(default)]
    pub primary_category_id: u32,
    /// Categories the project belongs to.
    #[serde(default)]
    pub categories: Vec<Category>,
    /// Section/class id.
    #[serde(default)]
    pub class_id: Option<u32>,
    /// Authors.
    #[serde(default)]
    pub authors: Vec<ModAuthor>,
    /// Main file id.
    #[serde(default)]
    pub main_file_id: u64,
    /// Latest files, when the endpoint includes them.
    #[serde(default)]
    pub latest_files: Vec<ModFile>,
    /// Latest files per game version/loader.
    #[serde(default)]
    pub latest_files_indexes: Vec<FileIndex>,
    /// Creation time.
    #[serde(default)]
    pub date_created: String,
    /// Last modification time.
    #[serde(default)]
    pub date_modified: String,
    /// Release time.
    #[serde(default)]
    pub date_released: String,
    /// Project Distribution Toggle. `null` means not allowed.
    #[serde(default)]
    pub allow_mod_distribution: Option<bool>,
    /// Whether the project is available in search.
    #[serde(default)]
    pub is_available: bool,
    /// Game versions the project targets, when a mirror provides them.
    #[serde(default)]
    pub game_versions: Vec<String>,
    /// Loaders the project targets, when a mirror provides them.
    #[serde(default)]
    pub loaders: Vec<LoaderType>,
}

impl Mod {
    /// True only for an explicit `allowModDistribution == true`.
    pub const fn is_distribution_allowed(&self) -> bool {
        matches!(self.allow_mod_distribution, Some(true))
    }

    /// Game versions this project targets.
    ///
    /// Prefers the explicit list, then the latest-file indexes, then the file
    /// token arrays. Tokens that are loaders or sides are filtered out.
    pub fn game_versions(&self) -> Vec<String> {
        let mut versions = Vec::new();
        let mut push = |value: &str| {
            if !value.is_empty()
                && loader_from_token(value).is_none()
                && !value.eq_ignore_ascii_case("client")
                && !value.eq_ignore_ascii_case("server")
                && !versions.iter().any(|known| known == value)
            {
                versions.push(value.to_owned());
            }
        };
        for value in &self.game_versions {
            push(value);
        }
        for index in &self.latest_files_indexes {
            push(&index.game_version);
        }
        for file in &self.latest_files {
            for value in &file.game_versions {
                push(value);
            }
        }
        versions
    }

    /// Loaders this project targets.
    pub fn loaders(&self) -> Vec<LoaderType> {
        let mut loaders = self.loaders.clone();
        for value in &self.game_versions {
            if let Some(loader) = loader_from_token(value)
                && !loaders.contains(&loader)
            {
                loaders.push(loader);
            }
        }
        for index in &self.latest_files_indexes {
            if let Some(loader) = index.mod_loader.and_then(loader_from_id)
                && !loaders.contains(&loader)
            {
                loaders.push(loader);
            }
        }
        for file in &self.latest_files {
            for loader in file.loaders() {
                if !loaders.contains(&loader) {
                    loaders.push(loader);
                }
            }
        }
        loaders
    }
}

/// One CurseForge game, used only to discover Minecraft's numeric id.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Game {
    /// Game id.
    #[serde(default)]
    pub id: u64,
    /// Display name.
    #[serde(default)]
    pub name: String,
    /// URL slug, e.g. `minecraft`.
    #[serde(default)]
    pub slug: String,
}

/// Sort field for `/mods/search`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SearchSort {
    /// Featured projects first.
    Featured,
    /// Most popular first.
    Popularity,
    /// Recently updated first.
    LastUpdated,
    /// Alphabetical by name.
    Name,
    /// Most downloaded first.
    #[default]
    TotalDownloads,
    /// Best text match first.
    Relevancy,
}

impl SearchSort {
    /// Numeric `ModsSearchSortField` value.
    pub const fn as_u32(self) -> u32 {
        match self {
            Self::Featured => 1,
            Self::Popularity => 2,
            Self::LastUpdated => 3,
            Self::Name => 4,
            Self::TotalDownloads => 6,
            Self::Relevancy => 13,
        }
    }
}

/// Sort direction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SortOrder {
    /// Ascending.
    Asc,
    /// Descending.
    #[default]
    Desc,
}

impl SortOrder {
    /// Wire token.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Asc => "asc",
            Self::Desc => "desc",
        }
    }
}

/// Maps a `gameVersions` token to a loader.
fn loader_from_token(value: &str) -> Option<LoaderType> {
    if value.eq_ignore_ascii_case("forge") {
        Some(LoaderType::Forge)
    } else if value.eq_ignore_ascii_case("fabric") {
        Some(LoaderType::Fabric)
    } else if value.eq_ignore_ascii_case("quilt") {
        Some(LoaderType::Quilt)
    } else if value.eq_ignore_ascii_case("neoforge") {
        Some(LoaderType::NeoForge)
    } else if value.eq_ignore_ascii_case("vanilla") || value.eq_ignore_ascii_case("minecraft") {
        Some(LoaderType::Vanilla)
    } else {
        None
    }
}

/// Maps a numeric `ModLoaderType` to a loader.
pub fn loader_from_id(value: u32) -> Option<LoaderType> {
    match value {
        1 => Some(LoaderType::Forge),
        4 => Some(LoaderType::Fabric),
        5 => Some(LoaderType::Quilt),
        6 => Some(LoaderType::NeoForge),
        _ => None,
    }
}

/// Maps a loader to the search filter value.
pub const fn loader_to_id(loader: LoaderType) -> u32 {
    match loader {
        LoaderType::Vanilla => 0,
        LoaderType::Forge => 1,
        LoaderType::Fabric => 4,
        LoaderType::Quilt => 5,
        LoaderType::NeoForge => 6,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_algorithms_are_mapped_without_inventing_a_sha256() {
        let file = ModFile {
            hashes: vec![
                FileHash {
                    value: "a".repeat(40),
                    algo: FileHash::ALGO_SHA1,
                },
                FileHash {
                    value: "b".repeat(32),
                    algo: FileHash::ALGO_MD5,
                },
            ],
            ..ModFile::default()
        };
        assert_eq!(
            file.sha1(),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        assert_eq!(file.md5(), Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"));
        let hashes = file.artifact_hashes();
        assert_eq!(hashes.sha1.as_deref(), file.sha1());
        assert!(hashes.sha256.is_none());
    }

    #[test]
    fn dependencies_map_every_relation() {
        let dependencies = [
            FileDependency {
                mod_id: 1,
                relation_type: FileDependency::RELATION_EMBEDDED_LIBRARY,
            },
            FileDependency {
                mod_id: 2,
                relation_type: FileDependency::RELATION_OPTIONAL,
            },
            FileDependency {
                mod_id: 3,
                relation_type: FileDependency::RELATION_REQUIRED,
            },
            FileDependency {
                mod_id: 4,
                relation_type: FileDependency::RELATION_TOOL,
            },
            FileDependency {
                mod_id: 5,
                relation_type: FileDependency::RELATION_INCOMPATIBLE,
            },
            FileDependency {
                mod_id: 6,
                relation_type: FileDependency::RELATION_INCLUDE,
            },
            FileDependency {
                mod_id: 7,
                relation_type: 99,
            },
        ];
        let kinds: Vec<_> = dependencies
            .iter()
            .map(FileDependency::provider_kind)
            .collect();
        assert_eq!(
            kinds,
            [
                ProviderDependencyKind::Embedded,
                ProviderDependencyKind::Optional,
                ProviderDependencyKind::Required,
                ProviderDependencyKind::Optional,
                ProviderDependencyKind::Incompatible,
                ProviderDependencyKind::Required,
                ProviderDependencyKind::Optional,
            ]
        );
        assert_eq!(
            dependencies[0]
                .to_provider_dependency()
                .project_id
                .as_deref(),
            Some("1")
        );
    }

    #[test]
    fn side_and_loader_come_from_the_token_array() {
        let file = ModFile {
            game_versions: vec![
                "1.20.1".into(),
                "Forge".into(),
                "Client".into(),
                "Server".into(),
            ],
            ..ModFile::default()
        };
        assert_eq!(file.side(), Side::Both);
        assert_eq!(file.loaders(), vec![LoaderType::Forge]);
        assert_eq!(file.release_channel(), ReleaseChannel::Development);

        let client_only = ModFile {
            game_versions: vec!["1.20.1".into(), "Fabric".into(), "Client".into()],
            release_type: ModFile::RELEASE_TYPE_RELEASE,
            ..ModFile::default()
        };
        assert_eq!(client_only.side(), Side::Client);
        assert_eq!(client_only.loaders(), vec![LoaderType::Fabric]);
        assert_eq!(client_only.release_channel(), ReleaseChannel::Stable);
    }

    #[test]
    fn project_game_versions_skip_loader_and_side_tokens() {
        let project = Mod {
            game_versions: vec!["1.21.1".into(), "NeoForge".into(), "Client".into()],
            latest_files_indexes: vec![FileIndex {
                game_version: "1.20.1".into(),
                ..FileIndex::default()
            }],
            ..Mod::default()
        };
        assert_eq!(project.game_versions(), ["1.21.1", "1.20.1"]);
        assert_eq!(project.loaders(), vec![LoaderType::NeoForge]);
        assert!(!project.is_distribution_allowed());
        assert!(
            Mod {
                allow_mod_distribution: Some(true),
                ..Mod::default()
            }
            .is_distribution_allowed()
        );
    }
}
