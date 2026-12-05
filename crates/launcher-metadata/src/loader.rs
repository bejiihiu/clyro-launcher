//! Shared loader metadata vocabulary for Fabric and Quilt.
//!
//! The two providers speak almost the same wire language: a list of game versions, a list of
//! loader versions, an optional installer list and a launcher profile that `inheritsFrom` a
//! vanilla version. What differs is what the documents leave out:
//!
//! - Quilt's v3 loader list has no `stable` flag at all, so [`LoaderChannel`] has an explicit
//!   [`LoaderChannel::Unknown`] state instead of pretending `false` means "unstable".
//! - Quilt profile libraries carry only `name` and `url`; Fabric usually carries all four
//!   hashes plus a size, but its own loader/intermediary entries are hashless too. So a
//!   [`ProfileLibrary`] keeps every digest optional and reports
//!   [`ProfileLibrary::needs_sidecar_verification`] when there is nothing inline to verify
//!   against.
//!
//! A loader profile is never merged into a Mojang [`VersionJson`] here. The overlay contract
//! ([`LoaderProfile::overlay_for`]) keeps the vanilla libraries and the loader libraries as two
//! separate lists, because collapsing them into `mojang::Library` would drop MD5/SHA-256/SHA-512
//! and the sidecar decision.
//!
//! # Merge contract
//!
//! 1. `inheritsFrom` names the vanilla version; it must match the parent exactly.
//! 2. The loader `mainClass` replaces the vanilla one.
//! 3. Loader `arguments.game`/`arguments.jvm` are appended after the parent's arguments; rules on
//!    the parent's arguments survive untouched.
//! 4. Loader libraries are appended after the vanilla libraries, in document order.
//! 5. The profile `id` is metadata only; the launcher uses its own instance/version id.

use std::fmt;

use rv_maven_types::{CoordinateField, layout, validate_coordinate_component};
use serde::{Deserialize, Serialize};
use url::Url;

use launcher_utils::HashAlgorithm;

use crate::error::{MetadataError, Result, parse_json, parse_url, schema};
use crate::mojang::manifest::VersionType;
use crate::mojang::version::{Argument, Arguments, VersionJson};

/// Document name used in parse/schema errors for loader profiles.
const DOCUMENT_PROFILE: &str = "loader profile";

/// Document name used in parse/schema errors for loader lists.
const DOCUMENT_LOADER: &str = "loader versions";

/// Document name used in parse/schema errors for game lists.
const DOCUMENT_GAME: &str = "loader game versions";

/// Document name used in parse/schema errors for installer lists.
const DOCUMENT_INSTALLER: &str = "loader installer versions";

/// Document name used for one library inside a profile.
const DOCUMENT_LIBRARY: &str = "loader library";

/// A Minecraft version a loader claims to support.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoaderGameVersion {
    /// Opaque game id, e.g. `1.20.1`, `26.3`, `26.4-rc-1`.
    pub version: String,
    /// Whether the provider marks it as a stable release.
    pub stable: bool,
}

impl LoaderGameVersion {
    /// Parse a `<provider>/versions/game` array.
    pub fn parse_list(body: &str) -> Result<Vec<Self>> {
        let versions: Vec<Self> = parse_json(DOCUMENT_GAME, body)?;
        for (position, version) in versions.iter().enumerate() {
            if version.version.trim().is_empty() {
                return Err(schema(
                    DOCUMENT_GAME,
                    format!("versions[{position}].version is empty"),
                ));
            }
        }
        Ok(versions)
    }
}

/// What a loader list says about a release channel.
///
/// Fabric sends `stable: true|false`. Quilt v3 sends no stability flag for loaders, which is
/// [`LoaderChannel::Unknown`] — not "unstable". Callers that need a guaranteed stable loader
/// must handle `Unknown` instead of silently treating it as stable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LoaderChannel {
    /// The provider explicitly marked the entry stable.
    Stable,
    /// The provider explicitly marked the entry non-stable.
    Unstable,
    /// The provider does not publish a stability flag (Quilt loaders).
    Unknown,
}

