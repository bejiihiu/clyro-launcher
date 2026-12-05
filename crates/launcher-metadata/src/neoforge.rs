//! NeoForge metadata: maven layout, era-aware coordinates and installer access.
//!
//! NeoForge uses the same installer profile/processor engine as Forge, but it is not a
//! byte-identical copy: the artifact group/name changed, 1.20.1 is a legacy fork published as
//! `net.neoforged:forge`, and 1.20.2+ versions encode the Minecraft version in the loader version
//! itself. This module keeps the shared wire model in [`crate::forge`] and adds only the NeoForge
//! deltas:
//!
//! - `1.20.1`: `net.neoforged:forge:{mc}-{loader}` (the legacy fork).
//! - `1.20.2` – `1.21.x`: `net.neoforged:neoforge:{major}.{minor}.{build}` where `major` is the
//!   Minecraft minor and `minor` the Minecraft patch (`21.1.268` = MC `1.21.1`). A zero patch is
//!   omitted (`21.0.9` = MC `1.21`).
//! - `26.x`: the version carries the full Minecraft version (`26.3.0.119` = MC `26.3`, build
//!   `119`), with a zero patch acting as the build-slot separator.
//!
//! Processor metadata is the same shape as Forge spec 1. NeoForge 21.x processors have no
//! `outputs` map, and that is legal; never assume the Forge field set is byte-identical.

use std::collections::BTreeSet;
use std::time::Duration;

use launcher_db::Database;
use launcher_utils::HashAlgorithm;
use url::Url;

use crate::error::{MetadataError, Result, schema};
use crate::fetch::{DocumentFetcher, api_base};
use crate::forge::{InstallerArtifact, MavenArtifact, VERSION_JSON_ENTRY, parse_sha1_sidecar};
use crate::http::HttpConfig;

/// Cache source family for NeoForge metadata.
pub const SOURCE_NAME: &str = "neoforge";

/// Default NeoForge maven repository.
pub const DEFAULT_MAVEN_URL: &str = "https://maven.neoforged.net/releases/";

/// Group id of every NeoForge artifact.
pub const NEOFORGE_GROUP: &str = "net.neoforged";

/// Artifact id used from 1.20.2 onward.
pub const NEOFORGE_ARTIFACT: &str = "neoforge";

/// Artifact id used by the 1.20.1 legacy fork.
pub const LEGACY_ARTIFACT: &str = "forge";

const DOCUMENT_CONFIG: &str = "neoforge config";
const DOCUMENT_COORDINATE: &str = "neoforge coordinate";
const NEOFORGE_METADATA_PATH: &str = "net/neoforged/neoforge/maven-metadata.xml";
const LEGACY_METADATA_PATH: &str = "net/neoforged/forge/maven-metadata.xml";
const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(3600);

/// Which maven artifact family a NeoForge release lives in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NeoForgeFlavor {
    /// `net.neoforged:neoforge` (1.20.2 and later).
    NeoForge,
    /// `net.neoforged:forge` (the 1.20.1 fork).
    LegacyForge,
}

impl NeoForgeFlavor {
    /// Artifact id for this flavor.
    pub const fn artifact(self) -> &'static str {
        match self {
            Self::NeoForge => NEOFORGE_ARTIFACT,
            Self::LegacyForge => LEGACY_ARTIFACT,
        }
    }
}

/// A resolved NeoForge artifact coordinate plus the game/loader pair it denotes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeoForgeCoordinate {
    /// Artifact family.
    pub flavor: NeoForgeFlavor,
    /// Main maven artifact (no classifier).
    pub artifact: MavenArtifact,
    /// Minecraft version this release targets.
    pub game: String,
    /// Bare loader/build version (`47.1.106`, `21.1.268`).
    pub loader: String,
    /// Full published maven version (`1.20.1-47.1.106`, `21.1.268`).
    pub version: String,
}

