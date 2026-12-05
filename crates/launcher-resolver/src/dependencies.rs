//! The resolver proper: rules, duplicates, natives, exclusions and classpath order.
//!
//! Input is a [`MergedVersion`] (already inheritance- and overlay-merged) plus the optional
//! loader installer profile. Output is [`ResolvedDependencies`]:
//!
//! - `libraries` — classpath jars in launch order, child-first, one jar per classpath slot;
//! - `natives` — native jars for the requested OS/arch, with extraction exclusions;
//! - `assets` — plain asset references when an index was supplied;
//! - `client` — the vanilla client jar;
//! - `installer_libraries` — Forge/NeoForge installer-time jars (processors), separate from the
//!   launch classpath.
//!
//! # Duplicate policy
//!
//! Metadata is a flat ordered list, not a POM graph, so true Maven nearest-wins has no depth to
//! measure. The flat equivalent is **first wins in child-first order**: an overlay's library
//! appears before its parent's, so the loader's pinned version occupies the classpath slot and
//! the parent's duplicate is dropped. This mirrors the JVM's own first-jar-wins class resolution
//! and keeps loader pins effective. A dropped duplicate with a different URL or hash becomes a
//! [`crate::conflicts::ConflictKind::DuplicateCoordinate`] warning; an identical duplicate is
//! dropped silently.
//!
//! # Hash provenance
//!
//! An artifact is only emitted when we can verify it: inline digests from metadata, or a Maven
//! `.sha1` sidecar URL for hashless Fabric/Quilt profile entries. An artifact with neither is a
//! blocking [`crate::conflicts::ConflictKind::MissingArtifact`], never a silent download.

use std::collections::BTreeMap;
use std::path::Path;

use launcher_metadata::forge::{InstallProfile, InstallProfileLibrary};
use launcher_metadata::{AssetIndex, DownloadInfo, Library, ProfileLibrary};
use launcher_utils::{ContentHash, HashAlgorithm, validate_relative_path};
use url::Url;

use crate::assets::{AssetReference, resolve_assets};
use crate::conflicts::{ConflictKind, ConflictReport};
use crate::error::{ResolverError, Result};
use crate::inherit::{LibrarySource, MergedVersion};
use crate::maven::{ArtifactKey, MavenCoordinate, join_maven, natives, validate_http_url};
use crate::rules::ResolveContext;

/// Where an artifact sits in the installation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ArtifactScope {
    /// Launch classpath.
    Launch,
    /// Native jar extracted into the per-launch natives directory.
    Native,
    /// Forge/NeoForge installer/processor classpath.
    Installer,
}

/// Where the artifact bytes come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArtifactSource {
    /// Mojang version metadata (vanilla or a Forge launch profile).
    Mojang,
    /// Fabric/Quilt launcher profile.
    LoaderProfile,
    /// Forge/NeoForge `install_profile.json` library.
    InstallerLibrary,
    /// Jar embedded in the loader installer's `maven/` tree; no remote URL.
    InstallerEmbedded,
}

impl ArtifactSource {
    /// Whether the bytes must be extracted from the loader installer archive.
    pub fn is_embedded(self) -> bool {
        self == Self::InstallerEmbedded
    }
}

/// How an artifact can be verified before it is used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HashProvenance {
    /// Digests came with the metadata entry.
    Inline,
    /// The entry is hashless; fetch this Maven sidecar and verify the download with it.
    Sidecar {
        /// Algorithm of the sidecar (SHA-1 for the current Maven repositories).
        algorithm: HashAlgorithm,
        /// Sidecar URL, e.g. `.../asm-9.10.1.jar.sha1`.
        url: Url,
    },
}

impl HashProvenance {
    /// Whether verification is possible without trusting the download.
    pub fn is_verifiable(&self) -> bool {
        matches!(self, Self::Inline | Self::Sidecar { .. })
    }
}

/// Native jar details.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeInfo {
    /// Classifier that selected this jar (`natives-windows-64`).
    pub classifier: String,
    /// Archive path prefixes that must not be extracted.
    pub exclude: Vec<String>,
}

/// One resolved library/native/installer artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedArtifact {
    /// Maven coordinate, including the selected native classifier.
    pub coordinate: MavenCoordinate,
    /// Remote URL, unless the jar is embedded in the installer.
    pub url: Option<Url>,
    /// Size in bytes, when metadata publishes one.
    pub size: Option<u64>,
    /// Inline digests (may be empty when [`Self::provenance`] is a sidecar).
    pub hashes: Vec<ContentHash>,
    /// Verification source.
    pub provenance: HashProvenance,
    /// Repository-relative path (`org/.../lib.jar`); also the installer-embedded path.
    pub path: String,
    /// Where the artifact is used.
    pub scope: ArtifactScope,
    /// Native details for native jars.
    pub native: Option<NativeInfo>,
    /// Origin family.
    pub source: ArtifactSource,
}

impl ResolvedArtifact {
    /// Whether verification is possible.
    pub fn is_verifiable(&self) -> bool {
        let provenance_ok = match &self.provenance {
            HashProvenance::Inline => !self.hashes.is_empty(),
            HashProvenance::Sidecar { .. } => true,
        };
        provenance_ok && (self.url.is_some() || self.source.is_embedded())
    }

    /// Digests as `algorithm:hex`, stable for the conflict report.
    pub fn hashes_prefixed(&self) -> Vec<String> {
        self.hashes
            .iter()
            .map(ContentHash::to_prefixed_string)
            .collect()
    }

    /// Sidecar URL when the entry is hashless, otherwise `None`.
    pub fn sidecar_url(&self) -> Option<&Url> {
        match &self.provenance {
            HashProvenance::Sidecar { url, .. } => Some(url),
            HashProvenance::Inline => None,
        }
    }
}

/// The vanilla client jar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedClient {
    /// Download URL.
    pub url: Url,
    /// Size in bytes, when published.
    pub size: Option<u64>,
    /// Inline digests, SHA-1 today.
    pub hashes: Vec<ContentHash>,
}