impl LoaderChannel {
    /// Whether the provider explicitly called this entry stable.
    pub const fn is_stable(self) -> bool {
        matches!(self, Self::Stable)
    }

    /// Stable text form, handy for logs and UI filters.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Unstable => "unstable",
            Self::Unknown => "unknown",
        }
    }
}

impl fmt::Display for LoaderChannel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl From<Option<bool>> for LoaderChannel {
    fn from(stable: Option<bool>) -> Self {
        match stable {
            Some(true) => Self::Stable,
            Some(false) => Self::Unstable,
            None => Self::Unknown,
        }
    }
}

/// SHA-1/SHA-256/SHA-512 digests from a loader meta entry.
///
/// Quilt publishes all three for loaders and installers; Fabric publishes none. Absence is
/// represented as `None`, never as an empty string.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoaderHashes {
    /// SHA-1 digest, lowercase hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha1: Option<String>,
    /// SHA-256 digest, lowercase hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// SHA-512 digest, lowercase hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha512: Option<String>,
}

impl LoaderHashes {
    /// Whether the entry carries at least one digest.
    pub fn is_empty(&self) -> bool {
        self.sha1.is_none() && self.sha256.is_none() && self.sha512.is_none()
    }

    fn validate(&self, document: &'static str, context: &str) -> Result<()> {
        if let Some(value) = &self.sha1 {
            validate_digest(document, context, HashAlgorithm::Sha1, value)?;
        }
        if let Some(value) = &self.sha256 {
            validate_digest(document, context, HashAlgorithm::Sha256, value)?;
        }
        if let Some(value) = &self.sha512 {
            validate_digest(document, context, HashAlgorithm::Sha512, value)?;
        }
        Ok(())
    }
}

/// One loader release from `<provider>/versions/loader`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoaderVersion {
    /// Loader version as the provider spells it, e.g. `0.20.1` or `0.31.0-beta.6`.
    pub version: String,
    /// Maven identifier, e.g. `net.fabricmc:fabric-loader:0.20.1`.
    pub maven: String,
    /// Stability as published, or [`LoaderChannel::Unknown`] when the provider omits it.
    pub channel: LoaderChannel,
    /// Build number, when the provider publishes one.
    pub build: Option<u32>,
    /// Separator between the version and the build number (`"."`, `"+build."`).
    pub separator: Option<String>,
    /// Artifact size in bytes, when published (Quilt does, Fabric does not).
    pub file_size: Option<u64>,
    /// Digests, when published (Quilt does, Fabric does not).
    pub hashes: LoaderHashes,
}

impl LoaderVersion {
    /// Parse a `<provider>/versions/loader` array.
    pub fn parse_list(body: &str) -> Result<Vec<Self>> {
        let wire: Vec<WireLoaderVersion> = parse_json(DOCUMENT_LOADER, body)?;
        let mut versions = Vec::with_capacity(wire.len());
        for (position, entry) in wire.into_iter().enumerate() {
            let context = format!("versions[{position}]");
            let version = Self::from_wire(entry, &context)?;
            versions.push(version);
        }
        Ok(versions)
    }

    fn from_wire(entry: WireLoaderVersion, context: &str) -> Result<Self> {
        if entry.version.trim().is_empty() {
            return Err(schema(
                DOCUMENT_LOADER,
                format!("{context}.version is empty"),
            ));
        }
        validate_maven_identifier(DOCUMENT_LOADER, context, &entry.maven)?;
        entry.hashes.validate(DOCUMENT_LOADER, context)?;
        if entry.file_size == Some(0) {
            return Err(schema(
                DOCUMENT_LOADER,
                format!("{context}.file_size is zero"),
            ));
        }
        Ok(Self {
            version: entry.version,
            maven: entry.maven,
            channel: LoaderChannel::from(entry.stable),
            build: entry.build,
            separator: entry.separator,
            file_size: entry.file_size,
            hashes: entry.hashes,
        })
    }
}

