//! Launcher configuration.
//!
//! The configuration is one JSON document. It names the data root, points at the
//! per-category storage roots, and carries the network/runtime policy the facade
//! applies when it opens the lower services. Nothing here is secret: OAuth tokens live
//! in the credential store, and the Microsoft client id is a public application id.

use std::path::{Path, PathBuf};

use launcher_download::{MAX_GLOBAL_CONCURRENCY, MAX_REQUESTS_PER_SECOND};
use launcher_storage::StorageConfig;
use serde::{Deserialize, Serialize};

use crate::error::{ApiError, ApiErrorCode};

/// File name used when the configuration lives inside the data root.
pub const CONFIG_FILE: &str = "launcher.json";

/// Default User-Agent. Metadata hosts ask for an identifying agent.
pub const DEFAULT_USER_AGENT: &str = concat!(
    "ClyroLauncher/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/bejiihiu/clyro-launcher)"
);

/// Concurrency limits shared by downloads and metadata fetches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConcurrencyConfig {
    /// Transfers running at once across all hosts.
    pub global: usize,
    /// Transfers running at once per host.
    pub per_host: usize,
    /// Optional request-start rate limit per host, in requests per second.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests_per_second: Option<u32>,
}

impl Default for ConcurrencyConfig {
    fn default() -> Self {
        Self {
            global: 4,
            per_host: 2,
            requests_per_second: None,
        }
    }
}

/// Network policy.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkConfig {
    /// Concurrency knobs.
    pub concurrency: ConcurrencyConfig,
    /// TCP/TLS connect timeout.
    pub connect_timeout_ms: u64,
    /// Whole-request (metadata) or per-read (download) timeout.
    pub request_timeout_ms: u64,
    /// Maximum redirects followed by a metadata request.
    pub max_redirects: usize,
    /// Allow plain HTTP to loopback hosts for pack/direct URLs. Off in production;
    /// tests and local mirrors set it on explicitly.
    #[serde(default)]
    pub allow_loopback_http: bool,
    /// Proxy URL forwarded to every HTTP client (downloads, metadata, runtime,
    /// modpack providers, hosting APIs and artifact stores). Accepted schemes are
    /// `http`, `https`, `socks5` and `socks5h`; userinfo is allowed for proxy auth
    /// and never printed. Persisted changes apply on the next open; only the
    /// download limits are live.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
    /// Cache-only mode. Network commands fail with `offline`.
    pub offline: bool,
}

impl std::fmt::Debug for NetworkConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never render the raw proxy string: it can carry `user:password@`.
        // `redact_proxy` keeps only scheme://host:port (or "<invalid proxy>").
        formatter
            .debug_struct("NetworkConfig")
            .field("concurrency", &self.concurrency)
            .field("connect_timeout_ms", &self.connect_timeout_ms)
            .field("request_timeout_ms", &self.request_timeout_ms)
            .field("max_redirects", &self.max_redirects)
            .field("allow_loopback_http", &self.allow_loopback_http)
            .field(
                "proxy",
                &self.proxy.as_deref().map(launcher_download::redact_proxy),
            )
            .field("offline", &self.offline)
            .finish()
    }
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            concurrency: ConcurrencyConfig::default(),
            connect_timeout_ms: 10_000,
            request_timeout_ms: 60_000,
            max_redirects: 5,
            allow_loopback_http: false,
            proxy: None,
            offline: false,
        }
    }
}

