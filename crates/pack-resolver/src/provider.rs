//! The provider seam.
//!
//! Providers own transport, authentication, retries and rate limiting. This crate
//! only defines what a provider must answer so the resolver can pick a version and
//! a file. The trait is dyn-dispatched, so the registry holds `Arc<dyn
//! ContentProvider>` and no HTTP client is linked here.
//!
//! The query surface is intentionally small:
//!
//! - [`ContentProvider::search`] and [`ContentProvider::project`] answer catalog
//!   lookups;
//! - [`ContentProvider::versions`] returns the candidate versions for a project,
//!   with their declared dependencies;
//! - [`ContentProvider::version_files`] returns the files of one version;
//! - [`ContentProvider::resolve_file`] turns an [`ArtifactSource`] into the final
//!   downloadable object with its authoritative metadata;
//! - [`ContentProvider::resolve_file_with`] does the same while accepting size and
//!   hashes the caller already holds, so a remote source that cannot report its own
//!   metadata still resolves to a verifiable object.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;

use async_trait::async_trait;
use pack_core::{
    ArtifactHashes, ArtifactKind, ArtifactSource, DependencyRelation, LoaderType, ReleaseChannel,
    Side,
};
use serde::{Deserialize, Serialize};

use crate::error::{ProviderError, RegistryError};

/// Well-known provider ids used by the source mapping.
pub const PROVIDER_MODRINTH: &str = "modrinth";
/// Well-known provider id for CurseForge.
pub const PROVIDER_CURSEFORGE: &str = "curseforge";
/// Well-known provider id for plain HTTPS sources.
pub const PROVIDER_DIRECT_HTTP: &str = "direct-http";
/// Well-known provider id for git sources.
pub const PROVIDER_GIT: &str = "git";
/// Well-known provider id for content-addressed artifact stores.
pub const PROVIDER_ARTIFACT_STORE: &str = "artifact-store";
/// Well-known provider id for files shipped inside the pack archive.
pub const PROVIDER_EMBEDDED: &str = "embedded";

const MAX_PROVIDER_ID_LEN: usize = 64;

/// Validated provider identifier.
///
/// Lowercase ASCII slug, safe as a log field, a directory name and an event key.
/// The internal constructor exists only for the well-known ids above; user input
/// always goes through [`ProviderId::new`].
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ProviderId(String);

impl ProviderId {
    /// Validates and wraps a provider id.
    pub fn new(value: impl Into<String>) -> Result<Self, RegistryError> {
        let value = value.into();
        if !is_valid_slug(&value) {
            return Err(RegistryError::InvalidProviderId { value });
        }
        Ok(Self(value))
    }

    /// Wraps an internal constant. Never used for external input.
    pub(crate) fn internal(value: &'static str) -> Self {
        Self(value.to_owned())
    }

    /// Borrows the underlying string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn is_valid_slug(value: &str) -> bool {
    if value.is_empty() || value.len() > MAX_PROVIDER_ID_LEN {
        return false;
    }
    let bytes = value.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() || !bytes[bytes.len() - 1].is_ascii_alphanumeric() {
        return false;
    }
    let mut previous_separator = false;
    for &byte in bytes {
        let separator = matches!(byte, b'-' | b'_' | b'.');
        if !(byte.is_ascii_lowercase() || byte.is_ascii_digit() || separator) {
            return false;
        }
        if separator {
            if previous_separator {
                return false;
            }
            previous_separator = true;
        } else {
            previous_separator = false;
        }
    }
    true
}

impl fmt::Display for ProviderId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl fmt::Debug for ProviderId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_tuple("ProviderId").field(&self.0).finish()
    }
}

impl AsRef<str> for ProviderId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl std::borrow::Borrow<str> for ProviderId {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq<str> for ProviderId {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl FromStr for ProviderId {
    type Err = RegistryError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::new(value)
    }
}

impl TryFrom<String> for ProviderId {
    type Error = RegistryError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<ProviderId> for String {
    fn from(value: ProviderId) -> Self {
        value.0
    }
}

/// What kind of content a catalog project is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectType {
    /// A mod jar.
    Mod,
    /// A resource pack.
    ResourcePack,
    /// A shader pack.
    ShaderPack,
    /// A data pack.
    Datapack,
    /// Another modpack.
    Modpack,
    /// Anything else.
    Other,
}

impl ProjectType {
    /// Wire token.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mod => "mod",
            Self::ResourcePack => "resourcepack",
            Self::ShaderPack => "shaderpack",
            Self::Datapack => "datapack",
            Self::Modpack => "modpack",
            Self::Other => "other",
        }
    }

    /// Artifact kind a project of this type installs as.
    pub const fn artifact_kind(self) -> ArtifactKind {
        match self {
            Self::Mod => ArtifactKind::Mod,
            Self::ResourcePack => ArtifactKind::ResourcePack,
            Self::ShaderPack => ArtifactKind::ShaderPack,
            Self::Datapack => ArtifactKind::Datapack,
            Self::Modpack | Self::Other => ArtifactKind::Other,
        }
    }
}