/// One installer release from `<provider>/versions/installer`.
///
/// The installer jar is metadata only: this crate never runs it. Fabric publishes a URL and a
/// stability flag, Quilt publishes a URL plus size/digests and no stability flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoaderInstaller {
    /// Installer version.
    pub version: String,
    /// Maven identifier, e.g. `net.fabricmc:fabric-installer:1.1.2`.
    pub maven: String,
    /// Direct download URL for the installer jar.
    pub url: String,
    /// Stability as published, or [`LoaderChannel::Unknown`] when omitted.
    pub channel: LoaderChannel,
    /// Artifact size in bytes, when published.
    pub file_size: Option<u64>,
    /// Digests, when published.
    pub hashes: LoaderHashes,
}

impl LoaderInstaller {
    /// Parse a `<provider>/versions/installer` array.
    pub fn parse_list(body: &str) -> Result<Vec<Self>> {
        let wire: Vec<WireInstaller> = parse_json(DOCUMENT_INSTALLER, body)?;
        let mut installers = Vec::with_capacity(wire.len());
        for (position, entry) in wire.into_iter().enumerate() {
            let context = format!("versions[{position}]");
            if entry.version.trim().is_empty() {
                return Err(schema(
                    DOCUMENT_INSTALLER,
                    format!("{context}.version is empty"),
                ));
            }
            validate_maven_identifier(DOCUMENT_INSTALLER, &context, &entry.maven)?;
            parse_http_url(DOCUMENT_INSTALLER, &entry.url)?;
            entry.hashes.validate(DOCUMENT_INSTALLER, &context)?;
            if entry.file_size == Some(0) {
                return Err(schema(
                    DOCUMENT_INSTALLER,
                    format!("{context}.file_size is zero"),
                ));
            }
            installers.push(Self {
                version: entry.version,
                maven: entry.maven,
                url: entry.url,
                channel: LoaderChannel::from(entry.stable),
                file_size: entry.file_size,
                hashes: entry.hashes,
            });
        }
        Ok(installers)
    }
}

/// One `libraries[]` entry of a loader profile.
///
/// `url` is a Maven repository base, not a direct file URL. `name` is a `group:artifact:version`
/// coordinate. Fabric fills every digest and `size`; Quilt fills none. Fabric's own loader and
/// intermediary entries are also hashless, so "has hashes" is a per-entry property.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileLibrary {
    /// Maven coordinate `group:artifact:version`.
    pub name: String,
    /// Maven repository base URL.
    #[serde(default)]
    pub url: String,
    /// MD5 digest, when the provider publishes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub md5: Option<String>,
    /// SHA-1 digest, when the provider publishes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha1: Option<String>,
    /// SHA-256 digest, when the provider publishes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// SHA-512 digest, when the provider publishes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha512: Option<String>,
    /// Artifact size in bytes, when the provider publishes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

impl ProfileLibrary {
    /// Whether every inline digest and the size are present.
    pub fn has_inline_digests(&self) -> bool {
        self.md5.is_some()
            && self.sha1.is_some()
            && self.sha256.is_some()
            && self.sha512.is_some()
            && self.size.is_some()
    }

    /// Whether this library has no inline digest at all.
    ///
    /// Such an entry cannot be verified from the profile. The resolver/installer must fetch the
    /// Maven `.sha1` sidecar ([`Self::sidecar_url`]), verify the download against it, compute our
    /// own SHA-256 and record that as the artifact identity.
    pub fn needs_sidecar_verification(&self) -> bool {
        self.md5.is_none() && self.sha1.is_none() && self.sha256.is_none() && self.sha512.is_none()
    }

    /// Maven repository-relative path for the jar, e.g.
    /// `org/ow2/asm/asm/9.10.1/asm-9.10.1.jar`.
    pub fn maven_path(&self) -> Result<String> {
        let (group, artifact, version) = coordinate_parts(DOCUMENT_LIBRARY, &self.name)?;
        Ok(layout::artifact_path_from_parts(
            &group, &artifact, &version, &version, "jar", None,
        ))
    }

