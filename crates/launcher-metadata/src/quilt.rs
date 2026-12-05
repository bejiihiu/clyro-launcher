//! Quilt loader metadata (meta v3).
//!
//! `https://meta.quiltmc.org/v3` exposes game versions, loader versions, installer versions and a
//! launcher profile per game/loader pair. Two asymmetries with Fabric matter:
//!
//! - Loader entries have **no `stable` flag**. [`crate::loader::LoaderChannel::Unknown`] models that honestly;
//!   [`QuiltMetadata::latest_stable_loader`] therefore returns `None` instead of guessing.
//! - Profile libraries carry **only `name` + `url`**. There are no hashes and no size to check.
//!   [`crate::loader::ProfileLibrary::needs_sidecar_verification`] is true for every live entry, and the Maven
//!   `.sha1` sidecar URL is derivable from the coordinate + base URL
//!   ([`crate::loader::ProfileLibrary::sidecar_url`]). The installer must verify against that sidecar, compute
//!   its own SHA-256 and record that digest; this crate never invents hashes.
//!
//! Quilt sends `Cache-Control: no-store` plus an ETag, so the default TTL is zero: every read
//! revalidates conditionally, but the body stays in the cache for offline fallback.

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

/// Cache source family for Quilt metadata.
pub const SOURCE_NAME: &str = "quilt";

/// Default API root.
pub const DEFAULT_BASE_URL: &str = "https://meta.quiltmc.org";

/// Prefix both of Quilt's profile ids start with.
pub const PROFILE_PREFIX: &str = "quilt-loader-";

/// Document name used for configuration errors.
const DOCUMENT_CONFIG: &str = "quilt config";

/// Default freshness. Quilt answers `no-store`, meaning "revalidate every time"; the cached body
/// is still kept for offline reads.
const DEFAULT_CACHE_TTL: Duration = Duration::ZERO;

/// Startup configuration for [`QuiltMetadata`].
#[derive(Debug, Clone)]
pub struct QuiltConfig {
    /// API root. Tests point this at a local server; production leaves the default.
    pub base_url: String,
    /// Freshness when the server sends no `Cache-Control`.
    pub cache_ttl: Duration,
    /// Start in offline mode (cache only, never the network).
    pub offline: bool,
    /// Shared HTTP configuration.
    pub http: HttpConfig,
}

impl Default for QuiltConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_owned(),
            cache_ttl: DEFAULT_CACHE_TTL,
            offline: false,
            http: HttpConfig::default(),
        }
    }
}

/// Quilt metadata facade.
#[derive(Debug)]
pub struct QuiltMetadata {
    base: Url,
    fetcher: DocumentFetcher,
}

impl QuiltMetadata {
    /// Build the client. The database is cheap to clone and is shared with the rest of the app.
    pub fn new(db: Database, config: QuiltConfig) -> Result<Self> {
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
        let url = endpoint(&self.base, &["v3", "versions", "game"], DOCUMENT_CONFIG)?;
        self.fetcher
            .fetch_parsed(&url, LoaderGameVersion::parse_list)
            .await
    }

    /// Loader releases, newest first.
    ///
    /// The v3 document has no `stable` field, so every entry has [`crate::loader::LoaderChannel::Unknown`]. If
    /// Quilt ever adds the field, the wire model picks it up automatically.
    pub async fn loader_versions(&self) -> Result<Vec<LoaderVersion>> {
        let url = endpoint(&self.base, &["v3", "versions", "loader"], DOCUMENT_CONFIG)?;
        self.fetcher
            .fetch_parsed(&url, LoaderVersion::parse_list)
            .await
    }

    /// Installer releases, newest first.
    pub async fn installer_versions(&self) -> Result<Vec<LoaderInstaller>> {
        let url = endpoint(
            &self.base,
            &["v3", "versions", "installer"],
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

    /// Newest loader release Quilt marked stable.
    ///
    /// Always `None` today: Quilt's v3 loader entries carry no stability flag. Use
    /// [`Self::latest_loader`] and show the channel as unknown, or let the user pick.
    pub async fn latest_stable_loader(&self) -> Result<Option<LoaderVersion>> {
        let versions = self.loader_versions().await?;
        Ok(select_latest_stable(&versions).cloned())
    }

    /// Loader profile for one game/loader pair.
    ///
    /// The game id is checked against `/v3/versions/game` first, so an unknown game is a typed
    /// [`MetadataError::UnknownGameVersion`] instead of a bare 404. Every returned library is
    /// hashless in today's API; see [`crate::loader::ProfileLibrary::sidecar_url`] for verification.
    pub async fn profile(&self, game: &str, loader_version: &str) -> Result<LoaderProfile> {
        let known = self.game_versions().await?;
        if !known.iter().any(|entry| entry.version == game) {
            return Err(MetadataError::UnknownGameVersion {
                loader: "quilt",
                game: game.to_owned(),
            });
        }
        let url = endpoint(
            &self.base,
            &[
                "v3",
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
impl LoaderMetadata for QuiltMetadata {
    async fn game_versions(&self) -> Result<Vec<LoaderGameVersion>> {
        QuiltMetadata::game_versions(self).await
    }

    async fn loader_versions(&self) -> Result<Vec<LoaderVersion>> {
        QuiltMetadata::loader_versions(self).await
    }

    async fn profile(&self, game: &str, loader_version: &str) -> Result<LoaderProfile> {
        QuiltMetadata::profile(self, game, loader_version).await
    }

    async fn installer_versions(&self) -> Result<Vec<LoaderInstaller>> {
        QuiltMetadata::installer_versions(self).await
    }
}