impl NeoForgeCoordinate {
    /// Resolve the coordinate for a game/loader pair.
    ///
    /// `loader` may include the `neoforge-` prefix used by the launch profile id; it is stripped.
    /// For the 1.20.1 fork it may also be the full `1.20.1-47.1.106` version.
    pub fn for_pair(game: &str, loader: &str) -> Result<Self> {
        validate_game_id(game)?;
        let loader = loader.trim();
        if loader.is_empty() || loader.chars().any(char::is_control) {
            return Err(schema(DOCUMENT_COORDINATE, "loader version is empty"));
        }
        if game == "1.20.1" {
            let version = if let Some(bare) = loader.strip_prefix("1.20.1-") {
                if !is_legacy_loader(bare) {
                    return Err(schema(
                        DOCUMENT_COORDINATE,
                        format!("`{loader}` is not a NeoForge 1.20.1 version"),
                    ));
                }
                loader.to_owned()
            } else if is_legacy_loader(loader) {
                format!("1.20.1-{loader}")
            } else {
                return Err(schema(
                    DOCUMENT_COORDINATE,
                    format!("`{loader}` is not a NeoForge 1.20.1 version"),
                ));
            };
            let bare = version
                .strip_prefix("1.20.1-")
                .unwrap_or(version.as_str())
                .to_owned();
            let artifact = MavenArtifact::new(NEOFORGE_GROUP, LEGACY_ARTIFACT, version.clone())?;
            return Ok(Self {
                flavor: NeoForgeFlavor::LegacyForge,
                artifact,
                game: game.to_owned(),
                loader: bare,
                version,
            });
        }

        if loader.starts_with("1.20.1-") || (loader.starts_with("1.") && loader.contains('-')) {
            return Err(schema(
                DOCUMENT_COORDINATE,
                format!(
                    "`{loader}` is a legacy Forge-style version, not NeoForge {}",
                    game
                ),
            ));
        }
        let version = loader
            .strip_prefix("neoforge-")
            .unwrap_or(loader)
            .to_owned();
        let decoded = neoforge_game_version(&version).ok_or_else(|| {
            schema(
                DOCUMENT_COORDINATE,
                format!("`{version}` does not encode a Minecraft version"),
            )
        })?;
        if decoded != game {
            return Err(schema(
                DOCUMENT_COORDINATE,
                format!("`{version}` targets Minecraft {decoded}, not {game}"),
            ));
        }
        let artifact = MavenArtifact::new(NEOFORGE_GROUP, NEOFORGE_ARTIFACT, version.clone())?;
        Ok(Self {
            flavor: NeoForgeFlavor::NeoForge,
            artifact,
            game: game.to_owned(),
            loader: version.clone(),
            version,
        })
    }

    /// Installer jar coordinate (`-installer.jar`).
    pub fn installer(&self) -> MavenArtifact {
        self.artifact.with_classifier("installer", "jar")
    }

    /// Universal jar coordinate (`-universal.jar`).
    pub fn universal(&self) -> MavenArtifact {
        self.artifact.with_classifier("universal", "jar")
    }
}

/// Decode a `net.neoforged:neoforge` version into a Minecraft version.
///
/// `21.1.268` -> `1.21.1`, `21.0.9` -> `1.21`, `26.3.0.119` -> `26.3`. Prerelease/build suffixes
/// (`-beta`, `+snapshot-N`) are ignored for decoding.
pub fn neoforge_game_version(version: &str) -> Option<String> {
    let core = version.split(['-', '+']).next()?;
    let parts = core.split('.').collect::<Vec<_>>();
    if parts.len() < 3 {
        return None;
    }
    let major = parts[0].parse::<u32>().ok()?;
    let minor = parts[1].parse::<u32>().ok()?;
    if major >= 26 {
        let patch = parts[2].parse::<u32>().ok()?;
        return Some(if patch == 0 {
            format!("{major}.{minor}")
        } else {
            format!("{major}.{minor}.{patch}")
        });
    }
    Some(if minor == 0 {
        format!("1.{major}")
    } else {
        format!("1.{major}.{minor}")
    })
}

/// Decode a `net.neoforged:forge` (1.20.1 fork) version into a Minecraft version.
pub fn legacy_game_version(version: &str) -> Option<&str> {
    let (game, loader) = version.split_once('-')?;
    if game.is_empty() || loader.is_empty() {
        return None;
    }
    Some(game)
}

/// Startup configuration for [`NeoForgeMetadata`].
#[derive(Debug, Clone)]
pub struct NeoForgeConfig {
    /// Maven repository base. Tests point it at a local server.
    pub maven_url: String,
    /// Freshness when the server sends no `Cache-Control`.
    pub cache_ttl: Duration,
    /// Start in offline mode (cache only).
    pub offline: bool,
    /// Shared HTTP configuration.
    pub http: HttpConfig,
}