/// The normalized dependency set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedDependencies {
    /// Classpath jars in launch order.
    pub libraries: Vec<ResolvedArtifact>,
    /// Native jars for the requested platform.
    pub natives: Vec<ResolvedArtifact>,
    /// Asset objects, when an index was supplied.
    pub assets: Vec<AssetReference>,
    /// Client jar.
    pub client: Option<ResolvedClient>,
    /// Forge/NeoForge installer libraries (processors), never on the launch classpath.
    pub installer_libraries: Vec<ResolvedArtifact>,
    /// Problems found while resolving, sorted deterministically.
    pub conflicts: ConflictReport,
}

impl ResolvedDependencies {
    /// Whether a blocking conflict exists.
    pub fn is_blocked(&self) -> bool {
        self.conflicts.has_blocking()
    }
}

/// One Maven exclusion.
///
/// Maven writes exclusions as `group:artifact`; `*` is a wildcard. A third part optionally
/// narrows to a classifier. Exclusions apply to launch libraries and installer libraries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exclusion {
    group: Option<String>,
    artifact: Option<String>,
    classifier: Option<String>,
}

impl Exclusion {
    /// Parse `group:artifact[:classifier]`, with `*` meaning "any".
    pub fn parse(value: &str) -> Result<Self> {
        let value = value.trim();
        let mut parts = value.split(':');
        let group = parts.next().unwrap_or_default();
        let artifact = parts.next().unwrap_or_default();
        let classifier = parts.next();
        if parts.next().is_some() {
            return Err(ResolverError::InvalidStructure {
                message: format!("exclusion `{value}` has more than three parts"),
            });
        }
        if group.is_empty() || artifact.is_empty() {
            return Err(ResolverError::InvalidStructure {
                message: format!("exclusion `{value}` must be group:artifact[:classifier]"),
            });
        }
        Ok(Self {
            group: wildcard_or_value(value, group)?,
            artifact: wildcard_or_value(value, artifact)?,
            classifier: classifier
                .map(|part| wildcard_or_value(value, part))
                .transpose()?
                .flatten(),
        })
    }

    /// Whether this exclusion removes the coordinate.
    pub fn matches(&self, coordinate: &MavenCoordinate) -> bool {
        self.group
            .as_ref()
            .is_none_or(|group| *group == coordinate.group)
            && self
                .artifact
                .as_ref()
                .is_none_or(|artifact| *artifact == coordinate.artifact)
            && self.classifier.as_ref().is_none_or(|classifier| {
                Some(classifier.as_str()) == coordinate.classifier.as_deref()
            })
    }
}

fn wildcard_or_value(whole: &str, part: &str) -> Result<Option<String>> {
    if part == "*" {
        return Ok(None);
    }
    if let Some(rest) = part.strip_prefix('*') {
        if rest.is_empty() {
            return Ok(None);
        }
        return Err(ResolverError::InvalidStructure {
            message: format!("exclusion `{whole}` only supports a full `*` wildcard"),
        });
    }
    Ok(Some(part.to_owned()))
}

/// Everything one resolve needs.
#[derive(Debug, Clone)]
pub struct ResolveRequest<'a> {
    /// Merged version (inheritance and overlays already applied).
    pub version: &'a MergedVersion,
    /// Target platform and features.
    pub context: ResolveContext,
    /// Maven exclusions.
    pub exclusions: &'a [Exclusion],
    /// Parsed asset index for the version, when the caller wants assets resolved too.
    pub asset_index: Option<&'a AssetIndex>,
    /// Forge/NeoForge installer profile, when installing a loader.
    pub installer: Option<&'a InstallProfile>,
}

impl<'a> ResolveRequest<'a> {
    /// A request with no exclusions, assets or installer profile.
    pub fn new(version: &'a MergedVersion, context: ResolveContext) -> Self {
        Self {
            version,
            context,
            exclusions: &[],
            asset_index: None,
            installer: None,
        }
    }

    /// Attach exclusions.
    #[must_use]
    pub fn with_exclusions(mut self, exclusions: &'a [Exclusion]) -> Self {
        self.exclusions = exclusions;
        self
    }

    /// Resolve this asset index as well.
    #[must_use]
    pub fn with_asset_index(mut self, index: &'a AssetIndex) -> Self {
        self.asset_index = Some(index);
        self
    }

    /// Attach a Forge/NeoForge installer profile.
    #[must_use]
    pub fn with_installer(mut self, installer: &'a InstallProfile) -> Self {
        self.installer = Some(installer);
        self
    }
}

/// Stateless dependency resolver.
#[derive(Debug, Default, Clone, Copy)]
pub struct DependencyResolver;

impl DependencyResolver {
    /// New resolver.
    pub fn new() -> Self {
        Self
    }

    /// Resolve a request into one deterministic dependency set.
    ///
    /// Structural failures return [`ResolverError`]. Artifact-level failures are collected in
    /// [`ResolvedDependencies::conflicts`] and the artifacts that are usable are still returned.
    pub fn resolve(&self, request: &ResolveRequest<'_>) -> Result<ResolvedDependencies> {
        let mut builder = Builder::new(request);
        let client = builder.resolve_client(&request.version.downloads)?;
        for library in &request.version.libraries {
            match library {
                LibrarySource::Mojang(library) => builder.add_mojang(library, false)?,
                LibrarySource::Installer(library) => builder.add_mojang(library, true)?,
                LibrarySource::Loader(library) => builder.add_loader(library)?,
            }
        }
        if let Some(installer) = request.installer {
            for library in &installer.libraries {
                builder.add_installer_library(library)?;
            }
        }
        let assets = builder.resolve_assets(request)?;
        builder.conflicts.sort();
        Ok(ResolvedDependencies {
            libraries: builder.launch,
            natives: builder.natives,
            assets,
            client,
            installer_libraries: builder.installer,
            conflicts: builder.conflicts,
        })
    }
}

struct Builder {
    context: ResolveContext,
    exclusions: Vec<Exclusion>,
    conflicts: ConflictReport,
    launch: Vec<ResolvedArtifact>,
    natives: Vec<ResolvedArtifact>,
    installer: Vec<ResolvedArtifact>,
    seen_launch: BTreeMap<ArtifactKey, ResolvedArtifact>,
    seen_natives: BTreeMap<ArtifactKey, ResolvedArtifact>,
    seen_installer: BTreeMap<ArtifactKey, ResolvedArtifact>,
}