    /// Direct URL of the library jar.
    pub fn artifact_url(&self) -> Result<Url> {
        let path = self.maven_path()?;
        self.join_maven(&path)
    }

    /// URL of the Maven sidecar for a digest algorithm, e.g. `.../asm-9.10.1.jar.sha1`.
    ///
    /// The sidecar contains the lowercase hex digest in plain text. Fetch it, verify the
    /// downloaded jar, then record our own SHA-256; never treat the sidecar itself as identity.
    pub fn sidecar_url(&self, algorithm: HashAlgorithm) -> Result<Url> {
        let path = format!("{}.{}", self.maven_path()?, algorithm.as_str());
        self.join_maven(&path)
    }

    fn join_maven(&self, relative: &str) -> Result<Url> {
        let mut base = parse_http_url(DOCUMENT_LIBRARY, &self.url)?;
        if !base.path().ends_with('/') {
            let path = format!("{}/", base.path());
            base.set_path(&path);
        }
        base.join(relative)
            .map_err(|source| MetadataError::InvalidUrl {
                value: format!("{base}{relative}"),
                source,
            })
    }

    fn validate(&self, position: usize) -> Result<()> {
        let context = format!("libraries[{position}]");
        if self.name.trim().is_empty() {
            return Err(schema(DOCUMENT_PROFILE, format!("{context}.name is empty")));
        }
        coordinate_parts(DOCUMENT_PROFILE, &self.name)?;
        parse_http_url(DOCUMENT_PROFILE, &self.url)?;

        let digests = [
            self.md5.as_deref(),
            self.sha1.as_deref(),
            self.sha256.as_deref(),
            self.sha512.as_deref(),
        ];
        let hash_count = digests.iter().filter(|digest| digest.is_some()).count();
        let has_size = self.size.is_some();
        if hash_count == 0 && !has_size {
            // hashless entry: the Maven sidecar is the only verification source
            return Ok(());
        }
        if hash_count != digests.len() || !has_size {
            return Err(schema(
                DOCUMENT_PROFILE,
                format!(
                    "{context} (`{}`) carries a partial hash set ({hash_count} of 4 hashes, \
                     size {has_size}); a profile library must carry all four hashes and a size \
                     or none of them",
                    self.name
                ),
            ));
        }
        for (algorithm, digest) in [
            (HashAlgorithm::Md5, self.md5.as_deref()),
            (HashAlgorithm::Sha1, self.sha1.as_deref()),
            (HashAlgorithm::Sha256, self.sha256.as_deref()),
            (HashAlgorithm::Sha512, self.sha512.as_deref()),
        ] {
            if let Some(digest) = digest {
                validate_digest(DOCUMENT_PROFILE, &context, algorithm, digest)?;
            }
        }
        if self.size == Some(0) {
            return Err(schema(
                DOCUMENT_PROFILE,
                format!("{context} (`{}`) has a zero size", self.name),
            ));
        }
        Ok(())
    }
}

/// A launcher profile served by Fabric or Quilt.
///
/// The wire shape is the one the standard launcher consumes. Validation happens in
/// [`Self::parse`] (structure, libraries, arguments) and [`Self::validate_for`] (provider id,
/// requested game and loader version).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoaderProfile {
    /// Profile id, e.g. `fabric-loader-0.20.1-26.3`.
    pub id: String,
    /// Vanilla version this profile overlays.
    pub inherits_from: String,
    /// Entry point after the overlay.
    #[serde(default)]
    pub main_class: String,
    /// Extra game/JVM arguments.
    #[serde(default)]
    pub arguments: Arguments,
    /// Loader libraries, appended after the vanilla ones.
    #[serde(default)]
    pub libraries: Vec<ProfileLibrary>,
    /// Profile channel; both providers currently send `release`.
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub profile_type: Option<VersionType>,
    /// Generation time as sent (providers use both RFC 3339 and `+0000` spellings).
    #[serde(default)]
    pub release_time: String,
    /// Last modification time as sent.
    #[serde(default)]
    pub time: String,
}

