//! Fabric loader metadata (meta v2).
//!
//! `https://meta.fabricmc.net/v2` exposes game versions, loader versions, installer versions and
//! a launcher profile per game/loader pair. Profile libraries normally carry MD5, SHA-1,
//! SHA-256, SHA-512 and a size, but Fabric's own `fabric-loader` (and sometimes `intermediary`)
//! entries carry only a name and a Maven base URL. Those are flagged by
//! [`crate::loader::ProfileLibrary::needs_sidecar_verification`] and resolved through their Maven `.sha1`
//! sidecar by the installer; this crate never downloads or runs `fabric-installer.jar`.
//!
//! Ordering is the provider's: every list is newest first. Fabric publishes an explicit `stable`
//! flag for game, loader and installer entries, so [`crate::loader::LoaderChannel`] never has to guess.

use std::time::Duration;

use launcher_db::Database;
use url::Url;

use crate::error::{MetadataError, Result};
use crate::fetch::{DocumentFetcher, api_base, endpoint};
use crate::http::HttpConfig;
use crate::loader::{
    LoaderGameVersion, LoaderInstaller, LoaderMetadata, LoaderProfile, LoaderVersion,
    select_latest, select_latest_stable,
};

/// Cache source family for Fabric metadata.
pub const SOURCE_NAME: &str = "fabric";

/// Default API root.
pub const DEFAULT_BASE_URL: &str = "https://meta.fabricmc.net";

/// Prefix both of Fabric's profile ids start with.
pub const PROFILE_PREFIX: &str = "fabric-loader-";

/// Document name used for configuration errors.
const DOCUMENT_CONFIG: &str = "fabric config";

/// Default freshness when the server sends no `Cache-Control`. Fabric refreshes meta every five
/// minutes and normally answers with `max-age=1800`.
const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(1800);

/// Startup configuration for [`FabricMetadata`].
#[derive(Debug, Clone)]
pub struct FabricConfig {
    /// API root. Tests point this at a local server; production leaves the default.
    pub base_url: String,
    /// Freshness when the server sends no `Cache-Control`.
    pub cache_ttl: Duration,
    /// Start in offline mode (cache only, never the network).
    pub offline: bool,
    /// Shared HTTP configuration.
    pub http: HttpConfig,
}

impl Default for FabricConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_owned(),
            cache_ttl: DEFAULT_CACHE_TTL,
            offline: false,
            http: HttpConfig::default(),
        }
    }
}

/// Fabric metadata facade.
#[derive(Debug)]
pub struct FabricMetadata {
    base: Url,
    fetcher: DocumentFetcher,
}

impl FabricMetadata {
    /// Build the client. The database is cheap to clone and is shared with the rest of the app.
    pub fn new(db: Database, config: FabricConfig) -> Result<Self> {
        let base = api_base(&config.base_url, DOCUMENT_CONFIG)?;
        let fetcher = DocumentFetcher::new(
            db,
            SOURCE_NAME,
            config.cache_ttl,
            config.http,
            config.offline,
        )?;
        Ok(Self { base, fetcher })
    }

    /// API root this client uses.
    pub fn base_url(&self) -> &Url {
        &self.base
    }

    /// Whether offline mode is on.
    pub fn offline(&self) -> bool {
        self.fetcher.offline()
    }

    /// Switch offline mode at runtime. Offline reads only the cache; a miss is an error.
    pub fn set_offline(&self, offline: bool) {
        self.fetcher.set_offline(offline);
    }

    /// Supported Minecraft versions, newest first.
    pub async fn game_versions(&self) -> Result<Vec<LoaderGameVersion>> {
        let url = endpoint(&self.base, &["v2", "versions", "game"], DOCUMENT_CONFIG)?;
        self.fetcher
            .fetch_parsed(&url, LoaderGameVersion::parse_list)
            .await
    }

    /// Loader releases, newest first.
    pub async fn loader_versions(&self) -> Result<Vec<LoaderVersion>> {
        let url = endpoint(&self.base, &["v2", "versions", "loader"], DOCUMENT_CONFIG)?;
        self.fetcher
            .fetch_parsed(&url, LoaderVersion::parse_list)
            .await
    }

    /// Installer releases, newest first.
    pub async fn installer_versions(&self) -> Result<Vec<LoaderInstaller>> {
        let url = endpoint(
            &self.base,
            &["v2", "versions", "installer"],
            DOCUMENT_CONFIG,
        )?;
        self.fetcher
            .fetch_parsed(&url, LoaderInstaller::parse_list)
            .await
    }

    /// Newest loader release, which is the first list entry.
    pub async fn latest_loader(&self) -> Result<Option<LoaderVersion>> {
        let versions = self.loader_versions().await?;
        Ok(select_latest(&versions).cloned())
    }

    /// Newest loader release Fabric explicitly marked stable.
    pub async fn latest_stable_loader(&self) -> Result<Option<LoaderVersion>> {
        let versions = self.loader_versions().await?;
        Ok(select_latest_stable(&versions).cloned())
    }

    /// Loader profile for one game/loader pair.
    ///
    /// The game id is checked against `/v2/versions/game` first, so an unknown game is a typed
    /// [`MetadataError::UnknownGameVersion`] instead of a bare 404. An unknown loader version
    /// still ends as [`MetadataError::NotFound`] because Fabric has no cheap per-game loader
    /// lookup that would not download the whole compatibility table.
    pub async fn profile(&self, game: &str, loader_version: &str) -> Result<LoaderProfile> {
        let known = self.game_versions().await?;
        if !known.iter().any(|entry| entry.version == game) {
            return Err(MetadataError::UnknownGameVersion {
                loader: "fabric",
                game: game.to_owned(),
            });
        }
        let url = endpoint(
            &self.base,
            &[
                "v2",
                "versions",
                "loader",
                game,
                loader_version,
                "profile",
                "json",
            ],
            DOCUMENT_CONFIG,
        )?;
        let profile = self
            .fetcher
            .fetch_parsed(&url, LoaderProfile::parse)
            .await?;
        profile.validate_for(PROFILE_PREFIX, game, loader_version)?;
        Ok(profile)
    }
}

#[async_trait::async_trait]
impl LoaderMetadata for FabricMetadata {
    async fn game_versions(&self) -> Result<Vec<LoaderGameVersion>> {
        FabricMetadata::game_versions(self).await
    }

    async fn loader_versions(&self) -> Result<Vec<LoaderVersion>> {
        FabricMetadata::loader_versions(self).await
    }

    async fn profile(&self, game: &str, loader_version: &str) -> Result<LoaderProfile> {
        FabricMetadata::profile(self, game, loader_version).await
    }

    async fn installer_versions(&self) -> Result<Vec<LoaderInstaller>> {
        FabricMetadata::installer_versions(self).await
    }
}