impl NetworkConfig {
    /// Validate every knob before a live service sees it.
    ///
    /// This is the single validation path shared by [`LauncherConfig::validate`]
    /// and [`crate::Launcher::update_network_settings`], so an edit can never be
    /// half-applied: an invalid proxy, timeout or concurrency value is rejected
    /// here first.
    pub fn validate(&self) -> Result<(), ApiError> {
        let global = self.concurrency.global;
        if global == 0 || global > MAX_GLOBAL_CONCURRENCY {
            return Err(ApiError::config(format!(
                "global concurrency must be between 1 and {MAX_GLOBAL_CONCURRENCY}"
            )));
        }
        if self.concurrency.per_host == 0 || self.concurrency.per_host > global {
            return Err(ApiError::config(
                "per-host concurrency must be between 1 and the global concurrency",
            ));
        }
        if let Some(rate) = self.concurrency.requests_per_second
            && (rate == 0 || rate > MAX_REQUESTS_PER_SECOND)
        {
            return Err(ApiError::config(format!(
                "requests per second must be between 1 and {MAX_REQUESTS_PER_SECOND}"
            )));
        }
        if !(1..=600_000).contains(&self.connect_timeout_ms) {
            return Err(ApiError::config(
                "connect timeout must be between 1 ms and 10 minutes",
            ));
        }
        if !(1..=3_600_000).contains(&self.request_timeout_ms) {
            return Err(ApiError::config(
                "request timeout must be between 1 ms and 1 hour",
            ));
        }
        if self.max_redirects > 20 {
            return Err(ApiError::config("redirect budget must not exceed 20"));
        }
        if let Some(proxy) = &self.proxy {
            validate_proxy(proxy)?;
        }
        Ok(())
    }
}

/// One network knob named in a [`NetworkUpdate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum NetworkSetting {
    /// Global/per-host transfer concurrency.
    Concurrency,
    /// Per-host request-start rate.
    RequestsPerSecond,
    /// Proxy endpoint.
    Proxy,
    /// TCP/TLS connect timeout.
    ConnectTimeout,
    /// Whole-request / per-read timeout.
    RequestTimeout,
    /// Redirect budget.
    MaxRedirects,
    /// Plain HTTP to loopback.
    AllowLoopbackHttp,
    /// Offline mode.
    Offline,
}

impl NetworkSetting {
    /// Human label for toasts and settings rows.
    pub fn label(self) -> &'static str {
        match self {
            Self::Concurrency => "concurrency",
            Self::RequestsPerSecond => "request rate",
            Self::Proxy => "proxy",
            Self::ConnectTimeout => "connect timeout",
            Self::RequestTimeout => "request timeout",
            Self::MaxRedirects => "redirect budget",
            Self::AllowLoopbackHttp => "loopback HTTP",
            Self::Offline => "offline mode",
        }
    }
}

/// What a [`crate::Launcher::update_network_settings`] call changed.
///
/// `live` settings were pushed into the running download scheduler. Everything
/// in `restart_required` is persisted to `launcher.json` but only takes effect
/// when the facade is opened again, because the HTTP clients and metadata
/// providers captured their configuration during `Launcher::open`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkUpdate {
    /// Settings applied to the running process.
    pub live: Vec<NetworkSetting>,
    /// Settings saved for the next start.
    pub restart_required: Vec<NetworkSetting>,
}

/// Read-only network snapshot.
///
/// Concurrency and rate are the values the running scheduler is using. Proxy,
/// timeouts, redirects and offline mode are the persisted values, i.e. what the
/// next `Launcher::open` will use. `proxy` is always redacted to
/// `scheme://host:port`; credentials never cross this boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkSettings {
    /// Live global concurrency.
    pub global_concurrency: usize,
    /// Live per-host concurrency.
    pub per_host_concurrency: usize,
    /// Live per-host request rate, when configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests_per_second: Option<u32>,
    /// Persisted proxy, redacted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
    /// Persisted connect timeout.
    pub connect_timeout_ms: u64,
    /// Persisted request timeout.
    pub request_timeout_ms: u64,
    /// Persisted redirect budget.
    pub max_redirects: usize,
    /// Persisted loopback-HTTP allowance.
    pub allow_loopback_http: bool,
    /// Persisted offline flag.
    pub offline: bool,
}

/// Java selection preference used when an instance does not pin a runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JavaConfig {
    /// Prefer a system JVM over a managed one.
    pub prefer_system: bool,
    /// Java major used when metadata does not say otherwise.
    pub default_major: u16,
    /// Optional absolute executable the user picked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_executable: Option<PathBuf>,
    /// Run system discovery once at startup.
    pub discover_on_startup: bool,
}