impl LoaderProfile {
    /// Parse and structurally validate a profile body.
    pub fn parse(body: &str) -> Result<Self> {
        let profile: Self = parse_json(DOCUMENT_PROFILE, body)?;
        profile.validate_shape()?;
        Ok(profile)
    }

    /// Validate the provider-specific identity against the request.
    ///
    /// Both providers build the id as `<prefix><loader>-<game>` (`fabric-loader-0.20.1-26.3`).
    /// An exact match catches a profile for a different loader version or game even when the
    /// server answered 200.
    pub fn validate_for(
        &self,
        profile_prefix: &str,
        game: &str,
        loader_version: &str,
    ) -> Result<()> {
        if self.inherits_from != game {
            return Err(schema(
                DOCUMENT_PROFILE,
                format!(
                    "inheritsFrom `{}` does not match requested game `{game}`",
                    self.inherits_from
                ),
            ));
        }
        let expected_id = format!("{profile_prefix}{loader_version}-{game}");
        if self.id != expected_id {
            return Err(schema(
                DOCUMENT_PROFILE,
                format!(
                    "profile id `{}` does not match expected `{expected_id}` (loader {loader_version} \
                     on game {game})",
                    self.id
                ),
            ));
        }
        Ok(())
    }

    /// Libraries that carry no inline digest and need a Maven sidecar check.
    pub fn libraries_needing_sidecar_verification(&self) -> impl Iterator<Item = &ProfileLibrary> {
        self.libraries
            .iter()
            .filter(|library| library.needs_sidecar_verification())
    }

    /// Build the overlay this profile applies to a vanilla parent.
    ///
    /// The parent is not mutated and its argument rules survive. The returned
    /// [`LoaderOverlay`] keeps loader libraries in their own Maven-shaped list so no digest is
    /// lost.
    pub fn overlay_for(&self, parent: &VersionJson) -> Result<LoaderOverlay> {
        if parent.id.as_str() != self.inherits_from {
            return Err(schema(
                DOCUMENT_PROFILE,
                format!(
                    "profile inherits from `{}` but parent is `{}`",
                    self.inherits_from, parent.id
                ),
            ));
        }
        let Some(mut arguments) = parent.arguments.clone() else {
            return Err(schema(
                DOCUMENT_PROFILE,
                "parent version uses legacy minecraftArguments; loader overlays need modern \
                 arguments",
            ));
        };
        arguments.game.extend(self.arguments.game.iter().cloned());
        arguments.jvm.extend(self.arguments.jvm.iter().cloned());
        Ok(LoaderOverlay {
            parent: parent.id.clone(),
            main_class: self.main_class.clone(),
            arguments,
            libraries: self.libraries.clone(),
        })
    }

    fn validate_shape(&self) -> Result<()> {
        if self.id.trim().is_empty() {
            return Err(schema(DOCUMENT_PROFILE, "id is empty"));
        }
        if self.inherits_from.trim().is_empty() {
            return Err(schema(DOCUMENT_PROFILE, "inheritsFrom is empty"));
        }
        if self.main_class.trim().is_empty() {
            return Err(schema(DOCUMENT_PROFILE, "mainClass is empty"));
        }
        if self.arguments.jvm.is_empty() {
            return Err(schema(DOCUMENT_PROFILE, "arguments.jvm is empty"));
        }
        for (position, argument) in self
            .arguments
            .game
            .iter()
            .chain(&self.arguments.jvm)
            .chain(&self.arguments.default_user_jvm)
            .enumerate()
        {
            if !matches!(argument, Argument::Plain(_)) {
                return Err(schema(
                    DOCUMENT_PROFILE,
                    format!(
                        "arguments entry {position} is rule-gated; loader profiles only carry plain strings"
                    ),
                ));
            }
        }
        if self.libraries.is_empty() {
            return Err(schema(DOCUMENT_PROFILE, "libraries is empty"));
        }
        for (position, library) in self.libraries.iter().enumerate() {
            library.validate(position)?;
        }
        Ok(())
    }
}