/// Catalog search request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchQuery {
    /// Free-text query.
    pub text: String,
    /// Only projects that list this game version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_version: Option<String>,
    /// Only projects for this loader.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader: Option<LoaderType>,
    /// Only projects of this type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_type: Option<ProjectType>,
    /// Maximum result count.
    pub limit: usize,
}

/// A catalog project.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSummary {
    /// Provider that owns the project.
    pub provider: ProviderId,
    /// Stable provider project id.
    pub project_id: String,
    /// Human slug, only for display and id synthesis.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    /// Display title.
    pub title: String,
    /// Project kind.
    pub project_type: ProjectType,
    /// Authors as reported by the provider.
    #[serde(default)]
    pub authors: Vec<String>,
    /// SPDX license when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    /// Canonical project page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_url: Option<String>,
    /// Game versions the project supports, empty when the provider does not say.
    #[serde(default)]
    pub game_versions: Vec<String>,
    /// Loaders the project supports, empty when the provider does not say.
    #[serde(default)]
    pub loaders: Vec<LoaderType>,
}

/// Query for the versions of one project.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionQuery {
    /// Provider project id.
    pub project_id: String,
    /// Optional server-side game version filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_version: Option<String>,
    /// Optional server-side loader filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader: Option<LoaderType>,
}

/// How a provider version depends on another project.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderDependencyKind {
    /// Needed at runtime.
    Required,
    /// The user may drop it.
    Optional,
    /// Cannot coexist with the parent.
    Incompatible,
    /// Already bundled inside the parent jar.
    Embedded,
}

impl ProviderDependencyKind {
    /// Relation this maps to, or `None` for an embedded jar.
    pub const fn as_relation(self) -> Option<DependencyRelation> {
        match self {
            Self::Required => Some(DependencyRelation::Required),
            Self::Optional => Some(DependencyRelation::Optional),
            Self::Incompatible => Some(DependencyRelation::Incompatible),
            Self::Embedded => None,
        }
    }
}

/// One dependency declared by a provider version.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderDependency {
    /// Target project id, when the provider names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// Exact target version id, when the provider pins one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_id: Option<String>,
    /// Required, optional, incompatible or embedded.
    pub kind: ProviderDependencyKind,
    /// Optional display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// File metadata before the final download object is resolved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderFileRef {
    /// Provider file id.
    pub file_id: String,
    /// File name as published.
    pub filename: String,
    /// Exact size in bytes.
    pub size: u64,
    /// Hashes the provider published.
    pub hashes: ArtifactHashes,
    /// Whether third-party distribution is allowed.
    pub distribution_allowed: bool,
    /// Whether the provider marks this as the primary file.
    #[serde(default)]
    pub primary: bool,
    /// Side the file targets, when the provider knows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side: Option<Side>,
}

/// One version returned by a provider.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionSummary {
    /// Provider that owns the version.
    pub provider: ProviderId,
    /// Provider project id.
    pub project_id: String,
    /// Stable provider version id.
    pub version_id: String,
    /// Human version string, often semver but not guaranteed.
    pub version_number: String,
    /// Release channel.
    pub channel: ReleaseChannel,
    /// Game versions this build supports.
    #[serde(default)]
    pub game_versions: Vec<String>,
    /// Loaders this build supports.
    #[serde(default)]
    pub loaders: Vec<LoaderType>,
    /// Declared dependencies.
    #[serde(default)]
    pub dependencies: Vec<ProviderDependency>,
    /// Files, when the provider returned them inline.
    #[serde(default)]
    pub files: Vec<ProviderFileRef>,
}

/// Project identity carried into the resolved output.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectRef {
    /// Provider project id.
    pub project_id: String,
    /// Human slug.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    /// Display title.
    pub title: String,
    /// Authors.
    #[serde(default)]
    pub authors: Vec<String>,
    /// SPDX license.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    /// Project page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_url: Option<String>,
}

/// Version identity carried into the resolved output.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionRef {
    /// Provider version id.
    pub version_id: String,
    /// Human version string.
    pub version_number: String,
    /// Release channel.
    pub channel: ReleaseChannel,
    /// Supported game versions.
    #[serde(default)]
    pub game_versions: Vec<String>,
    /// Supported loaders.
    #[serde(default)]
    pub loaders: Vec<LoaderType>,
}