impl Default for JavaConfig {
    fn default() -> Self {
        Self {
            prefer_system: false,
            default_major: 21,
            custom_executable: None,
            discover_on_startup: true,
        }
    }
}

/// Upstream service endpoints.
///
/// Production uses the public defaults. Tests and mirrors point these at a local server,
/// which is why they are part of the persisted configuration instead of constants deep
/// inside the metadata clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServicesConfig {
    /// Mojang version manifest v2.
    pub mojang_manifest_url: String,
    /// Fabric meta root.
    pub fabric_base_url: String,
    /// Quilt meta root.
    pub quilt_base_url: String,
    /// Forge Maven root.
    pub forge_maven_url: String,
    /// Forge promotions document.
    pub forge_promotions_url: String,
    /// NeoForge Maven root.
    pub neoforge_maven_url: String,
    /// Mojang Java runtime index.
    pub mojang_java_index_url: String,
    /// Adoptium v3 base.
    pub adoptium_base_url: String,
    /// Optional base that serves Minecraft asset objects as `<base>/<2>/<hash>`.
    ///
    /// `None` uses Mojang's public resources host. Tests and mirrors point this at a
    /// local origin so the install engine fetches asset objects from the same place as
    /// the version metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_resources_base: Option<String>,
}

impl Default for ServicesConfig {
    fn default() -> Self {
        Self {
            mojang_manifest_url: launcher_metadata::DEFAULT_MANIFEST_URL.to_owned(),
            fabric_base_url: "https://meta.fabricmc.net".to_owned(),
            quilt_base_url: "https://meta.quiltmc.org".to_owned(),
            forge_maven_url: "https://maven.minecraftforge.net".to_owned(),
            forge_promotions_url:
                "https://files.minecraftforge.net/net/minecraftforge/forge/promotions_slim.json"
                    .to_owned(),
            neoforge_maven_url: "https://maven.neoforged.net/releases".to_owned(),
            mojang_java_index_url: launcher_runtime::DEFAULT_MOJANG_RUNTIME_INDEX.to_owned(),
            adoptium_base_url: launcher_runtime::DEFAULT_ADOPTIUM_BASE.to_owned(),
            asset_resources_base: None,
        }
    }
}

/// Modpack provider and repository endpoints.
///
/// The modpack stack talks to Modrinth, CurseForge, the hosting APIs and named
/// artifact stores. Production uses the public defaults; a test or a mirror points
/// these at a local server. CurseForge, GitHub and GitLab keys are **not** here:
/// they live in the OS credential store and are read on demand.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ModpackConfig {
    /// Modrinth v2 API root.
    pub modrinth_base_url: String,
    /// CurseForge v1 API root.
    pub curseforge_base_url: String,
    /// GitHub REST API root.
    pub github_api_base: String,
    /// Host that accepts GitHub release-asset uploads.
    pub github_upload_base: String,
    /// GitLab v4 API root.
    pub gitlab_api_base: String,
    /// Named S3/HTTP/local content stores used by `artifact_store` sources.
    pub artifact_stores: provider_artifact_store::ArtifactStoreConfig,
}

impl Default for ModpackConfig {
    fn default() -> Self {
        Self {
            modrinth_base_url: "https://api.modrinth.com/v2".to_owned(),
            curseforge_base_url: "https://api.curseforge.com/v1".to_owned(),
            github_api_base: "https://api.github.com/".to_owned(),
            github_upload_base: "https://uploads.github.com/".to_owned(),
            gitlab_api_base: "https://gitlab.com/api/v4/".to_owned(),
            artifact_stores: provider_artifact_store::ArtifactStoreConfig::default(),
        }
    }
}