/// The overlay a loader profile applies to its vanilla parent.
///
/// `arguments` is the parent's argument tree with the loader's game/JVM arguments appended.
/// `libraries` are the loader libraries to append after the parent's own libraries.
#[derive(Debug, Clone, PartialEq)]
pub struct LoaderOverlay {
    /// Vanilla parent version id.
    pub parent: crate::id::VersionId,
    /// Main class after the overlay (the loader wins).
    pub main_class: String,
    /// Parent arguments plus the loader's appended game/JVM arguments.
    pub arguments: Arguments,
    /// Loader libraries, in document order, to append after the vanilla libraries.
    pub libraries: Vec<ProfileLibrary>,
}

/// The small set of calls every loader metadata provider supports.
///
/// `installer_versions` has a default so a future loader without an installer list does not have
/// to fake an empty one; callers get a typed [`MetadataError::Unsupported`].
#[async_trait::async_trait]
pub trait LoaderMetadata: Send + Sync {
    /// Supported Minecraft versions, newest first.
    async fn game_versions(&self) -> Result<Vec<LoaderGameVersion>>;

    /// Loader releases, newest first.
    async fn loader_versions(&self) -> Result<Vec<LoaderVersion>>;

    /// Loader profile for one game/loader pair.
    async fn profile(&self, game: &str, loader_version: &str) -> Result<LoaderProfile>;

    /// Installer releases, when the provider publishes them.
    async fn installer_versions(&self) -> Result<Vec<LoaderInstaller>> {
        Err(MetadataError::Unsupported {
            operation: "installer versions",
        })
    }
}

#[derive(Deserialize)]
struct WireLoaderVersion {
    version: String,
    #[serde(default)]
    maven: String,
    #[serde(default)]
    build: Option<u32>,
    #[serde(default)]
    separator: Option<String>,
    #[serde(default)]
    stable: Option<bool>,
    #[serde(default)]
    file_size: Option<u64>,
    #[serde(default)]
    hashes: LoaderHashes,
}

#[derive(Deserialize)]
struct WireInstaller {
    version: String,
    #[serde(default)]
    maven: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    stable: Option<bool>,
    #[serde(default)]
    file_size: Option<u64>,
    #[serde(default)]
    hashes: LoaderHashes,
}

/// Select the first entry, which is the newest by the providers' documented ordering.
pub(crate) fn select_latest(versions: &[LoaderVersion]) -> Option<&LoaderVersion> {
    versions.first()
}

/// Select the first entry the provider explicitly marked stable.
///
/// Quilt never marks loaders, so this returns `None` there instead of guessing from a version
/// string.
pub(crate) fn select_latest_stable(versions: &[LoaderVersion]) -> Option<&LoaderVersion> {
    versions.iter().find(|version| version.channel.is_stable())
}

fn validate_maven_identifier(document: &'static str, context: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        return Err(schema(document, format!("{context}.maven is empty")));
    }
    coordinate_parts(document, value)?;
    Ok(())
}

/// Split and validate a Maven `group:artifact:version` coordinate.
///
/// Loader metadata only ever publishes this three-part form. Classifiers/packaging would change
/// the file name and the sidecar path, so they are refused instead of guessed.
fn coordinate_parts(document: &'static str, value: &str) -> Result<(String, String, String)> {
    let mut parts = value.split(':');
    let group = parts.next().unwrap_or_default();
    let artifact = parts.next().unwrap_or_default();
    let version = parts.next().unwrap_or_default();
    if parts.next().is_some() {
        return Err(schema(
            document,
            format!("`{value}` is not a group:artifact:version coordinate"),
        ));
    }
    if group.is_empty() || artifact.is_empty() || version.is_empty() {
        return Err(schema(
            document,
            format!("`{value}` is not a group:artifact:version coordinate"),
        ));
    }
    for (field, part) in [
        (CoordinateField::Group, group),
        (CoordinateField::Artifact, artifact),
        (CoordinateField::Version, version),
    ] {
        validate_coordinate_component(field, part)
            .map_err(|error| schema(document, format!("`{value}`: {error}")))?;
    }
    Ok((group.to_owned(), artifact.to_owned(), version.to_owned()))
}