impl Builder {
    fn new(request: &ResolveRequest<'_>) -> Self {
        Self {
            context: request.context.clone(),
            exclusions: request.exclusions.to_vec(),
            conflicts: ConflictReport::new(),
            launch: Vec::new(),
            natives: Vec::new(),
            installer: Vec::new(),
            seen_launch: BTreeMap::new(),
            seen_natives: BTreeMap::new(),
            seen_installer: BTreeMap::new(),
        }
    }

    fn excluded(&self, coordinate: &MavenCoordinate) -> bool {
        self.exclusions
            .iter()
            .any(|exclusion| exclusion.matches(coordinate))
    }

    fn resolve_client(
        &mut self,
        downloads: &launcher_metadata::Downloads,
    ) -> Result<Option<ResolvedClient>> {
        let Some(info) = &downloads.client else {
            self.conflicts.add(ConflictKind::MissingArtifact {
                coordinate: None,
                reason: "version metadata has no downloads.client".to_owned(),
            });
            return Ok(None);
        };
        if info.is_empty() {
            self.conflicts.add(ConflictKind::MissingArtifact {
                coordinate: None,
                reason: "downloads.client has an empty url".to_owned(),
            });
            return Ok(None);
        }
        let url = validate_http_url(&info.url)?;
        let Some(sha1) = &info.sha1 else {
            self.conflicts.add(ConflictKind::MissingArtifact {
                coordinate: None,
                reason: "downloads.client has no sha1".to_owned(),
            });
            return Ok(None);
        };
        let hash =
            ContentHash::new(HashAlgorithm::Sha1, sha1).map_err(|source| ResolverError::Hash {
                context: "client jar".to_owned(),
                source,
            })?;
        Ok(Some(ResolvedClient {
            url,
            size: info.size,
            hashes: vec![hash],
        }))
    }

    fn add_mojang(&mut self, library: &Library, allow_embedded: bool) -> Result<()> {
        let coordinate = MavenCoordinate::parse(&library.name)?;
        if self.excluded(&coordinate) {
            return Ok(());
        }
        let native_mapping = natives::mapping_for(&library.natives, &self.context.os);

        if !self.context.allows(&library.rules) {
            if native_mapping.is_some() {
                self.conflicts.add(ConflictKind::RuleMismatch {
                    coordinate,
                    reason: format!(
                        "library declares a native for {} but its rules deny {}",
                        self.context.os_name(),
                        self.context.os_name()
                    ),
                });
            }
            return Ok(());
        }

        if coordinate.is_native() {
            let Some(info) = &library.downloads.artifact else {
                self.conflicts.add(ConflictKind::MissingArtifact {
                    coordinate: Some(coordinate),
                    reason: "native classifier entry has no artifact".to_owned(),
                });
                return Ok(());
            };
            let native = NativeInfo {
                classifier: coordinate.classifier.clone().unwrap_or_default(),
                exclude: extract_excludes(library),
            };
            let source = if allow_embedded && info.url.trim().is_empty() {
                ArtifactSource::InstallerEmbedded
            } else {
                ArtifactSource::Mojang
            };
            self.add_download(
                coordinate,
                info,
                ArtifactScope::Native,
                source,
                Some(native),
            )?;
            return Ok(());
        }

        if let Some(mapped) = native_mapping {
            let candidates = natives::candidates(mapped, &self.context.arch);
            let found = candidates.iter().find_map(|classifier| {
                library
                    .downloads
                    .classifiers
                    .get(classifier)
                    .map(|info| (classifier.clone(), info))
            });
            let Some((classifier, info)) = found else {
                self.conflicts.add(ConflictKind::UnsupportedNative {
                    coordinate,
                    os: self.context.os_name().to_owned(),
                    arch: self.context.arch_name().to_owned(),
                });
                return Ok(());
            };
            let native_coordinate = coordinate.with_classifier(classifier.clone())?;
            let native = NativeInfo {
                classifier,
                exclude: extract_excludes(library),
            };
            let source = if allow_embedded && info.url.trim().is_empty() {
                ArtifactSource::InstallerEmbedded
            } else {
                ArtifactSource::Mojang
            };
            self.add_download(
                native_coordinate,
                info,
                ArtifactScope::Native,
                source,
                Some(native),
            )?;
            return Ok(());
        }

        // A library with a natives map but no entry for this OS is simply absent here.
        if !library.natives.is_empty() {
            return Ok(());
        }

        let Some(info) = &library.downloads.artifact else {
            self.conflicts.add(ConflictKind::MissingArtifact {
                coordinate: Some(coordinate),
                reason: "library has no artifact and no native for this platform".to_owned(),
            });
            return Ok(());
        };
        let source = if allow_embedded && info.url.trim().is_empty() {
            ArtifactSource::InstallerEmbedded
        } else {
            ArtifactSource::Mojang
        };
        self.add_download(coordinate, info, ArtifactScope::Launch, source, None)?;
        Ok(())
    }

    fn add_loader(&mut self, library: &ProfileLibrary) -> Result<()> {
        let coordinate = MavenCoordinate::parse(&library.name)?;
        if self.excluded(&coordinate) {
            return Ok(());
        }
        if library.url.trim().is_empty() {
            self.conflicts.add(ConflictKind::MissingArtifact {
                coordinate: Some(coordinate),
                reason: "loader profile library has no maven repository url".to_owned(),
            });
            return Ok(());
        }
        let base = validate_http_url(&library.url)?;
        let url = coordinate.url(&base)?;
        let path = coordinate.path();
        let mut hashes = Vec::new();
        for (algorithm, value) in [
            (HashAlgorithm::Md5, library.md5.as_deref()),
            (HashAlgorithm::Sha1, library.sha1.as_deref()),
            (HashAlgorithm::Sha256, library.sha256.as_deref()),
            (HashAlgorithm::Sha512, library.sha512.as_deref()),
        ] {
            if let Some(value) = value {
                hashes.push(hash_for(&coordinate, algorithm, value)?);
            }
        }
        let provenance = if hashes.is_empty() {
            HashProvenance::Sidecar {
                algorithm: HashAlgorithm::Sha1,
                url: join_maven(&base, &format!("{path}.sha1"))?,
            }
        } else {
            HashProvenance::Inline
        };
        let scope = if coordinate.is_native() {
            ArtifactScope::Native
        } else {
            ArtifactScope::Launch
        };
        let native = coordinate.is_native().then(|| NativeInfo {
            classifier: coordinate.classifier.clone().unwrap_or_default(),
            exclude: Vec::new(),
        });
        let artifact = ResolvedArtifact {
            coordinate,
            url: Some(url),
            size: library.size,
            hashes,
            provenance,
            path,
            scope,
            native,
            source: ArtifactSource::LoaderProfile,
        };
        self.push(artifact);
        Ok(())
    }