/// The final, authoritative object behind one [`ArtifactSource`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderFile {
    /// Provider that produced this object.
    pub provider: ProviderId,
    /// Project metadata.
    pub project: ProjectRef,
    /// Version metadata.
    pub version: VersionRef,
    /// Provider file id.
    pub file_id: String,
    /// File name as published.
    pub filename: String,
    /// Exact size in bytes.
    pub size: u64,
    /// Authoritative hashes.
    pub hashes: ArtifactHashes,
    /// Whether third-party distribution is allowed.
    pub distribution_allowed: bool,
    /// Download URL. Absent for purely local sources.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Local file, when the provider materialized the bytes itself.
    ///
    /// This is a machine-local cache path, not pack identity. A lock never stores
    /// it: the bytes are re-resolved or restored into the content store instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_path: Option<PathBuf>,
    /// Side the file targets.
    pub side: Side,
}

impl ProviderFile {
    /// File metadata in the shape [`ContentProvider::version_files`] returns.
    pub fn file_ref(&self) -> ProviderFileRef {
        ProviderFileRef {
            file_id: self.file_id.clone(),
            filename: self.filename.clone(),
            size: self.size,
            hashes: self.hashes.clone(),
            distribution_allowed: self.distribution_allowed,
            primary: true,
            side: Some(self.side),
        }
    }
}

/// Metadata a caller already knows about an artifact.
///
/// A manifest dependency or a draft lock may carry a size and hashes an import
/// recorded. The resolver forwards them to the provider so a source whose own
/// metadata is incomplete (a remote artifact-store object, a direct URL without a
/// `Content-Length`) can still produce a lockable file. Resolution never invents a
/// digest: a provider only echoes these values or uses them to verify bytes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvidedArtifact {
    /// Expected size, when the caller knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// Hashes from the lock or the pack metadata. Preserved verbatim.
    #[serde(default, skip_serializing_if = "ArtifactHashes::is_empty")]
    pub hashes: ArtifactHashes,
}

impl ProvidedArtifact {
    /// Builds the value that carries the known size and hashes, if any were given.
    pub fn from_parts(size: Option<u64>, hashes: ArtifactHashes) -> Option<Self> {
        if size.is_none() && hashes.is_empty() {
            None
        } else {
            Some(Self { size, hashes })
        }
    }
}

/// A content catalog plus final file resolution.
///
/// Implementations are `Send + Sync` because the resolver keeps them behind an
/// `Arc` in [`ProviderRegistry`] and may query several branches concurrently in a
/// future revision.
#[async_trait]
pub trait ContentProvider: Send + Sync {
    /// Provider id; must match the registry key the provider is registered under.
    fn id(&self) -> &ProviderId;

    /// Free-text catalog search.
    async fn search(&self, query: &SearchQuery) -> Result<Vec<ProjectSummary>, ProviderError>;

    /// Fetch one project by id or slug.
    async fn project(&self, project_id: &str) -> Result<ProjectSummary, ProviderError>;

    /// Candidate versions for a project.
    ///
    /// The resolver re-checks game version, loader and channel locally, so a
    /// provider may either honour the filters or return everything.
    async fn versions(&self, query: &VersionQuery) -> Result<Vec<VersionSummary>, ProviderError>;

    /// Files of one version.
    async fn version_files(&self, version_id: &str) -> Result<Vec<ProviderFileRef>, ProviderError>;

    /// Resolve a source into its authoritative download object.
    async fn resolve_file(&self, source: &ArtifactSource) -> Result<ProviderFile, ProviderError>;

    /// Resolve a source while accepting metadata the caller already holds.
    ///
    /// The default ignores `provided` and calls [`Self::resolve_file`]. Providers
    /// that can use a known size or hash (artifact stores, direct HTTP, Git) should
    /// override it; catalog providers whose API is authoritative may keep the
    /// default.
    async fn resolve_file_with(
        &self,
        source: &ArtifactSource,
        provided: Option<&ProvidedArtifact>,
    ) -> Result<ProviderFile, ProviderError> {
        let _ = provided;
        self.resolve_file(source).await
    }
}