impl ModpackConfig {
    fn validate(&self) -> Result<(), ApiError> {
        for (name, value) in [
            ("modrinth", &self.modrinth_base_url),
            ("curseforge", &self.curseforge_base_url),
            ("github api", &self.github_api_base),
            ("github upload", &self.github_upload_base),
            ("gitlab api", &self.gitlab_api_base),
        ] {
            validate_http_url(name, value)?;
        }
        self.artifact_stores
            .validate()
            .map_err(|error| ApiError::config(format!("artifact stores: {error}")))?;
        Ok(())
    }
}

/// Everything [`crate::Launcher::open`] needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LauncherConfig {
    /// Large machine-local data root. `None` resolves to the OS local data directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_root: Option<PathBuf>,
    /// Explicit storage root set. `None` uses `StorageConfig::default_layout`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<StorageConfig>,
    /// Network knobs.
    pub network: NetworkConfig,
    /// Java preference.
    pub java: JavaConfig,
    /// Upstream service endpoints.
    pub services: ServicesConfig,
    /// Modpack providers, hosting APIs and artifact stores.
    pub modpack: ModpackConfig,
    /// Microsoft OAuth client id. Without it only offline accounts are available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// User-Agent sent by every HTTP client.
    pub user_agent: String,
    /// `RUST_LOG`-style filter for the launcher log.
    pub log_filter: String,
    /// Write the launcher log under `<data root>/logs`.
    pub file_logging: bool,
}

impl Default for LauncherConfig {
    fn default() -> Self {
        Self {
            data_root: None,
            storage: None,
            network: NetworkConfig::default(),
            java: JavaConfig::default(),
            services: ServicesConfig::default(),
            modpack: ModpackConfig::default(),
            client_id: None,
            user_agent: DEFAULT_USER_AGENT.to_owned(),
            log_filter: "info".to_owned(),
            file_logging: true,
        }
    }
}

impl LauncherConfig {
    /// Configuration path inside a data root.
    pub fn path_in(data_root: impl AsRef<Path>) -> PathBuf {
        data_root.as_ref().join(CONFIG_FILE)
    }

    /// Resolve the data root, creating nothing yet.
    pub fn resolved_data_root(&self) -> Result<PathBuf, ApiError> {
        let root = match &self.data_root {
            Some(root) => root.clone(),
            None => launcher_utils::default_data_root()
                .map_err(|error| ApiError::new(ApiErrorCode::ConfigIo, error.to_string()))?,
        };
        if root.as_os_str().is_empty() {
            return Err(ApiError::config("data root is empty"));
        }
        if root.is_absolute() {
            Ok(root)
        } else {
            std::path::absolute(&root)
                .map_err(|error| ApiError::new(ApiErrorCode::ConfigIo, error.to_string()))
        }
    }

    /// The storage configuration that will be written to `storage.json`.
    pub fn effective_storage(&self, data_root: &Path) -> Result<StorageConfig, ApiError> {
        match &self.storage {
            Some(config) => {
                config.validate()?;
                Ok(config.clone())
            }
            None => Ok(StorageConfig::default_layout(data_root)?),
        }
    }

    /// Check every field before anything is opened.
    pub fn validate(&self) -> Result<(), ApiError> {
        if let Some(client_id) = &self.client_id {
            let trimmed = client_id.trim();
            if trimmed.is_empty()
                || trimmed != client_id
                || client_id.chars().count() > 128
                || client_id.chars().any(char::is_control)
            {
                return Err(ApiError::config(
                    "client id must be 1 to 128 printable characters without surrounding whitespace",
                ));
            }
        }

        let agent = self.user_agent.trim();
        if agent.is_empty() || agent != self.user_agent || agent.chars().count() > 256 {
            return Err(ApiError::config(
                "user agent must be 1 to 256 characters without surrounding whitespace",
            ));
        }
        if agent.chars().any(char::is_control) {
            return Err(ApiError::config("user agent contains a control character"));
        }

        self.network.validate()?;

        if self.java.default_major == 0 || self.java.default_major > 255 {
            return Err(ApiError::config(
                "default Java major must be between 1 and 255",
            ));
        }
        if let Some(path) = &self.java.custom_executable
            && (!path.is_absolute() || path.as_os_str().is_empty())
        {
            return Err(ApiError::config(
                "custom Java executable must be an absolute path",
            ));
        }

        self.services.validate()?;
        self.modpack.validate()?;
        if let Some(storage) = &self.storage {
            storage.validate()?;
        }

        if self.log_filter.trim().is_empty() {
            return Err(ApiError::config("log filter must not be empty"));
        }
        Ok(())
    }