    fn add_installer_library(&mut self, library: &InstallProfileLibrary) -> Result<()> {
        let coordinate = MavenCoordinate::parse(&library.name)?;
        if self.excluded(&coordinate) {
            return Ok(());
        }
        if let Some(info) = &library.downloads.artifact {
            let source = if info.url.trim().is_empty() {
                ArtifactSource::InstallerEmbedded
            } else {
                ArtifactSource::InstallerLibrary
            };
            self.add_download(coordinate, info, ArtifactScope::Installer, source, None)?;
            return Ok(());
        }
        if let Some(base) = library
            .url
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            let base = validate_http_url(base)?;
            let url = coordinate.url(&base)?;
            let path = coordinate.path();
            let artifact = ResolvedArtifact {
                coordinate,
                url: Some(url),
                size: None,
                hashes: Vec::new(),
                provenance: HashProvenance::Sidecar {
                    algorithm: HashAlgorithm::Sha1,
                    url: join_maven(&base, &format!("{path}.sha1"))?,
                },
                path,
                scope: ArtifactScope::Installer,
                native: None,
                source: ArtifactSource::InstallerLibrary,
            };
            self.push(artifact);
            return Ok(());
        }
        self.conflicts.add(ConflictKind::MissingArtifact {
            coordinate: Some(coordinate),
            reason: "installer library has no artifact, classifiers or maven base url".to_owned(),
        });
        Ok(())
    }

    fn add_download(
        &mut self,
        coordinate: MavenCoordinate,
        info: &DownloadInfo,
        scope: ArtifactScope,
        source: ArtifactSource,
        native: Option<NativeInfo>,
    ) -> Result<()> {
        let path = match &info.path {
            Some(path) => {
                validate_relative_path(Path::new(path)).map_err(|source| {
                    ResolverError::InvalidPath {
                        path: path.clone(),
                        source,
                    }
                })?;
                path.clone()
            }
            None => coordinate.path(),
        };
        let url = if info.url.trim().is_empty() {
            if source.is_embedded() {
                None
            } else {
                self.conflicts.add(ConflictKind::MissingArtifact {
                    coordinate: Some(coordinate),
                    reason: "artifact has an empty url".to_owned(),
                });
                return Ok(());
            }
        } else {
            Some(validate_http_url(&info.url)?)
        };
        let Some(sha1) = &info.sha1 else {
            self.conflicts.add(ConflictKind::MissingArtifact {
                coordinate: Some(coordinate),
                reason: "artifact has no sha1 and no sidecar".to_owned(),
            });
            return Ok(());
        };
        let hash = hash_for(&coordinate, HashAlgorithm::Sha1, sha1)?;
        let artifact = ResolvedArtifact {
            coordinate,
            url,
            size: info.size,
            hashes: vec![hash],
            provenance: HashProvenance::Inline,
            path,
            scope,
            native,
            source,
        };
        self.push(artifact);
        Ok(())
    }

    fn push(&mut self, artifact: ResolvedArtifact) {
        match artifact.scope {
            ArtifactScope::Launch => push_deduped(
                &mut self.launch,
                &mut self.seen_launch,
                &mut self.conflicts,
                artifact,
            ),
            ArtifactScope::Native => push_deduped(
                &mut self.natives,
                &mut self.seen_natives,
                &mut self.conflicts,
                artifact,
            ),
            ArtifactScope::Installer => push_deduped(
                &mut self.installer,
                &mut self.seen_installer,
                &mut self.conflicts,
                artifact,
            ),
        }
    }

    fn resolve_assets(&mut self, request: &ResolveRequest<'_>) -> Result<Vec<AssetReference>> {
        let Some(index) = request.asset_index else {
            return Ok(Vec::new());
        };
        let Some(index_id) = request.version.asset_index_id() else {
            return Err(ResolverError::InvalidStructure {
                message: "an asset index was supplied but the version has no assetIndex id"
                    .to_owned(),
            });
        };
        resolve_assets(index, index_id)
    }
}

fn extract_excludes(library: &Library) -> Vec<String> {
    library
        .extract
        .as_ref()
        .map(|extract| extract.exclude.clone())
        .unwrap_or_default()
}

fn hash_for(
    coordinate: &MavenCoordinate,
    algorithm: HashAlgorithm,
    value: &str,
) -> Result<ContentHash> {
    ContentHash::new(algorithm, value).map_err(|source| ResolverError::Hash {
        context: format!("{} of {coordinate}", algorithm.as_str()),
        source,
    })
}