/// Checks caller-provided size and hashes against a resolved file.
///
/// Only fields the provider actually published are compared: a provider that
/// omits a digest is not a mismatch, but a value that disagrees with the declared
/// one is. Returns a human-readable reason on the first disagreement.
pub fn check_provided(file: &ProviderFile, provided: &ProvidedArtifact) -> Result<(), String> {
    if let Some(size) = provided.size
        && file.size != 0
        && file.size != size
    {
        return Err(format!(
            "provider size {} does not match the declared {size}",
            file.size
        ));
    }
    for (algorithm, declared, published) in [
        (
            "sha256",
            provided.hashes.sha256.as_deref(),
            file.hashes.sha256.as_deref(),
        ),
        (
            "sha1",
            provided.hashes.sha1.as_deref(),
            file.hashes.sha1.as_deref(),
        ),
        (
            "sha512",
            provided.hashes.sha512.as_deref(),
            file.hashes.sha512.as_deref(),
        ),
    ] {
        if let (Some(declared), Some(published)) = (declared, published)
            && declared != published
        {
            return Err(format!(
                "provider {algorithm} does not match the declared digest"
            ));
        }
    }
    Ok(())
}

/// Map a source to the provider id that must handle it.
pub fn provider_id_for_source(source: &ArtifactSource) -> ProviderId {
    ProviderId::internal(match source {
        ArtifactSource::Modrinth { .. } => PROVIDER_MODRINTH,
        ArtifactSource::CurseForge { .. } => PROVIDER_CURSEFORGE,
        ArtifactSource::Direct { .. } => PROVIDER_DIRECT_HTTP,
        ArtifactSource::Git { .. } => PROVIDER_GIT,
        ArtifactSource::ArtifactStore { .. } => PROVIDER_ARTIFACT_STORE,
        ArtifactSource::Embedded { .. } => PROVIDER_EMBEDDED,
    })
}

/// Providers keyed by id.
#[derive(Clone, Default)]
pub struct ProviderRegistry {
    providers: BTreeMap<ProviderId, Arc<dyn ContentProvider>>,
}

impl ProviderRegistry {
    /// Empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers one provider. Duplicate ids are rejected, not replaced.
    pub fn register(&mut self, provider: Arc<dyn ContentProvider>) -> Result<(), RegistryError> {
        let id = provider.id().clone();
        if self.providers.contains_key(&id) {
            return Err(RegistryError::DuplicateProvider { id: id.to_string() });
        }
        self.providers.insert(id, provider);
        Ok(())
    }

    /// Look up a provider by id.
    pub fn get(&self, id: &str) -> Option<&Arc<dyn ContentProvider>> {
        self.providers.get(id)
    }

    /// Whether a provider id is registered.
    pub fn contains(&self, id: &str) -> bool {
        self.providers.contains_key(id)
    }

    /// Registered ids in sorted order.
    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.providers.keys().map(ProviderId::as_str)
    }

    /// Number of registered providers.
    pub fn len(&self) -> usize {
        self.providers.len()
    }

    /// True when no provider is registered.
    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }
}

impl fmt::Debug for ProviderRegistry {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderRegistry")
            .field("ids", &self.ids().collect::<Vec<_>>())
            .finish()
    }
}

/// Source tag used in diagnostics.
pub fn source_tag(source: &ArtifactSource) -> &'static str {
    source.kind_tag()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_ids_are_validated_slugs() {
        assert!(ProviderId::new("modrinth").is_ok());
        assert!(ProviderId::new("artifact-store").is_ok());
        assert!(ProviderId::new("Modrinth").is_err());
        assert!(ProviderId::new("").is_err());
        assert!(ProviderId::new("-leading").is_err());
    }

    #[test]
    fn source_mapping_is_stable() {
        let sources = [
            (
                ArtifactSource::Modrinth {
                    project_id: "a".into(),
                    version_id: "b".into(),
                    file_id: "c".into(),
                },
                PROVIDER_MODRINTH,
            ),
            (
                ArtifactSource::CurseForge {
                    project_id: 1,
                    file_id: 2,
                },
                PROVIDER_CURSEFORGE,
            ),
            (
                ArtifactSource::Direct {
                    url: "https://example.org/a.jar".into(),
                },
                PROVIDER_DIRECT_HTTP,
            ),
            (
                ArtifactSource::Embedded {
                    path: "objects/a.jar".into(),
                },
                PROVIDER_EMBEDDED,
            ),
        ];
        for (source, expected) in sources {
            assert_eq!(provider_id_for_source(&source).as_str(), expected);
        }
    }

    #[test]
    fn project_types_map_to_artifact_kinds() {
        assert_eq!(ProjectType::Mod.artifact_kind(), ArtifactKind::Mod);
        assert_eq!(
            ProjectType::ResourcePack.artifact_kind(),
            ArtifactKind::ResourcePack
        );
        assert_eq!(ProjectType::Modpack.artifact_kind(), ArtifactKind::Other);
    }
}