fn validate_digest(
    document: &'static str,
    context: &str,
    algorithm: HashAlgorithm,
    value: &str,
) -> Result<()> {
    if value.len() != algorithm.hex_len() || !value.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(schema(
            document,
            format!(
                "{context} has an invalid {} digest `{value}`",
                algorithm.as_str()
            ),
        ));
    }
    Ok(())
}

fn parse_http_url(document: &'static str, value: &str) -> Result<Url> {
    if value.trim().is_empty() {
        return Err(schema(document, "url is empty"));
    }
    let url = parse_url(value)?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(schema(document, format!("`{value}` is not an http(s) URL")));
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoInstaller;

    #[async_trait::async_trait]
    impl LoaderMetadata for NoInstaller {
        async fn game_versions(&self) -> Result<Vec<LoaderGameVersion>> {
            Ok(Vec::new())
        }

        async fn loader_versions(&self) -> Result<Vec<LoaderVersion>> {
            Ok(Vec::new())
        }

        async fn profile(&self, _game: &str, _loader_version: &str) -> Result<LoaderProfile> {
            Err(MetadataError::Unsupported {
                operation: "profiles",
            })
        }
    }

    #[tokio::test]
    async fn installer_default_is_typed_unsupported() {
        assert!(matches!(
            NoInstaller.installer_versions().await,
            Err(MetadataError::Unsupported {
                operation: "installer versions"
            })
        ));
    }

    #[test]
    fn channel_maps_missing_flag_to_unknown() {
        assert_eq!(LoaderChannel::from(Some(true)), LoaderChannel::Stable);
        assert_eq!(LoaderChannel::from(Some(false)), LoaderChannel::Unstable);
        assert_eq!(LoaderChannel::from(None), LoaderChannel::Unknown);
        assert!(!LoaderChannel::Unknown.is_stable());
    }

    #[test]
    fn latest_differs_from_latest_stable_when_newest_is_unstable() {
        let unstable = LoaderVersion {
            version: "0.21.0-beta.1".to_owned(),
            maven: "net.fabricmc:fabric-loader:0.21.0-beta.1".to_owned(),
            channel: LoaderChannel::Unstable,
            build: Some(1),
            separator: Some(".".to_owned()),
            file_size: None,
            hashes: LoaderHashes::default(),
        };
        let stable = LoaderVersion {
            version: "0.20.1".to_owned(),
            maven: "net.fabricmc:fabric-loader:0.20.1".to_owned(),
            channel: LoaderChannel::Stable,
            build: Some(1),
            separator: Some(".".to_owned()),
            file_size: None,
            hashes: LoaderHashes::default(),
        };
        let versions = vec![unstable, stable];
        assert_eq!(
            select_latest(&versions).map(|version| version.version.as_str()),
            Some("0.21.0-beta.1")
        );
        assert_eq!(
            select_latest_stable(&versions).map(|version| version.version.as_str()),
            Some("0.20.1")
        );
    }

    #[test]
    fn coordinate_split_rejects_classifiers() {
        assert!(coordinate_parts(DOCUMENT_LIBRARY, "org.ow2.asm:asm:9.10.1").is_ok());
        assert!(coordinate_parts(DOCUMENT_LIBRARY, "org.ow2.asm:asm:9.10.1:test").is_err());
        assert!(coordinate_parts(DOCUMENT_LIBRARY, "org.ow2.asm:asm").is_err());
    }
}