    /// Read a configuration document.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, ApiError> {
        let path = path.as_ref();
        let bytes = std::fs::read(path).map_err(|error| {
            ApiError::new(
                ApiErrorCode::ConfigIo,
                format!("read {}: {error}", path.display()),
            )
        })?;
        let config: Self = serde_json::from_slice(&bytes)
            .map_err(|error| ApiError::new(ApiErrorCode::ConfigInvalid, error.to_string()))?;
        config.validate()?;
        Ok(config)
    }

    /// Read a configuration document, or return the defaults when it does not exist.
    pub fn load_or_default(path: impl AsRef<Path>) -> Result<Self, ApiError> {
        let path = path.as_ref();
        if path.exists() {
            Self::load(path)
        } else {
            Ok(Self::default())
        }
    }

    /// Write the configuration atomically.
    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), ApiError> {
        self.validate()?;
        let path = path.as_ref();
        let mut bytes = serde_json::to_vec_pretty(self)?;
        bytes.push(b'\n');
        launcher_utils::atomic_write(path, &bytes)?;
        Ok(())
    }
}

impl ServicesConfig {
    fn validate(&self) -> Result<(), ApiError> {
        for (name, value) in [
            ("mojang manifest", &self.mojang_manifest_url),
            ("fabric", &self.fabric_base_url),
            ("quilt", &self.quilt_base_url),
            ("forge maven", &self.forge_maven_url),
            ("forge promotions", &self.forge_promotions_url),
            ("neoforge maven", &self.neoforge_maven_url),
            ("mojang java index", &self.mojang_java_index_url),
            ("adoptium", &self.adoptium_base_url),
        ] {
            validate_http_url(name, value)?;
        }
        if let Some(base) = &self.asset_resources_base {
            validate_http_url("asset resources", base)?;
        }
        Ok(())
    }
}

fn validate_http_url(field: &str, value: &str) -> Result<(), ApiError> {
    let trimmed = value.trim();
    if trimmed != value {
        return Err(ApiError::config(format!(
            "{field} URL must not have surrounding whitespace"
        )));
    }
    let lower = value.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Err(ApiError::config(format!(
            "{field} URL must be http or https"
        )));
    }
    if value.chars().any(|character| {
        character.is_control() || character.is_whitespace() || matches!(character, '"' | '<' | '>')
    }) {
        return Err(ApiError::config(format!(
            "{field} URL contains an invalid character"
        )));
    }
    Ok(())
}