fn push_deduped(
    bucket: &mut Vec<ResolvedArtifact>,
    seen: &mut BTreeMap<ArtifactKey, ResolvedArtifact>,
    conflicts: &mut ConflictReport,
    artifact: ResolvedArtifact,
) {
    let key = artifact.coordinate.key();
    if let Some(existing) = seen.get(&key) {
        if existing.url == artifact.url
            && existing.hashes == artifact.hashes
            && existing.size == artifact.size
            && existing.path == artifact.path
        {
            return;
        }
        conflicts.add(ConflictKind::DuplicateCoordinate {
            kept: existing.coordinate.clone(),
            dropped: artifact.coordinate.clone(),
            kept_url: existing.url.as_ref().map(ToString::to_string),
            dropped_url: artifact.url.as_ref().map(ToString::to_string),
            kept_hashes: existing.hashes_prefixed(),
            dropped_hashes: artifact.hashes_prefixed(),
        });
        return;
    }
    seen.insert(key, artifact.clone());
    bucket.push(artifact);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inherit::{Overlay, resolve_version};
    use launcher_metadata::LoaderProfile;
    use launcher_metadata::{Architecture, AssetIndex, Os, VersionJson};

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
    const SHA2: &str = "fedcba9876543210fedcba9876543210fedcba98";

    fn version(body: &str) -> VersionJson {
        VersionJson::parse(body).expect("fixture parses")
    }

    fn merged(body: &str) -> MergedVersion {
        resolve_version(&version(body), None, |_| None).expect("merge")
    }

    fn windows() -> ResolveContext {
        ResolveContext::new(Os::Windows, Architecture::X86_64)
    }

    fn linux() -> ResolveContext {
        ResolveContext::new(Os::Linux, Architecture::X86_64)
    }

    #[test]
    fn legacy_native_map_uses_arch_placeholder_and_extract() {
        let version = merged(&format!(
            r#"{{"id":"1.8.9","type":"release","mainClass":"net.minecraft.client.main.Main",
              "minecraftArguments":"--username ${{auth_player_name}}",
              "downloads":{{"client":{{"sha1":"{SHA}","size":1,
                "url":"https://piston-data.mojang.com/v1/objects/x/client.jar"}}}},
              "libraries":[
                {{"name":"org.lwjgl.lwjgl:lwjgl-platform:2.9.4-nightly-20150209",
                  "natives":{{"windows":"natives-windows-${{arch}}","linux":"natives-linux",
                    "osx":"natives-osx"}},
                  "downloads":{{"classifiers":{{
                    "natives-windows-32":{{"path":"org/lwjgl/lwjgl/lwjgl-platform/2.9.4/lwjgl-platform-2.9.4-natives-windows-32.jar","sha1":"{SHA}","size":1,"url":"https://libraries.minecraft.net/win32.jar"}},
                    "natives-windows-64":{{"path":"org/lwjgl/lwjgl/lwjgl-platform/2.9.4/lwjgl-platform-2.9.4-natives-windows-64.jar","sha1":"{SHA}","size":1,"url":"https://libraries.minecraft.net/win64.jar"}},
                    "natives-linux":{{"path":"org/lwjgl/lwjgl/lwjgl-platform/2.9.4/lwjgl-platform-2.9.4-natives-linux.jar","sha1":"{SHA}","size":1,"url":"https://libraries.minecraft.net/linux.jar"}}
                  }}}},
                  "extract":{{"exclude":["META-INF/"]}}}}
              ]}}"#
        ));
        let dependencies = DependencyResolver
            .resolve(&ResolveRequest::new(&version, windows()))
            .unwrap();
        assert_eq!(dependencies.libraries.len(), 0);
        assert_eq!(dependencies.natives.len(), 1);
        let native = &dependencies.natives[0];
        assert_eq!(
            native.coordinate.classifier.as_deref(),
            Some("natives-windows-64")
        );
        assert_eq!(native.native.as_ref().unwrap().exclude, ["META-INF/"]);
        assert_eq!(native.url.as_ref().unwrap().path(), "/win64.jar");
    }

    #[test]
    fn modern_26_natives_are_rule_gated_normal_libraries() {
        let version = merged(&format!(
            r#"{{"id":"26.3","type":"release","mainClass":"net.minecraft.client.main.Main",
              "assets":"26",
              "assetIndex":{{"id":"26","sha1":"{SHA}","size":1,"totalSize":2,
                "url":"https://piston-meta.mojang.com/v1/packages/x/26.json"}},
              "downloads":{{"client":{{"sha1":"{SHA}","size":1,
                "url":"https://piston-data.mojang.com/v1/objects/x/client.jar"}}}},
              "arguments":{{"game":["--username","${{auth_player_name}}"],"jvm":["-cp","${{classpath}}"]}},
              "libraries":[
                {{"name":"org.lwjgl:lwjgl:3.4.3",
                  "downloads":{{"artifact":{{"path":"org/lwjgl/lwjgl/3.4.3/lwjgl-3.4.3.jar","sha1":"{SHA}","size":1,"url":"https://libraries.minecraft.net/lwjgl.jar"}}}}}},
                {{"name":"org.lwjgl:lwjgl:3.4.3:natives-windows",
                  "downloads":{{"artifact":{{"path":"org/lwjgl/lwjgl/3.4.3/lwjgl-3.4.3-natives-windows.jar","sha1":"{SHA}","size":1,"url":"https://libraries.minecraft.net/lwjgl-natives-windows.jar"}}}},
                  "rules":[{{"action":"allow","os":{{"name":"windows","arch":"x86_64"}}}}]}},
                {{"name":"org.lwjgl:lwjgl:3.4.3:natives-linux",
                  "downloads":{{"artifact":{{"path":"org/lwjgl/lwjgl/3.4.3/lwjgl-3.4.3-natives-linux.jar","sha1":"{SHA}","size":1,"url":"https://libraries.minecraft.net/lwjgl-natives-linux.jar"}}}},
                  "rules":[{{"action":"allow","os":{{"name":"linux","arch":"x86_64"}}}}]}}
              ]}}"#
        ));

        let windows_result = DependencyResolver
            .resolve(&ResolveRequest::new(&version, windows()))
            .unwrap();
        assert_eq!(windows_result.libraries.len(), 1);
        assert_eq!(windows_result.natives.len(), 1);
        assert_eq!(
            windows_result.natives[0].coordinate.classifier.as_deref(),
            Some("natives-windows")
        );

        let linux_result = DependencyResolver
            .resolve(&ResolveRequest::new(&version, linux()))
            .unwrap();
        assert_eq!(linux_result.natives.len(), 1);
        assert_eq!(
            linux_result.natives[0].coordinate.classifier.as_deref(),
            Some("natives-linux")
        );
    }

    #[test]
    fn fabric_hashless_library_gets_a_sidecar_and_inline_hashes_stay_inline() {
        let parent = version(&format!(
            r#"{{"id":"1.20.1","type":"release","mainClass":"net.minecraft.client.main.Main",
              "assets":"5",
              "arguments":{{"game":[],"jvm":[]}},
              "libraries":[{{"name":"com.mojang:brigadier:1.0.18",
                "downloads":{{"artifact":{{"path":"com/mojang/brigadier/1.0.18/brigadier-1.0.18.jar","sha1":"{SHA}","size":1,"url":"https://libraries.minecraft.net/brigadier.jar"}}}}}}]}}"#
        ));
        let profile = LoaderProfile::parse(&format!(
            r#"{{"id":"fabric-loader-0.20.1-1.20.1","inheritsFrom":"1.20.1",
              "mainClass":"FabricMain","arguments":{{"game":[],"jvm":["-Dfabric=true"]}},
              "libraries":[
                {{"name":"net.fabricmc:fabric-loader:0.20.1","url":"https://maven.fabricmc.net/"}},
                {{"name":"org.ow2.asm:asm:9.10.1","url":"https://maven.fabricmc.net/",
                  "md5":"0123456789abcdef0123456789abcdef","sha1":"{SHA}",
                  "sha256":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                  "sha512":"{}","size":1}}
              ]}}"#,
            "a".repeat(128)
        ))
        .unwrap();
        let merged = resolve_version(&parent, Some(Overlay::Loader(&profile)), |_| None).unwrap();
        let dependencies = DependencyResolver
            .resolve(&ResolveRequest::new(&merged, linux()))
            .unwrap();

        assert_eq!(dependencies.libraries.len(), 3);
        assert_eq!(
            dependencies
                .libraries
                .iter()
                .map(|artifact| artifact.coordinate.to_string())
                .collect::<Vec<_>>(),
            [
                "net.fabricmc:fabric-loader:0.20.1",
                "org.ow2.asm:asm:9.10.1",
                "com.mojang:brigadier:1.0.18"
            ]
        );
        let hashless = &dependencies.libraries[0];
        assert!(hashless.hashes.is_empty());
        assert!(matches!(
            hashless.provenance,
            HashProvenance::Sidecar {
                algorithm: HashAlgorithm::Sha1,
                ..
            }
        ));
        assert!(
            hashless
                .sidecar_url()
                .unwrap()
                .as_str()
                .ends_with("fabric-loader-0.20.1.jar.sha1")
        );
        assert_eq!(dependencies.libraries[1].hashes.len(), 4);
        assert_eq!(dependencies.libraries[1].provenance, HashProvenance::Inline);
        assert!(
            dependencies
                .libraries
                .iter()
                .all(ResolvedArtifact::is_verifiable)
        );
    }

    #[test]
    fn forge_installer_libraries_keep_embedded_and_maven_sources() {
        let version = merged(&format!(
            r#"{{"id":"1.20.1","type":"release","mainClass":"net.minecraft.client.main.Main",
              "assets":"5","arguments":{{"game":[],"jvm":[]}},
              "downloads":{{"client":{{"sha1":"{SHA}","size":1,
                "url":"https://piston-data.mojang.com/v1/objects/x/client.jar"}}}}}}"#
        ));
        let installer = InstallProfile::parse(&format!(
            r#"{{"spec":1,"profile":"Forge","version":"1.20.1-forge-47.4.10",
              "minecraft":"1.20.1","json":"/version.json",
              "serverJarPath":"{{LIBRARY_DIR}}/net/minecraft/server/1.20.1/server-1.20.1.jar",
              "data":{{}},"processors":[],
              "libraries":[
                {{"name":"net.minecraftforge:installertools:1.4.1",
                  "downloads":{{"artifact":{{"path":"net/minecraftforge/installertools/1.4.1/installertools-1.4.1.jar","sha1":"{SHA}","size":1,"url":"https://maven.minecraftforge.net/installertools.jar"}}}}}},
                {{"name":"net.neoforged:coremods:5.3.1","url":"https://maven.neoforged.net/releases/"}},
                {{"name":"net.minecraftforge:forge:1.12.2-14.23.5.2860",
                  "downloads":{{"artifact":{{"path":"net/minecraftforge/forge/1.12.2-14.23.5.2860/forge-1.12.2-14.23.5.2860.jar","sha1":"{SHA}","size":1,"url":""}}}}}}
              ]}}"#
        ))
        .unwrap();
        let dependencies = DependencyResolver
            .resolve(&ResolveRequest::new(&version, linux()).with_installer(&installer))
            .unwrap();
        assert_eq!(dependencies.libraries.len(), 0);
        assert_eq!(dependencies.installer_libraries.len(), 3);
        assert_eq!(
            dependencies.installer_libraries[0].source,
            ArtifactSource::InstallerLibrary
        );
        assert_eq!(
            dependencies.installer_libraries[1].source,
            ArtifactSource::InstallerLibrary
        );
        assert!(matches!(
            dependencies.installer_libraries[1].provenance,
            HashProvenance::Sidecar { .. }
        ));
        assert_eq!(
            dependencies.installer_libraries[2].source,
            ArtifactSource::InstallerEmbedded
        );
        assert!(dependencies.installer_libraries[2].url.is_none());
        assert_eq!(
            dependencies.installer_libraries[2].path,
            "net/minecraftforge/forge/1.12.2-14.23.5.2860/forge-1.12.2-14.23.5.2860.jar"
        );
    }

    #[test]
    fn duplicates_keep_child_first_and_report_the_drop() {
        let version = merged(&format!(
            r#"{{"id":"x","type":"release","mainClass":"M",
              "downloads":{{"client":{{"sha1":"{SHA}","size":1,
                "url":"https://piston-data.mojang.com/v1/objects/x/client.jar"}}}},
              "arguments":{{"game":[],"jvm":[]}},
              "libraries":[
                {{"name":"org.ow2.asm:asm:9.6",
                  "downloads":{{"artifact":{{"path":"org/ow2/asm/asm/9.6/asm-9.6.jar","sha1":"{SHA}","size":1,"url":"https://example.invalid/new.jar"}}}}}},
                {{"name":"org.ow2.asm:asm:9.3",
                  "downloads":{{"artifact":{{"path":"org/ow2/asm/asm/9.3/asm-9.3.jar","sha1":"{SHA2}","size":1,"url":"https://example.invalid/old.jar"}}}}}}
              ]}}"#
        ));
        let dependencies = DependencyResolver
            .resolve(&ResolveRequest::new(&version, linux()))
            .unwrap();
        assert_eq!(dependencies.libraries.len(), 1);
        assert_eq!(
            dependencies.libraries[0].coordinate.to_string(),
            "org.ow2.asm:asm:9.6"
        );
        assert_eq!(dependencies.conflicts.len(), 1);
        assert!(matches!(
            dependencies.conflicts.as_slice()[0].kind,
            ConflictKind::DuplicateCoordinate { .. }
        ));
    }

    #[test]
    fn identical_duplicates_are_dropped_silently() {
        let library = format!(
            r#"{{"name":"org.ow2.asm:asm:9.6",
              "downloads":{{"artifact":{{"path":"org/ow2/asm/asm/9.6/asm-9.6.jar","sha1":"{SHA}","size":1,"url":"https://example.invalid/asm.jar"}}}}}}"#
        );
        let version = merged(&format!(
            r#"{{"id":"x","type":"release","mainClass":"M",
              "downloads":{{"client":{{"sha1":"{SHA}","size":1,
                "url":"https://piston-data.mojang.com/v1/objects/x/client.jar"}}}},
              "arguments":{{"game":[],"jvm":[]}},
              "libraries":[{library},{library}]}}"#
        ));
        let dependencies = DependencyResolver
            .resolve(&ResolveRequest::new(&version, linux()))
            .unwrap();
        assert_eq!(dependencies.libraries.len(), 1);
        assert!(dependencies.conflicts.is_empty());
    }

    #[test]
    fn exclusions_remove_matching_libraries() {
        let version = merged(&format!(
            r#"{{"id":"x","type":"release","mainClass":"M",
              "arguments":{{"game":[],"jvm":[]}},
              "libraries":[
                {{"name":"org.ow2.asm:asm:9.6",
                  "downloads":{{"artifact":{{"path":"org/ow2/asm/asm/9.6/asm-9.6.jar","sha1":"{SHA}","size":1,"url":"https://example.invalid/asm.jar"}}}}}},
                {{"name":"com.mojang:brigadier:1.0.18",
                  "downloads":{{"artifact":{{"path":"com/mojang/brigadier/1.0.18/brigadier-1.0.18.jar","sha1":"{SHA}","size":1,"url":"https://example.invalid/brigadier.jar"}}}}}}
              ]}}"#
        ));
        let exclusions = vec![Exclusion::parse("org.ow2.asm:*").unwrap()];
        let dependencies = DependencyResolver
            .resolve(&ResolveRequest::new(&version, linux()).with_exclusions(&exclusions))
            .unwrap();
        assert_eq!(dependencies.libraries.len(), 1);
        assert_eq!(
            dependencies.libraries[0].coordinate.group_artifact(),
            "com.mojang:brigadier"
        );
    }

    #[test]
    fn unsupported_native_and_rule_mismatch_are_reported() {
        let unsupported = merged(&format!(
            r#"{{"id":"x","type":"release","mainClass":"M",
              "downloads":{{"client":{{"sha1":"{SHA}","size":1,
                "url":"https://piston-data.mojang.com/v1/objects/x/client.jar"}}}},
              "arguments":{{"game":[],"jvm":[]}},
              "libraries":[{{"name":"g:a:1",
                "natives":{{"windows":"natives-windows","linux":"natives-linux"}},
                "downloads":{{"classifiers":{{"natives-windows":{{"path":"g/a/1/a-1-natives-windows.jar","sha1":"{SHA}","size":1,"url":"https://example.invalid/win.jar"}}}}}}}}]}}"#
        ));
        let dependencies = DependencyResolver
            .resolve(&ResolveRequest::new(&unsupported, linux()))
            .unwrap();
        assert!(matches!(
            dependencies.conflicts.as_slice()[0].kind,
            ConflictKind::UnsupportedNative { .. }
        ));

        let mismatch = merged(&format!(
            r#"{{"id":"x","type":"release","mainClass":"M",
              "downloads":{{"client":{{"sha1":"{SHA}","size":1,
                "url":"https://piston-data.mojang.com/v1/objects/x/client.jar"}}}},
              "arguments":{{"game":[],"jvm":[]}},
              "libraries":[{{"name":"g:a:1",
                "natives":{{"windows":"natives-windows"}},
                "rules":[{{"action":"allow","os":{{"name":"linux"}}}}],
                "downloads":{{"classifiers":{{"natives-windows":{{"path":"g/a/1/a-1-natives-windows.jar","sha1":"{SHA}","size":1,"url":"https://example.invalid/win.jar"}}}}}}}}]}}"#
        ));
        let dependencies = DependencyResolver
            .resolve(&ResolveRequest::new(&mismatch, windows()))
            .unwrap();
        assert!(matches!(
            dependencies.conflicts.as_slice()[0].kind,
            ConflictKind::RuleMismatch { .. }
        ));
    }

    #[test]
    fn missing_url_and_missing_hash_block_the_artifact() {
        let version = merged(&format!(
            r#"{{"id":"x","type":"release","mainClass":"M",
              "downloads":{{"client":{{"sha1":"{SHA}","size":1,
                "url":"https://piston-data.mojang.com/v1/objects/x/client.jar"}}}},
              "arguments":{{"game":[],"jvm":[]}},
              "libraries":[
                {{"name":"g:no-url:1","downloads":{{"artifact":{{"path":"g/no-url/1/no-url-1.jar","sha1":"{SHA}","size":1,"url":""}}}}}},
                {{"name":"g:no-hash:1","downloads":{{"artifact":{{"path":"g/no-hash/1/no-hash-1.jar","size":1,"url":"https://example.invalid/no-hash.jar"}}}}}}
              ]}}"#
        ));
        let dependencies = DependencyResolver
            .resolve(&ResolveRequest::new(&version, linux()))
            .unwrap();
        assert!(dependencies.libraries.is_empty());
        assert_eq!(dependencies.conflicts.len(), 2);
        assert!(dependencies.is_blocked());
        assert!(
            dependencies
                .conflicts
                .iter()
                .all(|conflict| matches!(conflict.kind, ConflictKind::MissingArtifact { .. }))
        );
    }

    #[test]
    fn assets_are_resolved_when_supplied() {
        let version = merged(&format!(
            r#"{{"id":"x","type":"release","mainClass":"M","assets":"legacy",
              "assetIndex":{{"id":"legacy","sha1":"{SHA}","size":1,"totalSize":2,
                "url":"https://piston-meta.mojang.com/v1/packages/x/legacy.json"}},
              "arguments":{{"game":[],"jvm":[]}}}}"#
        ));
        let index = AssetIndex::parse(&format!(
            r#"{{"virtual":true,"objects":{{"minecraft/lang/en_us.json":{{"hash":"{SHA}","size":3}}}}}}"#
        ))
        .unwrap();
        let dependencies = DependencyResolver
            .resolve(&ResolveRequest::new(&version, linux()).with_asset_index(&index))
            .unwrap();
        assert_eq!(dependencies.assets.len(), 1);
        assert_eq!(
            dependencies.assets[0].path,
            Path::new("virtual")
                .join("legacy")
                .join("minecraft/lang/en_us.json")
        );
    }

    #[test]
    fn legacy_1_6_4_has_no_java_version_and_generic_natives() {
        let version = merged(&format!(
            r#"{{"id":"1.6.4","type":"release","mainClass":"net.minecraft.client.main.Main",
              "minecraftArguments":"--username ${{auth_player_name}} --session ${{auth_session}}",
              "downloads":{{"client":{{"sha1":"{SHA}","size":1,
                "url":"https://launcher.mojang.com/v1/objects/x/client.jar"}}}},
              "libraries":[
                {{"name":"org.lwjgl.lwjgl:lwjgl-platform:2.9.0",
                  "natives":{{"windows":"natives-windows","linux":"natives-linux","osx":"natives-osx"}},
                  "downloads":{{"classifiers":{{
                    "natives-windows":{{"path":"org/lwjgl/lwjgl/lwjgl-platform/2.9.0/lwjgl-platform-2.9.0-natives-windows.jar","sha1":"{SHA}","size":1,"url":"https://libraries.minecraft.net/win.jar"}},
                    "natives-linux":{{"path":"org/lwjgl/lwjgl/lwjgl-platform/2.9.0/lwjgl-platform-2.9.0-natives-linux.jar","sha1":"{SHA}","size":1,"url":"https://libraries.minecraft.net/linux.jar"}}
                  }}}}}}
              ]}}"#
        ));
        assert_eq!(version.java_major(), 8);
        assert!(version.uses_legacy_arguments());
        assert!(version.asset_index_id().is_none());

        let dependencies = DependencyResolver
            .resolve(&ResolveRequest::new(&version, windows()))
            .unwrap();
        assert_eq!(dependencies.natives.len(), 1);
        assert_eq!(
            dependencies.natives[0].coordinate.classifier.as_deref(),
            Some("natives-windows")
        );
        assert!(dependencies.assets.is_empty());
    }

    #[test]
    fn quilt_profile_all_hashless_uses_one_sidecar_per_library() {
        let parent = version(&format!(
            r#"{{"id":"1.21.1","type":"release","mainClass":"net.minecraft.client.main.Main",
              "downloads":{{"client":{{"sha1":"{SHA}","size":1,
                "url":"https://piston-data.mojang.com/v1/objects/x/client.jar"}}}},
              "arguments":{{"game":[],"jvm":[]}}}}"#
        ));
        let profile = LoaderProfile::parse(
            r#"{"id":"quilt-loader-0.20.0-beta.9-1.21.1","inheritsFrom":"1.21.1",
              "mainClass":"org.quiltmc.loader.impl.launch.knot.KnotClient",
              "arguments":{"game":[],"jvm":["-Dquilt=true"]},
              "libraries":[
                {"name":"org.quiltmc:quilt-loader:0.20.0-beta.9","url":"https://maven.quiltmc.org/repository/release/"},
                {"name":"org.quiltmc:hashed:0.2.0","url":"https://maven.quiltmc.org/repository/release/"},
                {"name":"net.fabricmc:intermediary:1.21.1","url":"https://maven.fabricmc.net/"}
              ]}"#,
        )
        .unwrap();
        let merged = resolve_version(&parent, Some(Overlay::Loader(&profile)), |_| None).unwrap();
        let dependencies = DependencyResolver
            .resolve(&ResolveRequest::new(&merged, linux()))
            .unwrap();
        assert!(dependencies.conflicts.is_empty());
        assert_eq!(dependencies.libraries.len(), 3);
        assert!(dependencies.libraries.iter().all(|artifact| {
            artifact.hashes.is_empty()
                && artifact
                    .sidecar_url()
                    .is_some_and(|url| url.as_str().ends_with(".jar.sha1"))
                && artifact.is_verifiable()
        }));
    }

    #[test]
    fn output_is_deterministic() {
        let version = merged(&format!(
            r#"{{"id":"x","type":"release","mainClass":"M",
              "downloads":{{"client":{{"sha1":"{SHA}","size":1,
                "url":"https://piston-data.mojang.com/v1/objects/x/client.jar"}}}},
              "arguments":{{"game":[],"jvm":[]}},
              "libraries":[
                {{"name":"g:b:1","downloads":{{"artifact":{{"path":"g/b/1/b-1.jar","sha1":"{SHA}","size":1,"url":"https://example.invalid/b.jar"}}}}}},
                {{"name":"g:a:1","downloads":{{"artifact":{{"path":"g/a/1/a-1.jar","sha1":"{SHA}","size":1,"url":"https://example.invalid/a.jar"}}}}}}
              ]}}"#
        ));
        let first = DependencyResolver
            .resolve(&ResolveRequest::new(&version, linux()))
            .unwrap();
        let second = DependencyResolver
            .resolve(&ResolveRequest::new(&version, linux()))
            .unwrap();
        assert_eq!(first, second);
        assert_eq!(
            first
                .libraries
                .iter()
                .map(|artifact| artifact.coordinate.to_string())
                .collect::<Vec<_>>(),
            ["g:b:1", "g:a:1"]
        );
    }
}