impl Default for NeoForgeConfig {
    fn default() -> Self {
        Self {
            maven_url: DEFAULT_MAVEN_URL.to_owned(),
            cache_ttl: DEFAULT_CACHE_TTL,
            offline: false,
            http: HttpConfig::default(),
        }
    }
}

/// NeoForge metadata facade over the shared conditional-GET cache.
#[derive(Debug)]
pub struct NeoForgeMetadata {
    base: Url,
    fetcher: DocumentFetcher,
}

impl NeoForgeMetadata {
    /// Build the client.
    pub fn new(db: Database, config: NeoForgeConfig) -> Result<Self> {
        let base = api_base(&config.maven_url, DOCUMENT_CONFIG)?;
        let fetcher = DocumentFetcher::new(
            db,
            SOURCE_NAME,
            config.cache_ttl,
            config.http,
            config.offline,
        )?;
        Ok(Self { base, fetcher })
    }

    /// Maven base this client uses.
    pub fn base_url(&self) -> &Url {
        &self.base
    }

    /// Whether offline mode is on.
    pub fn offline(&self) -> bool {
        self.fetcher.offline()
    }

    /// Switch offline mode at runtime.
    pub fn set_offline(&self, offline: bool) {
        self.fetcher.set_offline(offline);
    }

    /// `net.neoforged:neoforge` maven metadata, cached.
    pub async fn neoforge_metadata(&self) -> Result<crate::forge::MavenMetadata> {
        let url = self.join(NEOFORGE_METADATA_PATH)?;
        self.fetcher
            .fetch_parsed(&url, crate::forge::MavenMetadata::parse)
            .await
    }

    /// `net.neoforged:forge` (1.20.1 fork) maven metadata, cached.
    pub async fn legacy_metadata(&self) -> Result<crate::forge::MavenMetadata> {
        let url = self.join(LEGACY_METADATA_PATH)?;
        self.fetcher
            .fetch_parsed(&url, crate::forge::MavenMetadata::parse)
            .await
    }

    /// Every Minecraft version NeoForge publishes for, newest first.
    ///
    /// The 1.20.1 fork is appended when the main list does not already contain it.
    pub async fn game_versions(&self) -> Result<Vec<String>> {
        let mut games = Vec::new();
        let mut seen = BTreeSet::new();
        for version in self.neoforge_metadata().await?.versions {
            if let Some(game) = neoforge_game_version(&version)
                && seen.insert(game.clone())
            {
                games.push(game);
            }
        }
        for version in self.legacy_metadata().await?.versions {
            if let Some(game) = legacy_game_version(&version)
                && seen.insert(game.to_owned())
            {
                games.push(game.to_owned());
            }
        }
        Ok(games)
    }

    /// Published versions for one Minecraft version, in provider order.
    ///
    /// Returned strings are exactly what [`Self::installer`] accepts: `1.20.1-47.1.106` for the
    /// legacy fork and `21.1.268` for the modern artifact.
    pub async fn versions_for_game(&self, game: &str) -> Result<Vec<String>> {
        validate_game_id(game)?;
        if game == "1.20.1" {
            let versions = self
                .legacy_metadata()
                .await?
                .versions
                .into_iter()
                .filter(|version| legacy_game_version(version) == Some(game))
                .collect();
            return Ok(versions);
        }
        let versions = self
            .neoforge_metadata()
            .await?
            .versions
            .into_iter()
            .filter(|version| neoforge_game_version(version).as_deref() == Some(game))
            .collect();
        Ok(versions)
    }

    /// Newest published version for one Minecraft version.
    pub async fn latest_for_game(&self, game: &str) -> Result<Option<String>> {
        Ok(self.versions_for_game(game).await?.into_iter().next())
    }

    /// Latest release across the modern artifact, from maven's `<release>`/`<latest>`.
    pub async fn latest(&self) -> Result<Option<String>> {
        let metadata = self.neoforge_metadata().await?;
        Ok(metadata.release.or(metadata.latest))
    }