fn validate_proxy(value: &str) -> Result<(), ApiError> {
    if value.trim() != value {
        return Err(ApiError::config(
            "proxy URL must not have surrounding whitespace",
        ));
    }
    // One validator for the whole workspace: http, https, socks5 and socks5h
    // (remote DNS). Proxy userinfo is allowed for authentication and is never
    // printed back.
    launcher_download::validate_proxy_url(value)
        .map(|_| ())
        .map_err(|error| ApiError::config(format!("proxy URL: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_valid() {
        LauncherConfig::default().validate().expect("default");
    }

    #[test]
    fn config_round_trips_through_json() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = LauncherConfig {
            data_root: Some(dir.path().to_path_buf()),
            ..LauncherConfig::default()
        };
        config.network.proxy = Some("http://127.0.0.1:8080".to_owned());
        config.client_id = Some("00000000-0000-0000-0000-000000000000".to_owned());
        let path = LauncherConfig::path_in(dir.path());
        config.save(&path).expect("save");
        let loaded = LauncherConfig::load(&path).expect("load");
        assert_eq!(loaded, config);
    }

    #[test]
    fn invalid_limits_are_rejected() {
        let mut config = LauncherConfig::default();
        config.network.concurrency.global = 0;
        assert!(config.validate().is_err());

        let mut config = LauncherConfig::default();
        config.network.connect_timeout_ms = 0;
        assert!(config.validate().is_err());

        let mut config = LauncherConfig::default();
        config.services.fabric_base_url = "ftp://example.invalid".to_owned();
        assert!(config.validate().is_err());

        let mut config = LauncherConfig::default();
        config.services.asset_resources_base = Some("file:///tmp/assets".to_owned());
        assert!(config.validate().is_err());
    }

    #[test]
    fn proxy_accepts_every_supported_scheme() {
        for proxy in [
            "http://127.0.0.1:8080",
            "https://proxy.example:8443",
            "socks5://127.0.0.1:1080",
            "socks5h://127.0.0.1:1080",
            "socks5h://user:secret@127.0.0.1:1080",
        ] {
            let mut config = LauncherConfig::default();
            config.network.proxy = Some(proxy.to_owned());
            config
                .validate()
                .unwrap_or_else(|error| panic!("{proxy} should be accepted: {}", error.message));
        }
    }

    #[test]
    fn proxy_rejects_bad_schemes_and_shapes() {
        for proxy in [
            "ftp://proxy.example",
            "http://",
            "http://proxy.example/a?b=1",
        ] {
            let mut config = LauncherConfig::default();
            config.network.proxy = Some(proxy.to_owned());
            assert!(config.validate().is_err(), "{proxy} should be rejected");
        }

        let mut config = LauncherConfig::default();
        config.network.proxy = Some(" http://proxy.example ".to_owned());
        assert!(config.validate().is_err());
    }

    #[test]
    fn debug_hides_proxy_credentials_for_a_parseable_proxy() {
        let username = "proxy-user-9";
        let password = "p@ss-w0rd-9";
        let mut config = LauncherConfig::default();
        config.network.proxy = Some(format!("socks5h://{username}:{password}@127.0.0.1:1080"));

        let rendered = format!("{config:?}");
        assert!(rendered.contains("proxy"), "{rendered}");
        assert!(
            rendered.contains("socks5h://127.0.0.1:1080"),
            "redacted endpoint missing: {rendered}"
        );
        assert!(!rendered.contains(username), "username leaked: {rendered}");
        assert!(!rendered.contains(password), "password leaked: {rendered}");
        assert!(!rendered.contains('@'), "userinfo leaked: {rendered}");

        let rendered = format!("{:?}", config.network);
        assert!(!rendered.contains(username), "username leaked: {rendered}");
        assert!(!rendered.contains(password), "password leaked: {rendered}");
        assert!(
            rendered.contains("socks5h://127.0.0.1:1080"),
            "redacted endpoint missing: {rendered}"
        );
    }

    #[test]
    fn debug_hides_credentials_for_a_malformed_proxy() {
        let username = "proxy-user-9";
        let password = "p@ss-w0rd-9";
        // An unclosed IPv6 bracket makes Url::parse fail, so redaction must fall
        // back to "<invalid proxy>" instead of echoing the raw string.
        let mut config = LauncherConfig::default();
        config.network.proxy = Some(format!("http://{username}:{password}@[::1"));

        let rendered = format!("{config:?}");
        assert!(!rendered.contains(username), "username leaked: {rendered}");
        assert!(!rendered.contains(password), "password leaked: {rendered}");
        assert!(!rendered.contains('@'), "userinfo leaked: {rendered}");
        assert!(rendered.contains("<invalid proxy>"), "{rendered}");

        let rendered = format!("{:?}", config.network);
        assert!(!rendered.contains(username), "username leaked: {rendered}");
        assert!(!rendered.contains(password), "password leaked: {rendered}");
        assert!(rendered.contains("<invalid proxy>"), "{rendered}");
    }
}