    /// Maven descriptor for one NeoForge installer, including the sidecar SHA-1.
    ///
    /// `loader` is either the published version (`21.1.268`, `1.20.1-47.1.106`) or the bare
    /// 1.20.1 fork build (`47.1.106`). The game/loader pair is validated for compatibility before
    /// any URL is built.
    pub async fn installer(&self, game: &str, loader: &str) -> Result<InstallerArtifact> {
        let coordinate = NeoForgeCoordinate::for_pair(game, loader)?;
        let installer = coordinate.installer();
        let universal = coordinate.universal();
        let installer_url = installer.url(&self.base)?;
        let universal_url = universal.url(&self.base)?;
        let sidecar = installer.sidecar_url(&self.base, HashAlgorithm::Sha1)?;
        let installer_sha1 = self
            .fetcher
            .fetch_parsed(&sidecar, parse_sha1_sidecar)
            .await?;
        Ok(InstallerArtifact {
            game: coordinate.game.clone(),
            loader: coordinate.loader.clone(),
            maven_version: coordinate.version.clone(),
            coordinate: coordinate.artifact.clone(),
            installer,
            universal,
            installer_url,
            universal_url,
            installer_sha1,
            version_json_entry: VERSION_JSON_ENTRY,
        })
    }

    fn join(&self, relative: &str) -> Result<Url> {
        let mut base = self.base.clone();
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
}

fn is_legacy_loader(loader: &str) -> bool {
    if !loader.chars().all(|ch| ch.is_ascii_digit() || ch == '.') {
        return false;
    }
    let mut parts = loader.split('.');
    parts.next() == Some("47") && parts.next().is_some_and(|part| !part.is_empty())
}

fn validate_game_id(game: &str) -> Result<()> {
    if game.trim().is_empty()
        || game.contains('/')
        || game.contains('\\')
        || game.chars().any(char::is_control)
    {
        return Err(schema(DOCUMENT_CONFIG, format!("invalid game id `{game}`")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_the_1x_scheme() {
        assert_eq!(neoforge_game_version("21.1.268").as_deref(), Some("1.21.1"));
        assert_eq!(neoforge_game_version("21.0.9").as_deref(), Some("1.21"));
        assert_eq!(neoforge_game_version("20.4.237").as_deref(), Some("1.20.4"));
        assert_eq!(
            neoforge_game_version("20.2.88-beta").as_deref(),
            Some("1.20.2")
        );
    }

    #[test]
    fn decodes_the_26x_scheme() {
        assert_eq!(neoforge_game_version("26.3.0.119").as_deref(), Some("26.3"));
        assert_eq!(
            neoforge_game_version("26.1.0.0-alpha.2+snapshot-1").as_deref(),
            Some("26.1")
        );
        assert_eq!(
            neoforge_game_version("26.1.2.64").as_deref(),
            Some("26.1.2")
        );
    }

    #[test]
    fn legacy_versions_use_the_forge_prefix() {
        assert_eq!(legacy_game_version("1.20.1-47.1.106"), Some("1.20.1"));
        assert_eq!(legacy_game_version("47.1.106"), None);
    }

    #[test]
    fn coordinates_handle_both_eras() {
        let modern = NeoForgeCoordinate::for_pair("1.21.1", "21.1.268").expect("modern coordinate");
        assert_eq!(modern.flavor, NeoForgeFlavor::NeoForge);
        assert_eq!(modern.version, "21.1.268");
        assert_eq!(modern.loader, "21.1.268");

        let legacy = NeoForgeCoordinate::for_pair("1.20.1", "47.1.106").expect("legacy coordinate");
        assert_eq!(legacy.flavor, NeoForgeFlavor::LegacyForge);
        assert_eq!(legacy.version, "1.20.1-47.1.106");
        assert_eq!(legacy.loader, "47.1.106");

        let full = NeoForgeCoordinate::for_pair("1.20.1", "1.20.1-47.1.106")
            .expect("full legacy coordinate");
        assert_eq!(full.version, "1.20.1-47.1.106");
    }

    #[test]
    fn coordinates_reject_a_cross_era_pair() {
        assert!(NeoForgeCoordinate::for_pair("1.21.1", "1.20.1-47.1.106").is_err());
        assert!(NeoForgeCoordinate::for_pair("1.21.1", "21.1.268").is_ok());
        assert!(NeoForgeCoordinate::for_pair("1.21.1", "20.4.237").is_err());
        assert!(NeoForgeCoordinate::for_pair("1.20.1", "21.1.268").is_err());
    }
}
