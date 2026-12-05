//! Modpack surface: catalog, import/install, export, update, publish and trust.
//!
//! Everything the UI needs from the pack island goes through this module. The
//! facade owns one set of registries (providers, formats, importers, repository
//! clients) built by [`crate::Launcher::open`], so HTTP clients keep their caches
//! and a repository is cloned once. The heavy invariants stay where they belong:
//!
//! - format parsing and writing in `pack-format-*`;
//! - provider transport in `provider-*`;
//! - install/sync execution in `pack-install`/`pack-sync` behind `pack-workflow`;
//! - publishing in `pack-publish` over `repository-api` providers.
//!
//! This module only maps types, selects a remote, throttles progress into
//! [`crate::LauncherEvent::Pack`] and turns lower typed errors into [`ApiError`].
//!
//! # Secrets
//!
//! CurseForge, GitHub and GitLab keys are read from the OS credential store by
//! the provider clients at request time. No DTO, event or error here carries a
//! key, an authorization header or a URL with a query string.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use credential_store::{CredentialId, CredentialStore, KeyringStore};
use launcher_core::{InstanceId, InstanceManager, PackLink, PackMode};
use launcher_install::CancelToken;
use launcher_storage::LocalStorage;
use launcher_utils::{
    ContentHash, HashAlgorithm, OperationId, atomic_write_json, create_dir_all, read_json,
    remove_dir_all_retry,
};
use pack_core::{Environment, PackManifest, ReleaseChannel};
use pack_format_api::{
    Capability, ExportDestination, ExportOptions, FormatCapabilities, FormatKind,
    LossEntry as FormatLossEntry, LossReport, ResolvedPack, TargetSide,
};
use pack_install::{PackInstallEvent, PackInstallOptions, PackInstallOutcome, PackInstaller};
use pack_publish::{
    ForkComparison, MatchOptions, PlanOptions, PublishIdentity, PublishOptions, PublishPlan,
    PublishPreview, Publisher, ReleaseSpec, ScanOptions, UnmatchedDecision, UpstreamSource,
    build_plan, clone_upstream, compare_fork as compare_fork_locks, match_files, scan_game_dir,
};
use pack_resolver::{ProviderId, ProviderRegistry, SearchQuery, VersionQuery};
use pack_security::{ArchiveLimits, TrustPolicy, TrustStore};
use pack_workflow::{
    FormatRegistry, ImportWorkflow, ImporterRegistry, InstallTarget, RemoteProvenance,
    RemoteSelector, ReviewOptions, RollbackOptions, UpdateCheckRequest, UpdateWorkflow,
};
use repository_api::{
    BranchInfo, CommitAuthor, PackReleaseInfo, PublishRequest, PublishedRelease, ReleaseSelector,
    RepositoryError, RepositoryInfo, RepositoryProvider, RepositoryProviderKind, RepositoryRef,
    RepositoryResult, TagInfo,
};
use repository_git::{
    CachedRepository, ClonePolicy, CommitId, CommitIdentity, FetchPolicy, PushRefSpec, RefSelector,
    RemoteRef, RepositoryCache, RepositoryWriter, TagMode, TagSpec, list_branches, list_tags,
    read_file_at, resolve,
};
use semver::Version;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::config::LauncherConfig;
use crate::error::{ApiError, ApiErrorCode};
use crate::events::{PackEventView, PackStage, ProgressThrottle};
use crate::launcher::Launcher;

const PROVENANCE_FILE: &str = "provenance.json";
const UPSTREAM_FILE: &str = "upstream.json";
const MAX_UPSTREAM_MANIFEST_BYTES: u64 = 1024 * 1024;
const MAX_UPSTREAM_LOCK_BYTES: u64 = 64 * 1024 * 1024;
const MAX_CONFLICT_PATHS: usize = 64;

/// One source provider and the clients the facade built for it.
pub(crate) struct ModpackServices {
    /// Content providers keyed by id.
    pub(crate) providers: ProviderRegistry,
    /// Importers plus exporters.
    pub(crate) formats: Arc<FormatRegistry>,
    /// Read-side registry, cloned into each workflow.
    pub(crate) importers: ImporterRegistry,
    /// Repository clients keyed by host family.
    pub(crate) repositories: RepositoryClients,
    /// Modrinth client (also used for tag lists and SHA-1 matching).
    pub(crate) modrinth: Arc<provider_modrinth::ModrinthClient>,
    /// CurseForge client (also used for category lists and file validation).
    pub(crate) curseforge: Arc<provider_curseforge::CurseForgeClient>,
    /// Installer used by the import workflow.
    pub(crate) installer: PackInstaller,
    /// Workflow-owned staging root.
    pub(crate) staging_root: PathBuf,
    /// Bare repository cache root.
    pub(crate) git_cache: PathBuf,
    /// Credential backend shared by every provider and repository client.
    pub(crate) credentials: Arc<dyn CredentialStore>,
    /// Policy used by the local trust report.
    pub(crate) trust_policy: TrustPolicy,
    /// Detached signature key store.
    pub(crate) trust_store: TrustStore,
    /// Owner of `Git` remotes.
    pub(crate) generic_git: Arc<GenericGitProvider>,
}

/// Hosting clients. GitHub and GitLab speak their REST API; generic Git uses the
/// libgit2 reader/writer.
pub(crate) struct RepositoryClients {
    pub(crate) github: Arc<repository_github::GitHubClient>,
    pub(crate) gitlab: Arc<repository_gitlab::GitLabClient>,
}

impl RepositoryClients {
    fn provider(&self, kind: RepositoryProviderKind) -> Arc<dyn RepositoryProvider> {
        match kind {
            RepositoryProviderKind::GitHub => {
                Arc::clone(&self.github) as Arc<dyn RepositoryProvider>
            }
            RepositoryProviderKind::GitLab => {
                Arc::clone(&self.gitlab) as Arc<dyn RepositoryProvider>
            }
            RepositoryProviderKind::GenericGit => {
                unreachable!("generic Git is served by GenericGitProvider, not a REST client")
            }
        }
    }
}

// Every config below takes the single launcher-wide proxy from `network.proxy`.
// Keeping the mapping here means the providers and hosting clients cannot drift
// apart: `network.rs` validates it once, these builders forward it everywhere.
fn modrinth_config(config: &LauncherConfig) -> provider_modrinth::ModrinthConfig {
    provider_modrinth::ModrinthConfig {
        base_url: config.modpack.modrinth_base_url.clone(),
        user_agent: config.user_agent.clone(),
        connect_timeout: Duration::from_millis(config.network.connect_timeout_ms),
        request_timeout: Duration::from_millis(config.network.request_timeout_ms),
        max_redirects: config.network.max_redirects,
        proxy: config.network.proxy.clone(),
        ..provider_modrinth::ModrinthConfig::default()
    }
}

fn curseforge_config(config: &LauncherConfig) -> provider_curseforge::CurseForgeConfig {
    provider_curseforge::CurseForgeConfig {
        base_url: config.modpack.curseforge_base_url.clone(),
        user_agent: config.user_agent.clone(),
        connect_timeout: Duration::from_millis(config.network.connect_timeout_ms),
        request_timeout: Duration::from_millis(config.network.request_timeout_ms),
        max_redirects: config.network.max_redirects,
        proxy: config.network.proxy.clone(),
        ..provider_curseforge::CurseForgeConfig::default()
    }
}

fn direct_http_config(config: &LauncherConfig) -> provider_direct_http::DirectHttpConfig {
    provider_direct_http::DirectHttpConfig {
        user_agent: config.user_agent.clone(),
        connect_timeout: Duration::from_millis(config.network.connect_timeout_ms),
        request_timeout: Duration::from_millis(config.network.request_timeout_ms),
        trust: TrustPolicy {
            allow_loopback_http: config.network.allow_loopback_http,
            ..provider_direct_http::DirectHttpConfig::default().trust
        },
        proxy: config.network.proxy.clone(),
        ..provider_direct_http::DirectHttpConfig::default()
    }
}

fn artifact_store_config(config: &LauncherConfig) -> provider_artifact_store::ArtifactStoreConfig {
    let mut stores = config.modpack.artifact_stores.clone();
    // The launcher-wide proxy wins; a store-set proxy stays usable when the
    // global one is empty.
    if config.network.proxy.is_some() {
        stores.proxy = config.network.proxy.clone();
    }
    stores
}

/// Maps the launcher-wide proxy onto libgit2's transport.
///
/// libgit2 1.9 only speaks an HTTP CONNECT proxy and exposes no proxy
/// credential callback, so a SOCKS endpoint or a proxy carrying userinfo cannot
/// be forwarded. That is not a reason to refuse to open the launcher: every HTTP
/// client still uses the configured proxy, and Git simply keeps its platform
/// default. The warning names only `scheme://host:port`.
fn git_config(config: &LauncherConfig) -> repository_git::GitConfig {
    let Some(proxy) = config.network.proxy.as_deref() else {
        return repository_git::GitConfig::new();
    };
    match repository_git::GitConfig::with_proxy(proxy) {
        Ok(git) => git,
        Err(error) => {
            tracing::warn!(
                proxy = %launcher_download::redact_proxy(proxy),
                reason = %error,
                "the Git transport cannot use the configured proxy; using automatic mode"
            );
            repository_git::GitConfig::new()
        }
    }
}

fn github_config(config: &LauncherConfig) -> repository_github::GitHubConfig {
    repository_github::GitHubConfig {
        api_base: config.modpack.github_api_base.clone(),
        upload_base: config.modpack.github_upload_base.clone(),
        user_agent: config.user_agent.clone(),
        connect_timeout: Duration::from_millis(config.network.connect_timeout_ms),
        request_timeout: Duration::from_millis(config.network.request_timeout_ms),
        proxy: config.network.proxy.clone(),
        ..repository_github::GitHubConfig::default()
    }
}

fn gitlab_config(config: &LauncherConfig) -> repository_gitlab::GitLabConfig {
    repository_gitlab::GitLabConfig {
        api_base: config.modpack.gitlab_api_base.clone(),
        user_agent: config.user_agent.clone(),
        connect_timeout: Duration::from_millis(config.network.connect_timeout_ms),
        request_timeout: Duration::from_millis(config.network.request_timeout_ms),
        proxy: config.network.proxy.clone(),
        ..repository_gitlab::GitLabConfig::default()
    }
}

impl ModpackServices {
    /// Builds every client once during [`crate::Launcher::open`].
    pub(crate) fn open(
        config: &LauncherConfig,
        data_root: &Path,
        storage: &LocalStorage,
        downloads: &launcher_download::DownloadManager,
        instances: &InstanceManager,
        engine: Arc<launcher_install::InstallEngine>,
    ) -> Result<Self, ApiError> {
        let credentials: Arc<dyn CredentialStore> = Arc::new(KeyringStore::with_default_service());

        let modrinth_client = provider_modrinth::ModrinthClient::new(modrinth_config(config))
            .map_err(|error| ApiError::config(format!("Modrinth client: {error}")))?;
        let modrinth = Arc::new(modrinth_client);

        let curseforge_client = provider_curseforge::CurseForgeClient::new(
            curseforge_config(config),
            Arc::clone(&credentials),
        )
        .map_err(|error| ApiError::config(format!("CurseForge client: {error}")))?;
        let curseforge = Arc::new(curseforge_client);

        let git_cache = data_root.join("repository").join("cache");
        create_dir_all(&git_cache)?;

        let mut providers = ProviderRegistry::new();
        let modrinth_provider = provider_modrinth::ModrinthProvider::new((*modrinth).clone())
            .map_err(|error| ApiError::config(format!("Modrinth provider: {error}")))?;
        providers
            .register(Arc::new(modrinth_provider))
            .map_err(|error| {
                ApiError::config(format!("Modrinth provider registration: {error}"))
            })?;
        let curseforge_provider =
            provider_curseforge::CurseForgeProvider::new((*curseforge).clone())
                .map_err(|error| ApiError::config(format!("CurseForge provider: {error}")))?;
        providers
            .register(Arc::new(curseforge_provider))
            .map_err(|error| {
                ApiError::config(format!("CurseForge provider registration: {error}"))
            })?;
        let direct = provider_direct_http::DirectHttpProvider::new(direct_http_config(config))
            .map_err(|error| ApiError::config(format!("direct-http provider: {error}")))?;
        providers
            .register(Arc::new(direct))
            .map_err(|error| ApiError::config(format!("direct-http registration: {error}")))?;
        let git_provider = provider_git::GitProvider::with_config(
            provider_git::GitProviderConfig::new(data_root.join("repository").join("blobs"))
                .with_git_config(git_config(config)),
        )
        .map_err(|error| ApiError::config(format!("git provider: {error}")))?;
        providers
            .register(Arc::new(git_provider))
            .map_err(|error| ApiError::config(format!("git provider registration: {error}")))?;
        let artifact_store = provider_artifact_store::ArtifactStoreProvider::new(
            artifact_store_config(config),
            Arc::clone(&credentials),
        )
        .map_err(|error| ApiError::config(format!("artifact-store provider: {error}")))?;
        providers
            .register(Arc::new(artifact_store))
            .map_err(|error| {
                ApiError::config(format!("artifact-store provider registration: {error}"))
            })?;

        let github = Arc::new(repository_github::GitHubClient::new(
            github_config(config),
            Arc::clone(&credentials),
        )?);
        let gitlab = Arc::new(repository_gitlab::GitLabClient::new(
            gitlab_config(config),
            Arc::clone(&credentials),
        )?);

        let installer = PackInstaller::with_engine(
            storage.clone(),
            downloads.clone(),
            instances.clone(),
            providers.clone(),
            Arc::clone(&engine),
        );

        let staging_root = data_root.join("cache").join("packs");
        create_dir_all(&staging_root)?;

        let mut trust_policy = TrustPolicy {
            allow_unknown_hosts: true,
            require_https: true,
            allow_loopback_http: config.network.allow_loopback_http,
            max_redirects: config.network.max_redirects as u32,
            require_signature: false,
            ..TrustPolicy::default()
        };
        trust_policy.allowed_hosts = vec![
            "api.modrinth.com".to_owned(),
            "cdn.modrinth.com".to_owned(),
            "api.curseforge.com".to_owned(),
            "edge.forgecdn.net".to_owned(),
            "mediafilez.forgecdn.net".to_owned(),
            "github.com".to_owned(),
            "raw.githubusercontent.com".to_owned(),
            "gitlab.com".to_owned(),
        ];

        let generic_git = Arc::new(GenericGitProvider::new(
            RepositoryCache::with_config(
                data_root.join("repository").join("git"),
                git_config(config),
            ),
            data_root.join("repository").join("publish"),
            Arc::clone(&credentials),
        ));

        Ok(Self {
            providers,
            formats: Arc::new(FormatRegistry::new()),
            importers: ImporterRegistry::new(),
            repositories: RepositoryClients { github, gitlab },
            modrinth,
            curseforge,
            installer,
            staging_root,
            git_cache,
            credentials,
            trust_policy,
            trust_store: TrustStore::new(),
            generic_git,
        })
    }

    fn repository_error(
        &self,
        kind: RepositoryProviderKind,
        error: repository_git::GitError,
    ) -> ApiError {
        ApiError::from(RepositoryError::network(kind, "git", error.to_string()))
    }
}

// ---------------------------------------------------------------------------
// Catalog
// ---------------------------------------------------------------------------

/// One provider query result set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackProviderFailure {
    /// Provider id.
    pub provider: String,
    /// Stable error code from the provider.
    pub code: String,
    /// Scrubbed message.
    pub message: String,
    /// Whether a retry can work.
    pub retryable: bool,
}

/// Catalog search request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackSearchRequest {
    /// Free-text query.
    pub query: String,
    /// Providers to ask. Empty means every catalog provider.
    #[serde(default)]
    pub providers: Vec<String>,
    /// Only projects for this Minecraft version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_version: Option<String>,
    /// Loader token (`fabric`, `forge`, `neoforge`, `quilt`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader: Option<String>,
    /// Project type token (`mod`, `modpack`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_type: Option<String>,
    /// Maximum results per provider.
    pub limit: usize,
}

impl Default for PackSearchRequest {
    fn default() -> Self {
        Self {
            query: String::new(),
            providers: Vec::new(),
            game_version: None,
            loader: None,
            project_type: None,
            limit: 20,
        }
    }
}

/// One catalog project, flattened for the UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackProject {
    /// Provider id.
    pub provider: String,
    /// Provider project id.
    pub project_id: String,
    /// Human slug.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    /// Title.
    pub title: String,
    /// Project type token.
    pub project_type: String,
    /// Authors.
    #[serde(default)]
    pub authors: Vec<String>,
    /// License, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    /// Project page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_url: Option<String>,
    /// Declared game versions.
    #[serde(default)]
    pub game_versions: Vec<String>,
    /// Declared loaders.
    #[serde(default)]
    pub loaders: Vec<String>,
}

/// Catalog search results across providers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackSearchResults {
    /// Projects in provider order.
    pub projects: Vec<PackProject>,
    /// Providers that failed instead of silently returning nothing.
    pub failures: Vec<PackProviderFailure>,
}

/// One provider version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackProjectVersion {
    /// Provider id.
    pub provider: String,
    /// Project id.
    pub project_id: String,
    /// Version id.
    pub version_id: String,
    /// Human version string.
    pub version_number: String,
    /// Channel token.
    pub channel: String,
    /// Game versions.
    #[serde(default)]
    pub game_versions: Vec<String>,
    /// Loaders.
    #[serde(default)]
    pub loaders: Vec<String>,
    /// Declared dependency project ids.
    #[serde(default)]
    pub dependencies: Vec<PackVersionDependency>,
    /// Files of this version.
    #[serde(default)]
    pub files: Vec<PackVersionFile>,
}

/// One declared dependency.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackVersionDependency {
    /// Target project, when named.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// Exact target version, when pinned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_id: Option<String>,
    /// `required`, `optional`, `incompatible` or `embedded`.
    pub kind: String,
}

/// One file of a provider version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackVersionFile {
    /// Provider file id.
    pub file_id: String,
    /// Published file name.
    pub filename: String,
    /// Exact size.
    pub size: u64,
    /// SHA-1, when published.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha1: Option<String>,
    /// SHA-256, when published.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Third-party distribution allowed.
    pub distribution_allowed: bool,
}

/// What kind of tag list to fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackTagKind {
    /// Minecraft versions.
    GameVersions,
    /// Loader tokens.
    Loaders,
    /// Categories.
    Categories,
}

/// One tag value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackTag {
    /// Provider id.
    pub provider: String,
    /// Stable tag id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Extra classification (`release`, `snapshot`, `mod`, class id, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// Project types this tag applies to.
    #[serde(default)]
    pub project_types: Vec<String>,
}

/// Tag request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackTagRequest {
    /// Providers to ask. Empty means modrinth and curseforge.
    #[serde(default)]
    pub providers: Vec<String>,
    /// Which list.
    pub kind: PackTagKind,
}

/// Tag results.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackTags {
    /// Tags in provider order.
    pub tags: Vec<PackTag>,
    /// Providers that could not answer.
    pub failures: Vec<PackProviderFailure>,
}

// ---------------------------------------------------------------------------
// Import / install
// ---------------------------------------------------------------------------

/// One probe result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackDetection {
    /// Format token.
    pub format: String,
    /// Confidence in `0.0..=1.0`.
    pub confidence: f32,
    /// Whether the registry would pick this without asking.
    pub confident: bool,
    /// Evidence rows.
    #[serde(default)]
    pub evidence: Vec<PackDetectionEvidence>,
}

/// One piece of detection evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackDetectionEvidence {
    /// Stable code.
    pub code: String,
    /// Human detail.
    pub detail: String,
    /// Points contributed.
    pub weight: u8,
}

/// Detection results for one input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackDetections {
    /// Path or label that was probed.
    pub path: PathBuf,
    /// Every probe result, in registry order.
    pub detections: Vec<PackDetection>,
    /// Best confident winner, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best: Option<String>,
}

/// Optional archive limits for an import review.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackArchiveLimits {
    /// Maximum entries.
    pub max_entries: usize,
    /// Maximum total uncompressed bytes.
    pub max_uncompressed_total: u64,
    /// Maximum one entry size.
    pub max_file_size: u64,
    /// Maximum path depth.
    pub max_depth: usize,
    /// Maximum compression ratio.
    pub max_compression_ratio: f64,
    /// Maximum entry name length.
    pub max_name_len: usize,
}

impl From<PackArchiveLimits> for ArchiveLimits {
    fn from(value: PackArchiveLimits) -> Self {
        Self {
            max_entries: value.max_entries,
            max_uncompressed_total: value.max_uncompressed_total,
            max_file_size: value.max_file_size,
            max_depth: value.max_depth,
            max_compression_ratio: value.max_compression_ratio,
            max_name_len: value.max_name_len,
        }
    }
}

/// Review options.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackReviewOptions {
    /// Expected format, used as evidence and never trusted alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// Explicit archive limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<PackArchiveLimits>,
}

/// One artifact that only a provider can resolve.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackUnresolvedFile {
    /// Artifact id.
    pub artifact: String,
    /// Placeholder target.
    pub target: String,
    /// Provider id.
    pub provider: String,
    /// Provider project id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Provider file id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// Why it is unresolved.
    pub reason: String,
}

/// Loss and deferral information.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackImportLoss {
    /// The imported lock is a draft.
    pub draft_lock: bool,
    /// Artifacts a provider has to resolve.
    pub provider_only_artifacts: usize,
    /// Files carried in the pack.
    pub embedded_files: usize,
    /// Auxiliary repository files.
    pub repository_files: usize,
    /// Override files.
    pub override_files: usize,
    /// Adapter warnings.
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Trust and integrity facts about the imported pack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackImportTrust {
    /// Detected format.
    pub format: String,
    /// Origin family, when the caller supplied one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// Artifacts that already carry SHA-256.
    pub hashed_artifacts: usize,
    /// Artifacts that still need a provider hash.
    pub unhashed_artifacts: usize,
    /// Local bytes were hashed while reading.
    pub local_content_verified: bool,
    /// Trust-relevant warnings.
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Import review. Nothing is installed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackImportReview {
    /// Selected format.
    pub format: String,
    /// Every probe result.
    pub detections: Vec<PackDetection>,
    /// Pack id.
    pub pack_id: String,
    /// Pack version.
    pub pack_version: String,
    /// Pack display name.
    pub name: String,
    /// Game version the pack targets.
    pub game_version: String,
    /// Loader token, when the pack pins one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader: Option<String>,
    /// Loader version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader_version: Option<String>,
    /// Artifacts in the lock.
    pub artifacts: usize,
    /// Override files.
    pub overrides: usize,
    /// Embedded files.
    pub embedded: usize,
    /// Bytes that will be downloaded.
    pub download_bytes: u64,
    /// Lock digest in document form.
    pub lock_digest: String,
    /// `draft` or `final`.
    pub lock_stage: String,
    /// Files that need provider credentials.
    #[serde(default)]
    pub unresolved_providers: Vec<PackUnresolvedFile>,
    /// Adapter warnings.
    #[serde(default)]
    pub warnings: Vec<String>,
    /// Loss and deferral facts.
    pub loss: PackImportLoss,
    /// Trust facts.
    pub trust: PackImportTrust,
    /// True when no provider credentials are needed.
    pub self_contained: bool,
}

/// Install an imported pack.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackInstallPackRequest {
    /// Local archive, directory or loose format file.
    pub source: PathBuf,
    /// Target instance.
    pub instance_id: String,
    /// Display name used when the instance is created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Install for `client` or `server`.
    #[serde(default = "default_side")]
    pub side: String,
    /// Include optional artifacts.
    #[serde(default)]
    pub include_optional: bool,
    /// Treat a lossy plan as fatal.
    #[serde(default)]
    pub fail_on_loss: bool,
    /// Allow replacing protected user files.
    #[serde(default)]
    pub overwrite_user_data: bool,
    /// Maximum transfers in flight.
    #[serde(default = "default_concurrency")]
    pub concurrency: usize,
    /// Expected format, evidence only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// Track a remote release instead of a one-shot snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<PackRemoteLink>,
}

fn default_side() -> String {
    "client".to_owned()
}

fn default_concurrency() -> usize {
    4
}

/// Result of a pack install.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackInstallResult {
    /// Instance that now owns the pack.
    pub instance_id: String,
    /// Pack id.
    pub pack_id: String,
    /// Installed version.
    pub pack_version: String,
    /// Installed lock digest.
    pub lock_digest: String,
    /// Artifacts installed.
    pub artifacts: usize,
    /// Overrides installed.
    pub overrides: usize,
    /// Bytes placed in the instance.
    pub bytes: u64,
    /// Base generation.
    pub generation: u64,
    /// A persisted run was resumed.
    pub resumed: bool,
    /// This run repaired an install.
    pub repaired: bool,
}

impl From<PackInstallOutcome> for PackInstallResult {
    fn from(value: PackInstallOutcome) -> Self {
        Self {
            instance_id: value.instance_id.to_string(),
            pack_id: value.pack_id,
            pack_version: value.pack_version,
            lock_digest: value.lock_digest,
            artifacts: value.artifacts,
            overrides: value.overrides,
            bytes: value.bytes,
            generation: value.generation,
            resumed: value.resumed,
            repaired: value.repaired,
        }
    }
}

/// A remote pack release an instance follows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackRemoteLink {
    /// `github`, `gitlab` or `git`.
    pub provider: String,
    /// Pack id the remote publishes. Optional when the instance already has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack_id: Option<String>,
    /// Clone or browse URL. Never contains credentials.
    pub url: String,
    /// Immutable reference that was installed.
    pub reference: String,
    /// Tag the reference came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    /// Release channel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    /// `snapshot` or `track`.
    #[serde(default = "default_mode")]
    pub mode: String,
}

fn default_mode() -> String {
    "snapshot".to_owned()
}

// ---------------------------------------------------------------------------
// Export
// ---------------------------------------------------------------------------

/// Export knobs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PackExportOptions {
    /// Reject the export when the target loses or approximates anything.
    pub fail_on_loss: bool,
    /// Include files carried inside the pack.
    pub include_embedded: bool,
    /// `both`, `client` or `server`.
    pub target_side: String,
    /// Write an unpacked directory here. `None` returns bytes.
    pub destination: Option<PathBuf>,
    /// Write `releases/<version>.json` when release metadata exists.
    pub include_release_metadata: bool,
    /// Allow writing into a non-empty directory.
    pub allow_existing_directory: bool,
}

impl Default for PackExportOptions {
    fn default() -> Self {
        Self {
            fail_on_loss: false,
            include_embedded: true,
            target_side: "both".to_owned(),
            destination: None,
            include_release_metadata: true,
            allow_existing_directory: false,
        }
    }
}

/// One loss entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackLossEntry {
    /// Severity token.
    pub level: String,
    /// Content path, when about content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Model field, when about metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    /// Why the target cannot carry it.
    pub reason: String,
}

/// Export result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackExportResult {
    /// Format token.
    pub format: String,
    /// Archive bytes, when the destination was memory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<Vec<u8>>,
    /// Directory path, when the destination was a directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    /// Worst loss level.
    pub loss_level: String,
    /// Every loss entry.
    #[serde(default)]
    pub loss_report: Vec<PackLossEntry>,
    /// Non-fatal exporter notes.
    #[serde(default)]
    pub warnings: Vec<String>,
    /// True when the export had no compromises.
    pub lossless: bool,
}

impl PackExportResult {
    fn from_artifact(artifact: pack_format_api::ExportArtifact) -> Self {
        let loss = artifact.loss_report;
        let (bytes, path) = match artifact.location {
            pack_format_api::ExportLocation::Bytes(bytes) => (Some(bytes), None),
            pack_format_api::ExportLocation::Directory(path) => (None, Some(path)),
        };
        Self {
            format: artifact.format.as_str().to_owned(),
            bytes,
            path,
            loss_level: loss.level().as_str().to_owned(),
            loss_report: loss_entries(&loss),
            warnings: artifact.warnings,
            lossless: !loss.is_loss(),
        }
    }
}

fn loss_entries(report: &LossReport) -> Vec<PackLossEntry> {
    report
        .entries()
        .iter()
        .map(|entry| PackLossEntry {
            level: entry.level.as_str().to_owned(),
            path: entry.path.clone(),
            field: entry.field.clone(),
            reason: entry.reason.clone(),
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Update / sync
// ---------------------------------------------------------------------------

/// One unresolved conflict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackConflict {
    /// Instance-relative path.
    pub path: String,
    /// Ownership policy token.
    pub policy: String,
    /// Strategy token.
    pub strategy: String,
    /// Why a decision is needed.
    pub reason: String,
    /// Conflict regions.
    pub hunks: usize,
}

/// Update review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackUpdateReview {
    /// Instance.
    pub instance_id: String,
    /// Pack id.
    pub pack_id: String,
    /// Installed version.
    pub current_version: String,
    /// Target version.
    pub target_version: String,
    /// Immutable commit the target was read at.
    pub target_reference: String,
    /// Channel token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    /// Artifacts added.
    pub artifacts_added: usize,
    /// Artifacts removed.
    pub artifacts_removed: usize,
    /// Artifacts updated.
    pub artifacts_updated: usize,
    /// Runtime fields that changed.
    pub runtime_changes: usize,
    /// Overrides changed.
    pub overrides_changed: usize,
    /// Files the plan changes.
    pub actions: usize,
    /// Files to download.
    pub download: usize,
    /// Files to replace.
    pub replace: usize,
    /// Files to delete.
    pub delete: usize,
    /// Files to merge.
    pub merge: usize,
    /// Bytes to fetch.
    pub download_bytes: u64,
    /// Bytes to remove.
    pub bytes_to_remove: u64,
    /// Breaking changes.
    #[serde(default)]
    pub breaking: Vec<String>,
    /// Paths with a pending decision.
    #[serde(default)]
    pub conflicts: Vec<PackConflict>,
    /// Text merges that will run.
    #[serde(default)]
    pub pending_merges: Vec<String>,
    /// The plan would not change anything.
    pub noop: bool,
    /// The plan has no decisions left.
    pub clean: bool,
}

/// One sync request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PackSyncRequest {
    /// Which release to compare against.
    pub selector: String,
    /// Explicit branch for a local Git remote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// `client` or `server`.
    pub environment: String,
    /// Include optional artifacts.
    pub include_optional: bool,
    /// Only report; do not execute.
    pub dry_run: bool,
}

impl Default for PackSyncRequest {
    fn default() -> Self {
        Self {
            selector: "latest".to_owned(),
            branch: None,
            environment: "client".to_owned(),
            include_optional: false,
            dry_run: false,
        }
    }
}

/// Result of an update apply or rollback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackSyncResult {
    /// Instance.
    pub instance_id: String,
    /// Pack id.
    pub pack_id: String,
    /// Version before.
    pub from_version: String,
    /// Version after.
    pub to_version: String,
    /// Installed lock digest.
    pub lock_digest: String,
    /// Files applied.
    pub applied: usize,
    /// Bytes downloaded.
    pub bytes_downloaded: u64,
    /// Bytes removed.
    pub bytes_removed: u64,
    /// Executor run id.
    pub run_id: String,
    /// Mirror or diagnostic warnings.
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Rollback target. `None` means the newest history entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackRollbackRequest {
    /// Version or tag recorded in the history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
    /// `client` or `server`.
    #[serde(default = "default_side")]
    pub environment: String,
}

// ---------------------------------------------------------------------------
// Publish / fork
// ---------------------------------------------------------------------------

/// Where a publish goes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackPublishRepository {
    /// `github`, `gitlab` or `git`.
    pub provider: String,
    /// Account or group path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Repository name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Full clone URL. Used when owner/name are absent and required for `git`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Branch. Defaults to the host default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

/// One publish request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackPublishRequest {
    /// Instance whose game directory is published.
    pub instance_id: String,
    /// Pack id.
    pub pack_id: String,
    /// Display name.
    pub name: String,
    /// Pack version.
    pub version: String,
    /// One-line summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Markdown description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Authors.
    #[serde(default)]
    pub authors: Vec<String>,
    /// SPDX license.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    /// Release channel token.
    #[serde(default = "default_channel")]
    pub channel: String,
    /// Target repository.
    pub repository: PackPublishRepository,
    /// Commit author name.
    #[serde(default = "default_author")]
    pub author_name: String,
    /// Commit author email.
    #[serde(default = "default_email")]
    pub author_email: String,
    /// Commit message override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_message: Option<String>,
    /// Explicit tag. Defaults to `v<version>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    /// Release body override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_body: Option<String>,
    /// Per-path decisions for unmatched files.
    #[serde(default)]
    pub decisions: BTreeMap<String, PackUnmatchedDecision>,
    /// Explicit CurseForge assignments keyed by instance-relative path.
    #[serde(default)]
    pub curseforge_files: BTreeMap<String, PackCurseForgeAssignment>,
    /// Maximum total embedded bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_embedded_bytes: Option<u64>,
    /// Build the preview and stop.
    #[serde(default)]
    pub dry_run: bool,
    /// Allow a non-fast-forward update.
    #[serde(default)]
    pub force: bool,
}

fn default_channel() -> String {
    "stable".to_owned()
}

fn default_author() -> String {
    "Clyro Publisher".to_owned()
}

fn default_email() -> String {
    "publisher@localhost".to_owned()
}

/// What to do with one unmatched file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PackUnmatchedDecision {
    /// Ship the bytes with explicit consent.
    Embed {
        /// The user confirmed redistribution is allowed.
        consent: bool,
    },
    /// Point at a clean HTTPS URL.
    Direct {
        /// Absolute URL without userinfo, query or fragment.
        url: String,
    },
    /// Leave the file out.
    Exclude,
}

/// Explicit CurseForge project/file pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackCurseForgeAssignment {
    /// Numeric project id.
    pub project_id: u64,
    /// Numeric file id.
    pub file_id: u64,
}

/// One preview row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackPreviewFile {
    /// Instance-relative path.
    pub path: String,
    /// Repository-relative path.
    pub repository_path: String,
    /// `artifact` or an override scope.
    pub kind: String,
    /// Side token.
    pub side: String,
    /// Size.
    pub size: u64,
    /// Source token.
    pub source: String,
    /// Preview scope token.
    pub scope: String,
}

/// One file that still needs a decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackUnmatchedFile {
    /// Instance-relative path.
    pub path: String,
    /// Size.
    pub size: u64,
    /// SHA-256.
    pub sha256: String,
    /// Reason token.
    pub reason: String,
    /// Ready-to-show message.
    pub message: String,
}

/// A distribution warning produced by the planner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackDistributionWarning {
    /// Instance-relative path.
    pub path: String,
    /// Stable code.
    pub code: String,
    /// Message.
    pub message: String,
}

/// Publish preview.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackPublishPreview {
    /// Files in the plan.
    pub files: Vec<PackPreviewFile>,
    /// Files that still need a decision.
    pub unmatched: Vec<PackUnmatchedFile>,
    /// CurseForge ids that are not validated yet.
    pub unresolved: Vec<PackUnresolvedFile>,
    /// Distribution warnings.
    pub distribution_warnings: Vec<PackDistributionWarning>,
    /// Lock digest, when a lock was built.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock_digest: Option<String>,
    /// Total bytes.
    pub size: u64,
    /// Ready to publish.
    pub ready: bool,
    /// `draft` or `final`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
}

impl PackPublishPreview {
    fn from_preview(preview: &PublishPreview) -> Self {
        Self {
            files: preview
                .files
                .iter()
                .map(|file| PackPreviewFile {
                    path: file.path.clone(),
                    repository_path: file.repository_path.clone(),
                    kind: file.kind.clone(),
                    side: side_token(file.side),
                    size: file.size,
                    source: file.source.clone(),
                    scope: file.scope.as_str().to_owned(),
                })
                .collect(),
            unmatched: preview
                .unmatched
                .iter()
                .map(|file| PackUnmatchedFile {
                    path: file.path.clone(),
                    size: file.size,
                    sha256: file.sha256.clone(),
                    reason: file.reason.as_str().to_owned(),
                    message: file.message.clone(),
                })
                .collect(),
            unresolved: preview
                .unresolved
                .iter()
                .map(|item| PackUnresolvedFile {
                    artifact: item.path.clone(),
                    target: item.path.clone(),
                    provider: item.source.clone(),
                    project: None,
                    file: None,
                    reason: item.detail.clone(),
                })
                .collect(),
            distribution_warnings: preview
                .distribution_warnings
                .iter()
                .map(|warning| PackDistributionWarning {
                    path: warning.path.clone(),
                    code: warning.code.clone(),
                    message: warning.message.clone(),
                })
                .collect(),
            lock_digest: preview.lock_digest.as_ref().map(ToString::to_string),
            size: preview.size,
            ready: preview.ready,
            stage: preview.stage.map(|stage| stage.as_str().to_owned()),
        }
    }
}

/// Result of a publish (or a dry run).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackPublished {
    /// True when a commit was actually pushed.
    pub published: bool,
    /// Repository `owner/name`.
    pub repository: String,
    /// New commit id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// Tag created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    /// Release page, when the host has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_url: Option<String>,
    /// What the plan contains.
    pub preview: PackPublishPreview,
}

/// Fork request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackForkRequest {
    /// Upstream clone URL.
    pub upstream_url: String,
    /// Upstream branch. Defaults to the remote HEAD.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Existing instance to compare against.
    pub instance_id: String,
    /// Clone the instance under this display name before comparing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_name: Option<String>,
}

/// Fork comparison facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackForkComparison {
    /// Instance the comparison describes.
    pub instance_id: String,
    /// Sanitized upstream URL.
    pub upstream: String,
    /// Upstream commit.
    pub commit: String,
    /// Upstream lock digest.
    pub upstream_digest: String,
    /// Local lock digest.
    pub local_digest: String,
    /// Locks describe the same content.
    pub equivalent: bool,
    /// Artifacts only in the fork.
    pub added_artifacts: usize,
    /// Artifacts only upstream.
    pub removed_artifacts: usize,
    /// Artifacts with different content.
    pub changed_artifacts: usize,
    /// Overrides with different content.
    pub changed_overrides: usize,
    /// One-line changes.
    #[serde(default)]
    pub changelog: Vec<String>,
    /// Markdown release-style diff.
    pub markdown: String,
}

/// Fork outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackForkOutcome {
    /// Instance that now carries the fork.
    pub instance_id: String,
    /// Comparison summary.
    pub comparison: PackForkComparison,
}

// ---------------------------------------------------------------------------
// Validation / trust
// ---------------------------------------------------------------------------

/// Archive inspection summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackArchiveSummary {
    /// True when the archive passed the safety gate.
    pub safe: bool,
    /// Entries inspected.
    pub entries: usize,
    /// Violations.
    #[serde(default)]
    pub violations: Vec<String>,
    /// Warnings.
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Validation report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackValidation {
    /// Path or label.
    pub path: PathBuf,
    /// Format token.
    pub format: String,
    /// The pack parsed and validated.
    pub valid: bool,
    /// Blocking problems.
    #[serde(default)]
    pub errors: Vec<String>,
    /// Non-blocking problems.
    #[serde(default)]
    pub warnings: Vec<String>,
    /// Artifacts.
    pub artifacts: usize,
    /// Overrides.
    pub overrides: usize,
    /// Embedded files.
    pub embedded: usize,
    /// Download bytes.
    pub download_bytes: u64,
    /// Lock digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock_digest: Option<String>,
    /// `draft` or `final`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock_stage: Option<String>,
    /// ZIP gate result, when the input is an archive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive: Option<PackArchiveSummary>,
}

/// Trust of one artifact source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackSourceTrust {
    /// Artifact target.
    pub path: String,
    /// Source kind token.
    pub kind: String,
    /// Provider id that owns the source.
    pub provider: String,
    /// Host, when the source has a URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// `trusted`, `unknown` or `blocked`.
    pub decision: String,
    /// Signature status.
    pub signature: String,
    /// Warnings.
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Loss preview for one export format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackFormatLoss {
    /// Format token.
    pub format: String,
    /// Worst level.
    pub level: String,
    /// Entries.
    #[serde(default)]
    pub entries: Vec<PackLossEntry>,
}

/// Trust report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackTrustReport {
    /// Path or label.
    pub path: PathBuf,
    /// Detected format.
    pub format: String,
    /// `trusted`, `warning` or `blocked`.
    pub level: String,
    /// Archive gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive: Option<PackArchiveSummary>,
    /// Release signature state.
    pub signature: String,
    /// Sources with their trust decision.
    #[serde(default)]
    pub sources: Vec<PackSourceTrust>,
    /// Distribution warnings.
    #[serde(default)]
    pub distribution_warnings: Vec<String>,
    /// Loss preview per format.
    #[serde(default)]
    pub loss: Vec<PackFormatLoss>,
    /// Anything else worth showing.
    #[serde(default)]
    pub warnings: Vec<String>,
}

// ---------------------------------------------------------------------------
// Generic Git repository provider
// ---------------------------------------------------------------------------

/// `RepositoryProvider` over a bare libgit2 clone.
///
/// Reading reuses [`RepositoryCache`]. Publishing builds a fresh work repository
/// from the exact file list the caller supplied, commits it, tags it and pushes
/// fast-forward-only unless `force` is set. A generic host has no release object,
/// so a requested release is represented by the tag only; hosted providers keep
/// their richer behaviour.
pub(crate) struct GenericGitProvider {
    cache: RepositoryCache,
    work_root: PathBuf,
    credentials: Arc<dyn CredentialStore>,
}

impl std::fmt::Debug for GenericGitProvider {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GenericGitProvider")
            .field("cache", &self.cache.root())
            .finish_non_exhaustive()
    }
}

impl GenericGitProvider {
    fn new(
        cache: RepositoryCache,
        work_root: PathBuf,
        credentials: Arc<dyn CredentialStore>,
    ) -> Self {
        Self {
            cache,
            work_root,
            credentials,
        }
    }

    fn remote(&self, repository: &RepositoryRef) -> RepositoryResult<RemoteRef> {
        RemoteRef::new(repository.url.as_str()).map_err(git_repository_error)
    }

    async fn cached(&self, repository: &RepositoryRef) -> RepositoryResult<CachedRepository> {
        let remote = self.remote(repository)?;
        let cached = self
            .cache
            .ensure_cloned(&remote, self.credentials.as_ref(), ClonePolicy::default())
            .await
            .map_err(git_repository_error)?;
        // A cached clone is refreshed so a check sees the current tags/pointer.
        let _ = self
            .cache
            .fetch(
                &cached,
                &remote,
                self.credentials.as_ref(),
                FetchPolicy::default(),
            )
            .await;
        Ok(cached)
    }

    fn read_document(
        cached: &CachedRepository,
        commit: &CommitId,
        path: &str,
        limit: u64,
    ) -> RepositoryResult<Vec<u8>> {
        read_file_at(cached, commit, Path::new(path), limit)
            .map(|content| content.data)
            .map_err(git_repository_error)
    }

    fn default_branch(cached: &CachedRepository) -> RepositoryResult<String> {
        let branches = list_branches(cached).map_err(git_repository_error)?;
        for preferred in ["main", "master"] {
            if branches.iter().any(|branch| branch.name == preferred) {
                return Ok(preferred.to_owned());
            }
        }
        Ok(branches
            .first()
            .map(|branch| branch.name.clone())
            .unwrap_or_else(|| "main".to_owned()))
    }
}

fn git_repository_error(error: repository_git::GitError) -> RepositoryError {
    use repository_git::GitErrorCategory;
    match error.category() {
        GitErrorCategory::AuthRequired => RepositoryError::AuthRequired {
            provider: RepositoryProviderKind::GenericGit,
            operation: "git".to_owned(),
        },
        GitErrorCategory::AuthDenied => RepositoryError::AuthDenied {
            provider: RepositoryProviderKind::GenericGit,
            operation: "git".to_owned(),
            message: error.to_string(),
        },
        GitErrorCategory::NotFound => RepositoryError::NotFound {
            provider: RepositoryProviderKind::GenericGit,
            kind: "git object",
            id: error.to_string(),
        },
        GitErrorCategory::Conflict | GitErrorCategory::Dirty => RepositoryError::Conflict {
            provider: RepositoryProviderKind::GenericGit,
            detail: error.to_string(),
        },
        GitErrorCategory::Network => {
            RepositoryError::network(RepositoryProviderKind::GenericGit, "git", error.to_string())
        }
        GitErrorCategory::Invalid | GitErrorCategory::UnsafePath | GitErrorCategory::TooLarge => {
            RepositoryError::validation(error.to_string())
        }
        _ => RepositoryError::Parse {
            provider: RepositoryProviderKind::GenericGit,
            url: "git".to_owned(),
            message: error.to_string(),
        },
    }
}

#[async_trait]
impl RepositoryProvider for GenericGitProvider {
    fn provider(&self) -> RepositoryProviderKind {
        RepositoryProviderKind::GenericGit
    }

    async fn inspect(&self, repository: &RepositoryRef) -> RepositoryResult<RepositoryInfo> {
        let cached = self.cached(repository).await?;
        let default_branch = Self::default_branch(&cached)?;
        Ok(RepositoryInfo {
            default_branch,
            private: false,
            description: None,
            web_url: repository.url.clone(),
        })
    }

    async fn branches(&self, repository: &RepositoryRef) -> RepositoryResult<Vec<BranchInfo>> {
        let cached = self.cached(repository).await?;
        Ok(list_branches(&cached)
            .map_err(git_repository_error)?
            .into_iter()
            .map(|branch| BranchInfo {
                name: branch.name,
                commit: branch.target.to_string(),
                protected: false,
            })
            .collect())
    }

    async fn tags(&self, repository: &RepositoryRef) -> RepositoryResult<Vec<TagInfo>> {
        let cached = self.cached(repository).await?;
        Ok(list_tags(&cached)
            .map_err(git_repository_error)?
            .into_iter()
            .map(|tag| TagInfo {
                name: tag.name,
                commit: tag.target.to_string(),
            })
            .collect())
    }

    async fn fetch_release(
        &self,
        repository: &RepositoryRef,
        selector: ReleaseSelector,
    ) -> RepositoryResult<PackReleaseInfo> {
        let cached = self.cached(repository).await?;
        let (tag, commit) = match &selector {
            ReleaseSelector::Tag(tag) => {
                let commit = resolve(&cached, &RefSelector::Tag(tag.clone()))
                    .map_err(git_repository_error)?;
                (tag.clone(), commit)
            }
            ReleaseSelector::Channel(channel) => {
                let head = resolve(&cached, &RefSelector::Default).map_err(git_repository_error)?;
                let bytes = Self::read_document(
                    &cached,
                    &head,
                    repository_api::CHANNEL_POINTER_PATH,
                    MAX_UPSTREAM_MANIFEST_BYTES,
                )?;
                let pointers = repository_api::ChannelPointers::parse(&bytes)?;
                let tag = pointers
                    .tag_for(channel)
                    .map(str::to_owned)
                    .ok_or_else(|| RepositoryError::NotFound {
                        provider: RepositoryProviderKind::GenericGit,
                        kind: "channel",
                        id: channel.to_string(),
                    })?;
                let commit = resolve(&cached, &RefSelector::Tag(tag.clone()))
                    .map_err(git_repository_error)?;
                (tag, commit)
            }
            ReleaseSelector::Latest => {
                let tags = list_tags(&cached).map_err(git_repository_error)?;
                let pick = tags
                    .iter()
                    .filter_map(|tag| {
                        let version = tag.name.strip_prefix('v').unwrap_or(&tag.name);
                        Version::parse(version).ok().map(|version| (version, tag))
                    })
                    .max_by(|left, right| left.0.cmp(&right.0))
                    .map(|(_, tag)| tag)
                    .or_else(|| tags.last())
                    .ok_or_else(|| RepositoryError::NotFound {
                        provider: RepositoryProviderKind::GenericGit,
                        kind: "release",
                        id: repository.full_name(),
                    })?;
                let commit = resolve(&cached, &RefSelector::Tag(pick.name.clone()))
                    .map_err(git_repository_error)?;
                (pick.name.clone(), commit)
            }
        };

        let manifest_bytes =
            Self::read_document(&cached, &commit, "pack.toml", MAX_UPSTREAM_MANIFEST_BYTES)?;
        let manifest_text =
            std::str::from_utf8(&manifest_bytes).map_err(|error| RepositoryError::Parse {
                provider: RepositoryProviderKind::GenericGit,
                url: "pack.toml".to_owned(),
                message: format!("pack.toml is not UTF-8: {error}"),
            })?;
        let manifest = pack_core::io::parse_manifest(manifest_text).map_err(|error| {
            RepositoryError::Parse {
                provider: RepositoryProviderKind::GenericGit,
                url: "pack.toml".to_owned(),
                message: error.to_string(),
            }
        })?;

        Ok(PackReleaseInfo {
            tag,
            name: manifest.manifest.name,
            body: String::new(),
            prerelease: false,
            assets: Vec::new(),
            commit: commit.to_string(),
        })
    }

    async fn publish(&self, request: &PublishRequest) -> RepositoryResult<PublishedRelease> {
        request.validate()?;
        let work = self
            .work_root
            .join(format!("publish-{}", OperationId::new()));
        create_dir_all(&work).map_err(|error| {
            RepositoryError::validation(format!("could not create the publish checkout: {error}"))
        })?;
        let result = self.publish_inner(request, &work).await;
        let _ = remove_dir_all_retry(&work);
        result
    }

    async fn read_file(
        &self,
        repository: &RepositoryRef,
        path: &str,
        reference: Option<&str>,
    ) -> RepositoryResult<repository_api::FileContent> {
        let cached = self.cached(repository).await?;
        let commit = match reference {
            Some(reference) => CommitId::parse(reference).map_err(git_repository_error)?,
            None => resolve(&cached, &RefSelector::Default).map_err(git_repository_error)?,
        };
        let bytes = Self::read_document(&cached, &commit, path, MAX_UPSTREAM_LOCK_BYTES)?;
        Ok(repository_api::FileContent {
            path: path.to_owned(),
            commit: commit.to_string(),
            bytes,
        })
    }
}

impl GenericGitProvider {
    /// Builds the publish checkout with the cache's transport settings.
    fn writer_for_publish(&self, work: &Path, branch: &str) -> RepositoryResult<RepositoryWriter> {
        RepositoryWriter::init_with_config(work, branch, self.cache.config().clone())
            .map_err(git_repository_error)
    }

    async fn publish_inner(
        &self,
        request: &PublishRequest,
        work: &Path,
    ) -> RepositoryResult<PublishedRelease> {
        let branch = request.branch.clone();
        let writer = self.writer_for_publish(work, &branch)?;
        for file in &request.files {
            writer
                .stage_bytes(&file.path, &file.bytes, false)
                .map_err(git_repository_error)?;
        }
        let now = launcher_utils::now_unix();
        let identity = CommitIdentity {
            name: request.author.name.clone(),
            email: request.author.email.clone(),
            time_unix: now,
            offset_minutes: 0,
        };
        let commit = writer
            .commit(&request.commit_message, &identity, &identity)
            .map_err(git_repository_error)?;

        let mut refspecs = vec![PushRefSpec::branch(branch.clone()).map_err(git_repository_error)?];
        if let Some(tag) = &request.tag {
            let mode = if tag.annotated {
                TagMode::Annotated {
                    message: tag.message.clone(),
                    tagger: identity.clone(),
                }
            } else {
                TagMode::Lightweight
            };
            writer
                .tag(&TagSpec {
                    name: tag.name.clone(),
                    target: commit.clone(),
                    mode,
                    force: request.force,
                })
                .map_err(git_repository_error)?;
            refspecs.push(PushRefSpec::tag(tag.name.clone()).map_err(git_repository_error)?);
        }

        let mut remote =
            RemoteRef::new(request.repository.url.as_str()).map_err(git_repository_error)?;
        if request.repository.url.scheme() == "https" {
            let id = CredentialId::api_key("git").map_err(|error| {
                RepositoryError::validation(format!("invalid git credential id: {error}"))
            })?;
            remote = remote.with_auth(repository_git::AuthSource::Token {
                username: "git".to_owned(),
                credential: id,
            });
        }
        let credentials = remote
            .load_credentials(self.credentials.as_ref())
            .await
            .map_err(git_repository_error)?;
        writer
            .push(&remote, &refspecs, &credentials, request.force)
            .map_err(git_repository_error)?;

        Ok(PublishedRelease {
            commit: commit.to_string(),
            tag: request.tag.as_ref().map(|tag| tag.name.clone()),
            release_url: None,
            assets: Vec::new(),
        })
    }
}

// ---------------------------------------------------------------------------
// Facade commands
// ---------------------------------------------------------------------------

impl Launcher {
    fn modpack(&self) -> &ModpackServices {
        &self.inner.modpack
    }

    fn ensure_online(&self) -> Result<(), ApiError> {
        if self.inner.config.network.offline {
            return Err(ApiError::new(
                ApiErrorCode::Offline,
                "this modpack operation needs network access",
            ));
        }
        Ok(())
    }

    fn pack_event(&self, operation: OperationId, event: PackEventView) {
        self.emit(crate::events::LauncherEvent::Pack { operation, event });
    }

    fn import_workflow(&self) -> ImportWorkflow {
        ImportWorkflow::new(
            self.modpack().importers.clone(),
            self.modpack().installer.clone(),
            self.inner.instances.clone(),
            self.inner.storage.clone(),
            self.modpack().staging_root.clone(),
        )
        .with_git_config(git_config(&self.inner.config))
    }

    fn update_workflow(&self) -> UpdateWorkflow {
        UpdateWorkflow::new(
            self.inner.instances.clone(),
            self.inner.downloads.clone(),
            self.modpack().providers.clone(),
            self.inner.storage.clone(),
        )
    }

    fn input_for(&self, path: &Path) -> Result<pack_format_api::ImportInput, ApiError> {
        if !path.exists() {
            return Err(ApiError::not_found(format!(
                "{} does not exist",
                path.display()
            )));
        }
        Ok(if path.is_dir() {
            pack_format_api::ImportInput::directory(path)
        } else {
            pack_format_api::ImportInput::file(path)
        })
    }

    /// Runs every structural probe without importing.
    pub async fn detect_import(
        &self,
        path: impl Into<PathBuf>,
    ) -> Result<PackDetections, ApiError> {
        let path = path.into();
        let input = self.input_for(&path)?;
        let detections = self.modpack().formats.detect(&input).await;
        let best = detections
            .iter()
            .filter(|result| result.is_confident())
            .max_by(|left, right| {
                left.confidence
                    .partial_cmp(&right.confidence)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|result| result.format.as_str().to_owned());
        Ok(PackDetections {
            path,
            detections: detections.iter().map(detection_view).collect(),
            best,
        })
    }

    /// Detects, imports and reviews a pack. Nothing is installed.
    pub async fn import_review(
        &self,
        path: impl Into<PathBuf>,
        options: &PackReviewOptions,
    ) -> Result<PackImportReview, ApiError> {
        let path = path.into();
        let input = self.input_for(&path)?;
        let hint = options
            .hint
            .as_deref()
            .map(|value| value.parse::<FormatKind>())
            .transpose()
            .map_err(|error| ApiError::invalid(error.to_string()))?;
        let operation = OperationId::new();
        self.pack_event(
            operation,
            PackEventView::Started {
                stage: PackStage::Review,
                format: None,
            },
        );
        let review = self
            .import_workflow()
            .review(
                &input,
                &ReviewOptions {
                    limits: options.limits.map(Into::into),
                    hint,
                },
            )
            .await
            .map_err(ApiError::from)?;
        let view = review_view(&review);
        let workspace = review.workspace.clone();
        if workspace.starts_with(&self.modpack().staging_root) {
            let _ = remove_dir_all_retry(&workspace);
        }
        self.pack_event(
            operation,
            PackEventView::Ready {
                stage: PackStage::Review,
                format: view.format.clone(),
                artifacts: view.artifacts as u64,
                overrides: view.overrides as u64,
                download_bytes: view.download_bytes,
                unresolved: view.unresolved_providers.len() as u64,
                ready: view.self_contained,
            },
        );
        Ok(view)
    }

    /// Installs a pack into an instance, optionally following a remote release.
    pub async fn install_pack(
        &self,
        request: PackInstallPackRequest,
        cancellation: Option<CancelToken>,
    ) -> Result<PackInstallResult, ApiError> {
        self.ensure_online()?;
        let instance = InstanceId::parse(&request.instance_id)?;
        let input = self.input_for(&request.source)?;
        let operation = OperationId::new();
        let token = cancellation.unwrap_or_default();
        let side = parse_environment(&request.side)?;
        let mode = parse_mode(
            &request
                .remote
                .as_ref()
                .map_or_else(|| "snapshot".to_owned(), |r| r.mode.clone()),
        )?;
        let options = PackInstallOptions {
            side,
            include_optional: request.include_optional,
            fail_on_loss: request.fail_on_loss,
            concurrency: request.concurrency,
            confirmations: pack_install::PackInstallConfirmations {
                overwrite_user_data: request.overwrite_user_data,
                ..pack_install::PackInstallConfirmations::default()
            },
            ..PackInstallOptions::default()
        };
        options
            .validate()
            .map_err(|error| ApiError::from(pack_workflow::WorkflowError::Install(error)))?;

        let target = InstallTarget {
            instance_id: instance.clone(),
            name: request.name,
            create_if_missing: true,
            game_directory: launcher_core::GAME_DIR.to_owned(),
            options,
            remote: request.remote.as_ref().map(remote_provenance),
            mode,
        };

        self.pack_event(
            operation,
            PackEventView::Started {
                stage: PackStage::Install,
                format: request.hint.clone(),
            },
        );
        let workflow = self.import_workflow();
        let mut events = self.modpack().installer.subscribe();
        let mut events_open = true;
        let mut throttle = ProgressThrottle::new();
        let mut future = Box::pin(workflow.install(&input, &target));
        loop {
            if token.is_cancelled() {
                self.pack_event(
                    operation,
                    PackEventView::Cancelled {
                        stage: PackStage::Install,
                    },
                );
                return Err(ApiError::new(
                    ApiErrorCode::Cancelled,
                    "pack install was cancelled",
                ));
            }
            tokio::select! {
                biased;
                () = token.cancelled() => {
                    self.pack_event(operation, PackEventView::Cancelled {
                        stage: PackStage::Install,
                    });
                    return Err(ApiError::new(ApiErrorCode::Cancelled, "pack install was cancelled"));
                }
                event = events.recv(), if events_open => {
                    match event {
                        Ok(event) => emit_install_progress(self, operation, &event, &mut throttle),
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            events_open = false;
                        }
                    }
                }
                result = &mut future => {
                    return match result {
                        Ok(outcome) => {
                            let view = PackInstallResult::from(outcome);
                            self.pack_event(operation, PackEventView::Finished {
                                stage: PackStage::Install,
                                artifacts: Some(view.artifacts as u64),
                                bytes: Some(view.bytes),
                                commit: None,
                                tag: None,
                            });
                            Ok(view)
                        }
                        Err(error) => {
                            let api = ApiError::from(error);
                            if api.code == ApiErrorCode::Cancelled {
                                self.pack_event(operation, PackEventView::Cancelled {
                                    stage: PackStage::Install,
                                });
                            } else {
                                self.emit_error(operation, &api);
                            }
                            Err(api)
                        }
                    };
                }
            }
        }
    }

    /// Stores a provider API key in the OS credential store.
    ///
    /// The value is wrapped in a zeroising [`credential_store::Secret`] before it
    /// crosses the crate boundary and is never returned, logged or written to a
    /// manifest. The CurseForge client reads `api_key:curseforge` on demand.
    pub async fn set_provider_api_key(
        &self,
        provider: &str,
        key: impl Into<String>,
    ) -> Result<(), ApiError> {
        let id = CredentialId::api_key(provider.to_owned()).map_err(|error| {
            ApiError::invalid(format!("invalid provider credential id: {error}"))
        })?;
        self.modpack()
            .credentials
            .set(&id, credential_store::Secret::new(key.into()))
            .await
            .map_err(|error| {
                ApiError::new(
                    ApiErrorCode::Authentication,
                    format!("could not store the provider key: {error}"),
                )
            })
    }

    /// Removes a stored provider key. A missing key is not an error.
    pub async fn remove_provider_api_key(&self, provider: &str) -> Result<(), ApiError> {
        let id = CredentialId::api_key(provider.to_owned()).map_err(|error| {
            ApiError::invalid(format!("invalid provider credential id: {error}"))
        })?;
        self.modpack()
            .credentials
            .delete(&id)
            .await
            .map_err(|error| {
                ApiError::new(
                    ApiErrorCode::Authentication,
                    format!("could not remove the provider key: {error}"),
                )
            })
    }

    /// Whether a provider key is present, without reading its value.
    pub async fn has_provider_api_key(&self, provider: &str) -> Result<bool, ApiError> {
        let id = CredentialId::api_key(provider.to_owned()).map_err(|error| {
            ApiError::invalid(format!("invalid provider credential id: {error}"))
        })?;
        match self.modpack().credentials.get(&id).await {
            Ok(secret) => Ok(secret.is_some()),
            Err(error) => Err(ApiError::new(
                ApiErrorCode::Authentication,
                format!("could not read the provider key status: {error}"),
            )),
        }
    }

    /// Attaches an instance to a remote pack release without installing anything.
    pub async fn attach_pack(
        &self,
        instance_id: &str,
        remote: PackRemoteLink,
    ) -> Result<(), ApiError> {
        let instance = InstanceId::parse(instance_id)?;
        let mode = parse_mode(&remote.mode)?;
        let manifest = self.inner.instances.get(&instance).await?;
        let paths = self.inner.instances.paths(&instance)?;
        let state = paths.state_dir().join("pack");
        create_dir_all(&state)?;
        let provenance = RemoteProvenance {
            provider: remote.provider.clone(),
            url: remote.url.clone(),
            reference: remote.reference.clone(),
            tag: remote.tag.clone(),
            channel: remote.channel.clone(),
            pack_version: manifest.pack.as_ref().map_or_else(
                || "unknown".to_owned(),
                |pack| pack.release.clone().unwrap_or_else(|| "unknown".to_owned()),
            ),
        };
        atomic_write_json(state.join(PROVENANCE_FILE), &provenance)?;
        let pack_id = remote
            .pack_id
            .clone()
            .or_else(|| manifest.pack.as_ref().map(|pack| pack.id.clone()))
            .ok_or_else(|| {
                ApiError::invalid(
                    "the instance has no pack id yet; install or import a pack before attaching it to a remote",
                )
            })?;
        self.inner
            .instances
            .set_pack(
                &instance,
                Some(PackLink {
                    id: pack_id,
                    release: remote.tag.clone(),
                    channel: remote.channel.clone(),
                    mode,
                }),
            )
            .await?;
        Ok(())
    }

    /// Stops following a remote. Installed content stays on disk.
    pub async fn detach_pack(&self, instance_id: &str) -> Result<(), ApiError> {
        let instance = InstanceId::parse(instance_id)?;
        self.inner.instances.set_pack(&instance, None).await?;
        let paths = self.inner.instances.paths(&instance)?;
        let provenance = paths.state_dir().join("pack").join(PROVENANCE_FILE);
        if provenance.is_file() {
            std::fs::remove_file(&provenance).map_err(|error| {
                ApiError::from(launcher_utils::UtilsError::io(&provenance, error))
            })?;
        }
        Ok(())
    }

    /// Writes an installed pack into another format.
    pub async fn export_pack(
        &self,
        instance_id: &str,
        format: &str,
        options: PackExportOptions,
    ) -> Result<PackExportResult, ApiError> {
        let instance = InstanceId::parse(instance_id)?;
        let format = format
            .parse::<FormatKind>()
            .map_err(|error| ApiError::invalid(error.to_string()))?;
        if !format.is_known() {
            return Err(ApiError::invalid("unknown export format"));
        }
        let exporter = self
            .modpack()
            .formats
            .exporter(format)
            .ok_or_else(|| ApiError::unsupported(format!("no exporter for `{format}`")))?;
        let operation = OperationId::new();
        self.pack_event(
            operation,
            PackEventView::Started {
                stage: PackStage::Export,
                format: Some(format.as_str().to_owned()),
            },
        );
        let resolved = self.resolved_pack(&instance, operation).await?;
        let (resolved, cleanup) = self.stage_embedded(resolved, operation).await?;
        let export_options = ExportOptions {
            fail_on_loss: options.fail_on_loss,
            include_embedded: options.include_embedded,
            target_side: parse_target_side(&options.target_side)?,
            destination: match options.destination {
                Some(path) => ExportDestination::Directory(path),
                None => ExportDestination::Bytes,
            },
            include_release_metadata: options.include_release_metadata,
            allow_existing_directory: options.allow_existing_directory,
        };
        let result = exporter.export(&resolved, export_options).await;
        if let Some(dir) = cleanup {
            let _ = remove_dir_all_retry(&dir);
        }
        match result {
            Ok(artifact) => {
                let view = PackExportResult::from_artifact(artifact);
                self.pack_event(
                    operation,
                    PackEventView::Finished {
                        stage: PackStage::Export,
                        artifacts: None,
                        bytes: view.bytes.as_ref().map(|bytes| bytes.len() as u64),
                        commit: None,
                        tag: None,
                    },
                );
                Ok(view)
            }
            Err(error) => {
                let api = ApiError::from(pack_workflow::WorkflowError::Format(error));
                self.emit_error(operation, &api);
                Err(api)
            }
        }
    }

    /// Checks the newest release of the instance's linked remote.
    pub async fn check_pack_updates(
        &self,
        instance_id: &str,
    ) -> Result<PackUpdateReview, ApiError> {
        self.check_pack_updates_with(instance_id, &PackSyncRequest::default())
            .await
    }

    /// Checks a specific selector/channel without applying anything.
    pub async fn check_pack_updates_with(
        &self,
        instance_id: &str,
        request: &PackSyncRequest,
    ) -> Result<PackUpdateReview, ApiError> {
        self.ensure_online()?;
        let instance = InstanceId::parse(instance_id)?;
        let operation = OperationId::new();
        self.pack_event(
            operation,
            PackEventView::Started {
                stage: PackStage::Sync,
                format: None,
            },
        );
        let (remote, selector) = self.pack_remote(&instance, request).await?;
        let mut check = UpdateCheckRequest::new(instance.clone(), remote, selector)
            .with_environment(parse_environment(&request.environment)?)
            .with_optional(request.include_optional);
        check.policy = pack_sync::SyncPolicy::default();
        let review = self.update_workflow().check(&check).await?;
        let view = update_review_view(&review);
        if !view.conflicts.is_empty() {
            self.pack_event(
                operation,
                PackEventView::Conflicts {
                    stage: PackStage::Sync,
                    count: view.conflicts.len() as u64,
                    paths: conflict_paths(&view.conflicts),
                },
            );
        }
        self.pack_event(
            operation,
            PackEventView::Ready {
                stage: PackStage::Sync,
                format: "remote".to_owned(),
                artifacts: view.actions as u64,
                overrides: view.overrides_changed as u64,
                download_bytes: view.download_bytes,
                unresolved: view.conflicts.len() as u64,
                ready: view.clean,
            },
        );
        Ok(view)
    }

    /// Applies the newest remote release, or reports it when `dry_run` is set.
    pub async fn sync_pack(
        &self,
        instance_id: &str,
        request: PackSyncRequest,
        cancellation: Option<CancelToken>,
    ) -> Result<PackSyncResult, ApiError> {
        self.ensure_online()?;
        let instance = InstanceId::parse(instance_id)?;
        let operation = OperationId::new();
        self.pack_event(
            operation,
            PackEventView::Started {
                stage: PackStage::Sync,
                format: None,
            },
        );
        let (remote, selector) = self.pack_remote(&instance, &request).await?;
        let check = UpdateCheckRequest::new(instance.clone(), remote, selector)
            .with_environment(parse_environment(&request.environment)?)
            .with_optional(request.include_optional);
        let review = self.update_workflow().check(&check).await?;
        let view = update_review_view(&review);
        if !view.conflicts.is_empty() {
            self.pack_event(
                operation,
                PackEventView::Conflicts {
                    stage: PackStage::Sync,
                    count: view.conflicts.len() as u64,
                    paths: conflict_paths(&view.conflicts),
                },
            );
            return Err(ApiError::new(
                ApiErrorCode::PackConflict,
                format!(
                    "the update has {} unresolved conflict(s); resolve them before syncing",
                    view.conflicts.len()
                ),
            ));
        }
        if request.dry_run || review.is_noop() {
            self.pack_event(
                operation,
                PackEventView::Ready {
                    stage: PackStage::Sync,
                    format: "remote".to_owned(),
                    artifacts: view.actions as u64,
                    overrides: view.overrides_changed as u64,
                    download_bytes: view.download_bytes,
                    unresolved: 0,
                    ready: true,
                },
            );
            let warning = if request.dry_run {
                "dry run: nothing was applied"
            } else {
                "the instance is already up to date"
            };
            return Ok(PackSyncResult {
                instance_id: instance.to_string(),
                pack_id: view.pack_id,
                from_version: view.current_version,
                to_version: view.target_version,
                lock_digest: review.release.digest_string(),
                applied: 0,
                bytes_downloaded: 0,
                bytes_removed: 0,
                run_id: String::new(),
                warnings: vec![warning.to_owned()],
            });
        }
        self.pack_event(
            operation,
            PackEventView::Progress {
                stage: PackStage::Sync,
                phase: "apply".to_owned(),
                done: 0,
                total: view.actions as u64,
                detail: Some(format!(
                    "{} -> {}",
                    view.current_version, view.target_version
                )),
            },
        );
        let plan = review.into_plan();
        match self
            .update_workflow()
            .apply_cancellable(plan, cancellation.unwrap_or_default())
            .await
        {
            Ok(outcome) => {
                let result = PackSyncResult {
                    instance_id: outcome.instance_id.to_string(),
                    pack_id: outcome.pack_id,
                    from_version: outcome.from_version.to_string(),
                    to_version: outcome.to_version.to_string(),
                    lock_digest: outcome.lock_digest,
                    applied: outcome.applied.len(),
                    bytes_downloaded: outcome.bytes_downloaded,
                    bytes_removed: outcome.bytes_removed,
                    run_id: outcome.run_id,
                    warnings: outcome.warnings,
                };
                self.pack_event(
                    operation,
                    PackEventView::Finished {
                        stage: PackStage::Sync,
                        artifacts: Some(result.applied as u64),
                        bytes: Some(result.bytes_downloaded),
                        commit: None,
                        tag: None,
                    },
                );
                Ok(result)
            }
            Err(error) => {
                let api = ApiError::from(error);
                if api.code == ApiErrorCode::Cancelled {
                    self.pack_event(
                        operation,
                        PackEventView::Cancelled {
                            stage: PackStage::Sync,
                        },
                    );
                } else {
                    self.emit_error(operation, &api);
                }
                Err(api)
            }
        }
    }

    /// Rolls the instance back to the newest saved release.
    pub async fn rollback_pack(
        &self,
        instance_id: &str,
        release: Option<String>,
    ) -> Result<PackSyncResult, ApiError> {
        self.rollback_pack_with(
            instance_id,
            PackRollbackRequest {
                release,
                environment: default_side(),
            },
        )
        .await
    }

    /// Rolls the instance back with explicit environment and release checks.
    pub async fn rollback_pack_with(
        &self,
        instance_id: &str,
        request: PackRollbackRequest,
    ) -> Result<PackSyncResult, ApiError> {
        let instance = InstanceId::parse(instance_id)?;
        let operation = OperationId::new();
        self.pack_event(
            operation,
            PackEventView::Started {
                stage: PackStage::Sync,
                format: None,
            },
        );
        if let Some(release) = &request.release {
            let paths = self.inner.instances.paths(&instance)?;
            let history_path = pack_workflow::pack_state_dir(paths.root()).join("history.json");
            let history: pack_workflow::PackStateHistory = if history_path.is_file() {
                read_json(&history_path)?
            } else {
                pack_workflow::PackStateHistory::default()
            };
            let newest = history.entries.last().ok_or_else(|| {
                ApiError::new(
                    ApiErrorCode::NotFound,
                    "the instance has no rollback history",
                )
            })?;
            let matches = newest
                .reference
                .as_deref()
                .is_some_and(|reference| reference == release)
                || newest.state.pack_version == *release;
            if !matches {
                return Err(ApiError::new(
                    ApiErrorCode::InvalidRequest,
                    format!(
                        "only the newest history entry can be restored; the newest is {}",
                        newest.state.pack_version
                    ),
                ));
            }
        }
        let options = RollbackOptions {
            environment: parse_environment(&request.environment)?,
            ..RollbackOptions::default()
        };
        let outcome = self
            .update_workflow()
            .rollback(&instance, options)
            .await
            .map_err(ApiError::from)?;
        let result = PackSyncResult {
            instance_id: outcome.instance_id.to_string(),
            pack_id: outcome.pack_id,
            from_version: outcome.from_version.to_string(),
            to_version: outcome.to_version.to_string(),
            lock_digest: outcome.lock_digest,
            applied: outcome.applied.len(),
            bytes_downloaded: outcome.bytes_downloaded,
            bytes_removed: outcome.bytes_removed,
            run_id: outcome.run_id,
            warnings: outcome.warnings,
        };
        self.pack_event(
            operation,
            PackEventView::Finished {
                stage: PackStage::Sync,
                artifacts: Some(result.applied as u64),
                bytes: Some(result.bytes_downloaded),
                commit: None,
                tag: None,
            },
        );
        Ok(result)
    }

    /// Builds and publishes a pack from an instance.
    pub async fn publish_pack(
        &self,
        request: PackPublishRequest,
    ) -> Result<PackPublished, ApiError> {
        self.ensure_online()?;
        let operation = OperationId::new();
        self.pack_event(
            operation,
            PackEventView::Started {
                stage: PackStage::Publish,
                format: None,
            },
        );
        let (plan, repository) = self.publish_plan(&request).await?;
        let preview = PackPublishPreview::from_preview(&plan.preview);
        if !preview.ready {
            self.pack_event(
                operation,
                PackEventView::Ready {
                    stage: PackStage::Publish,
                    format: "native".to_owned(),
                    artifacts: preview.files.len() as u64,
                    overrides: 0,
                    download_bytes: 0,
                    unresolved: (preview.unmatched.len() + preview.unresolved.len()) as u64,
                    ready: false,
                },
            );
            if request.dry_run {
                return Ok(PackPublished {
                    published: false,
                    repository: repository.full_name(),
                    commit: None,
                    tag: None,
                    release_url: None,
                    preview,
                });
            }
            return Err(ApiError::new(
                ApiErrorCode::PackConflict,
                format!(
                    "the publish plan is not ready: {} unmatched and {} unresolved file(s)",
                    preview.unmatched.len(),
                    preview.unresolved.len()
                ),
            ));
        }
        if request.dry_run {
            self.pack_event(
                operation,
                PackEventView::Ready {
                    stage: PackStage::Publish,
                    format: "native".to_owned(),
                    artifacts: preview.files.len() as u64,
                    overrides: 0,
                    download_bytes: 0,
                    unresolved: 0,
                    ready: true,
                },
            );
            return Ok(PackPublished {
                published: false,
                repository: repository.full_name(),
                commit: None,
                tag: None,
                release_url: None,
                preview,
            });
        }

        self.pack_event(
            operation,
            PackEventView::Progress {
                stage: PackStage::Publish,
                phase: "layout".to_owned(),
                done: 0,
                total: 1,
                detail: Some(repository.full_name()),
            },
        );
        let provider: Arc<dyn RepositoryProvider> = match repository.provider {
            RepositoryProviderKind::GitHub | RepositoryProviderKind::GitLab => {
                self.modpack().repositories.provider(repository.provider)
            }
            RepositoryProviderKind::GenericGit => {
                // Generic Git is a value on the services, so wrap a handle to it
                // through a small adapter that borrows the registry lifetime.
                return self
                    .publish_generic_git(&request, &plan, &repository, operation, preview)
                    .await;
            }
        };
        let author = CommitAuthor::new(request.author_name.clone(), request.author_email.clone());
        let mut publisher = Publisher::new(provider, repository.clone(), author.clone());
        if let Some(branch) = &repository_branch(&request.repository) {
            publisher = publisher.with_branch(branch.clone());
        }
        if request.force {
            publisher = publisher.with_force(true);
        }
        let options = PublishOptions {
            release: ReleaseSpec {
                tag: request.tag.clone(),
                body: request.release_body.clone(),
                ..ReleaseSpec::default()
            },
            commit_message: request.commit_message.clone(),
            ..PublishOptions::default()
        };
        let published = publisher.publish(&plan, &options).await?;
        let result = PackPublished {
            published: true,
            repository: repository.full_name(),
            commit: Some(published.commit),
            tag: published.tag,
            release_url: published.release_url.map(|url| url.to_string()),
            preview,
        };
        self.pack_event(
            operation,
            PackEventView::Finished {
                stage: PackStage::Publish,
                artifacts: Some(result.preview.files.len() as u64),
                bytes: Some(result.preview.size),
                commit: result.commit.clone(),
                tag: result.tag.clone(),
            },
        );
        Ok(result)
    }

    /// Preview only, no plan execution and no network writes.
    pub async fn preview_publish(
        &self,
        request: &PackPublishRequest,
    ) -> Result<PackPublishPreview, ApiError> {
        let (plan, _) = self.publish_plan(request).await?;
        Ok(PackPublishPreview::from_preview(&plan.preview))
    }

    /// Clones an upstream pack and compares it with an instance.
    pub async fn fork_pack(&self, request: PackForkRequest) -> Result<PackForkOutcome, ApiError> {
        self.ensure_online()?;
        let source = InstanceId::parse(&request.instance_id)?;
        let target = match &request.new_name {
            Some(name) => {
                let new_id = InstanceId::parse(&format!(
                    "fork-{}",
                    OperationId::new().to_string().replace('-', "")
                ))?;
                self.inner
                    .instances
                    .clone_instance(&source, new_id.clone(), Some(name.clone()))
                    .await?;
                new_id
            }
            None => source,
        };
        let comparison = self.compare_fork(&target, &request).await?;
        Ok(PackForkOutcome {
            instance_id: target.to_string(),
            comparison,
        })
    }

    /// Compares a fork instance with its upstream without changing anything.
    pub async fn compare_fork(
        &self,
        fork: &InstanceId,
        request: &PackForkRequest,
    ) -> Result<PackForkComparison, ApiError> {
        self.ensure_online()?;
        let paths = self.inner.instances.paths(fork)?;
        let state = load_installed_pack(paths.root(), fork)?;
        let manifest = self.pack_manifest_for(&state).await?;
        let mut upstream_source = UpstreamSource::new(request.upstream_url.clone());
        if let Some(branch) = &request.branch {
            upstream_source = upstream_source.with_branch(branch.clone());
        }
        let upstream = clone_upstream(self.modpack().git_cache.clone(), &upstream_source).await?;
        let comparison = compare_fork_locks(&manifest, &state.lock, &upstream)?;
        let state_dir = pack_workflow::pack_state_dir(paths.root());
        create_dir_all(&state_dir)?;
        atomic_write_json(state_dir.join(UPSTREAM_FILE), &comparison.record())?;
        Ok(fork_comparison_view(fork, &comparison))
    }

    /// Validates a local pack without installing it.
    pub async fn validate_pack(
        &self,
        path: impl Into<PathBuf>,
    ) -> Result<PackValidation, ApiError> {
        let path = path.into();
        let input = self.input_for(&path)?;
        let archive = inspect_archive(&path)?;
        let operation = OperationId::new();
        self.pack_event(
            operation,
            PackEventView::Started {
                stage: PackStage::Trust,
                format: None,
            },
        );
        let review = self
            .import_workflow()
            .review(&input, &ReviewOptions::default())
            .await;
        let mut result = match review {
            Ok(review) => {
                let view = review_view(&review);
                let workspace = review.workspace.clone();
                if workspace.starts_with(&self.modpack().staging_root) {
                    let _ = remove_dir_all_retry(&workspace);
                }
                PackValidation {
                    path: path.clone(),
                    format: view.format,
                    valid: true,
                    errors: Vec::new(),
                    warnings: view.warnings,
                    artifacts: view.artifacts,
                    overrides: view.overrides,
                    embedded: view.embedded,
                    download_bytes: view.download_bytes,
                    lock_digest: Some(view.lock_digest),
                    lock_stage: Some(view.lock_stage),
                    archive: archive.clone(),
                }
            }
            Err(error) => PackValidation {
                path: path.clone(),
                format: "unknown".to_owned(),
                valid: false,
                errors: vec![error.to_string()],
                warnings: Vec::new(),
                artifacts: 0,
                overrides: 0,
                embedded: 0,
                download_bytes: 0,
                lock_digest: None,
                lock_stage: None,
                archive: archive.clone(),
            },
        };
        if let Some(summary) = &archive
            && !summary.safe
        {
            result.valid = false;
            result.errors.extend(summary.violations.clone());
        }
        Ok(result)
    }

    /// Trust, signature and loss report for a local pack.
    pub async fn trust_report(
        &self,
        path: impl Into<PathBuf>,
    ) -> Result<PackTrustReport, ApiError> {
        let path = path.into();
        let input = self.input_for(&path)?;
        let archive = inspect_archive(&path)?;
        if let Some(summary) = &archive
            && !summary.safe
        {
            let mut warnings = summary.warnings.clone();
            warnings.extend(summary.violations.clone());
            return Ok(PackTrustReport {
                path,
                format: "unknown".to_owned(),
                level: "blocked".to_owned(),
                archive,
                signature: "not_provided".to_owned(),
                sources: Vec::new(),
                distribution_warnings: Vec::new(),
                loss: Vec::new(),
                warnings,
            });
        }
        let review = self
            .import_workflow()
            .review(&input, &ReviewOptions::default())
            .await?;
        let workspace = review.workspace.clone();
        let mut sources = Vec::new();
        let mut distribution_warnings = review.warnings.clone();
        for artifact in &review.pack.lock.artifacts {
            let kind = artifact.source.kind_tag().to_owned();
            let provider = pack_resolver::provider_id_for_source(&artifact.source)
                .as_str()
                .to_owned();
            let mut entry = PackSourceTrust {
                path: artifact.target.clone(),
                kind: kind.clone(),
                provider,
                host: None,
                decision: "provider".to_owned(),
                signature: "not_required".to_owned(),
                warnings: Vec::new(),
            };
            if let pack_core::ArtifactSource::Direct { url } = &artifact.source {
                entry.host = Url::parse(url)
                    .ok()
                    .and_then(|url| url.host_str().map(str::to_owned));
                match self.modpack().trust_policy.evaluate_str(
                    url,
                    pack_security::SourceKind::DirectHttp,
                    &self.modpack().trust_store,
                ) {
                    Ok(report) => {
                        entry.decision = match report.decision {
                            pack_security::TrustDecision::Trusted => "trusted",
                            pack_security::TrustDecision::Unknown => "unknown",
                        }
                        .to_owned();
                        entry.signature = signature_token(&report.signature);
                        entry.warnings = report
                            .warnings
                            .iter()
                            .map(|warning| warning.to_string())
                            .collect();
                        distribution_warnings.extend(entry.warnings.clone());
                    }
                    Err(violation) => {
                        entry.decision = "blocked".to_owned();
                        entry.warnings.push(violation.to_string());
                        distribution_warnings.push(format!("{}: {}", artifact.target, violation));
                    }
                }
            }
            if artifact
                .metadata
                .as_ref()
                .and_then(|meta| meta.license.as_deref())
                .is_none()
            {
                distribution_warnings.push(format!(
                    "{} has no license metadata; redistribution is unverified",
                    artifact.target
                ));
            }
            sources.push(entry);
        }
        if workspace.starts_with(&self.modpack().staging_root) {
            let _ = remove_dir_all_retry(&workspace);
        }
        let loss = self.format_loss_preview(&review.pack).await?;
        let mut warnings = review.warnings.clone();
        if let Some(summary) = &archive {
            warnings.extend(summary.warnings.clone());
            warnings.extend(summary.violations.clone());
        }
        let level = if archive.as_ref().is_some_and(|summary| !summary.safe)
            || sources.iter().any(|source| source.decision == "blocked")
        {
            "blocked"
        } else if !distribution_warnings.is_empty()
            || sources.iter().any(|source| source.decision == "unknown")
            || loss.iter().any(|format| format.level != "exact")
        {
            "warning"
        } else {
            "trusted"
        };
        Ok(PackTrustReport {
            path,
            format: review.format.as_str().to_owned(),
            level: level.to_owned(),
            archive,
            signature: "not_provided".to_owned(),
            sources,
            distribution_warnings,
            loss,
            warnings,
        })
    }

    /// Searches every requested provider.
    pub async fn search_projects(
        &self,
        request: PackSearchRequest,
    ) -> Result<PackSearchResults, ApiError> {
        self.ensure_online()?;
        if request.limit == 0 || request.limit > 100 {
            return Err(ApiError::invalid("limit must be between 1 and 100"));
        }
        let query = SearchQuery {
            text: request.query,
            game_version: request.game_version,
            loader: request.loader.as_deref().map(parse_loader).transpose()?,
            project_type: request
                .project_type
                .as_deref()
                .map(parse_project_type)
                .transpose()?,
            limit: request.limit,
        };
        let provider_ids = self.selected_providers(&request.providers)?;
        let mut projects = Vec::new();
        let mut failures = Vec::new();
        for id in provider_ids {
            let Some(provider) = self.modpack().providers.get(&id) else {
                failures.push(missing_provider(&id));
                continue;
            };
            match provider.search(&query).await {
                Ok(found) => projects.extend(found.iter().map(project_view)),
                Err(error) => failures.push(provider_failure(&error)),
            }
        }
        Ok(PackSearchResults { projects, failures })
    }

    /// One project by id or slug.
    pub async fn project(&self, provider: &str, id: &str) -> Result<PackProject, ApiError> {
        self.ensure_online()?;
        let provider = self.modpack().providers.get(provider).ok_or_else(|| {
            ApiError::not_found(format!("provider `{provider}` is not registered"))
        })?;
        let project = provider.project(id).await?;
        Ok(project_view(&project))
    }

    /// Versions of one project.
    pub async fn project_versions(
        &self,
        provider: &str,
        id: &str,
    ) -> Result<Vec<PackProjectVersion>, ApiError> {
        self.ensure_online()?;
        let provider = self.modpack().providers.get(provider).ok_or_else(|| {
            ApiError::not_found(format!("provider `{provider}` is not registered"))
        })?;
        let versions = provider
            .versions(&VersionQuery {
                project_id: id.to_owned(),
                game_version: None,
                loader: None,
            })
            .await?;
        Ok(versions.iter().map(version_view).collect())
    }

    /// Tag lists for the filter pickers.
    pub async fn tags(&self, request: PackTagRequest) -> Result<PackTags, ApiError> {
        self.ensure_online()?;
        let providers = self.selected_providers(&request.providers)?;
        let mut tags = Vec::new();
        let mut failures = Vec::new();
        for provider in providers {
            match provider.as_str() {
                "modrinth" => match request.kind {
                    PackTagKind::GameVersions => {
                        match self.modpack().modrinth.game_versions().await {
                            Ok(values) => tags.extend(values.into_iter().map(|value| PackTag {
                                provider: "modrinth".to_owned(),
                                id: value.version.clone(),
                                name: value.version,
                                category: Some(value.version_type),
                                project_types: Vec::new(),
                            })),
                            Err(error) => failures.push(provider_failure(
                                &pack_resolver::ProviderError::Network {
                                    provider: "modrinth".to_owned(),
                                    message: error.to_string(),
                                },
                            )),
                        }
                    }
                    PackTagKind::Loaders => match self.modpack().modrinth.loaders().await {
                        Ok(values) => tags.extend(values.into_iter().map(|value| PackTag {
                            provider: "modrinth".to_owned(),
                            id: value.name.clone(),
                            name: value.name,
                            category: None,
                            project_types: value.supported_project_types,
                        })),
                        Err(error) => failures.push(provider_failure(
                            &pack_resolver::ProviderError::Network {
                                provider: "modrinth".to_owned(),
                                message: error.to_string(),
                            },
                        )),
                    },
                    PackTagKind::Categories => match self.modpack().modrinth.categories().await {
                        Ok(values) => tags.extend(values.into_iter().map(|value| PackTag {
                            provider: "modrinth".to_owned(),
                            id: value.name.clone(),
                            name: value.name,
                            category: Some(value.header),
                            project_types: vec![value.project_type],
                        })),
                        Err(error) => failures.push(provider_failure(
                            &pack_resolver::ProviderError::Network {
                                provider: "modrinth".to_owned(),
                                message: error.to_string(),
                            },
                        )),
                    },
                },
                "curseforge" => match request.kind {
                    PackTagKind::Categories => match self.curseforge_categories().await {
                        Ok(values) => tags.extend(values.into_iter().map(|value| PackTag {
                            provider: "curseforge".to_owned(),
                            id: value.id.to_string(),
                            name: value.name,
                            category: value.class_id.map(|id| id.to_string()),
                            project_types: Vec::new(),
                        })),
                        Err(error) => failures.push(provider_failure(
                            &pack_resolver::ProviderError::Network {
                                provider: "curseforge".to_owned(),
                                message: error.to_string(),
                            },
                        )),
                    },
                    PackTagKind::GameVersions | PackTagKind::Loaders => {
                        failures.push(provider_failure(
                            &pack_resolver::ProviderError::Unsupported {
                                provider: "curseforge".to_owned(),
                                capability: "tag list",
                            },
                        ));
                    }
                },
                other => failures.push(missing_provider(other)),
            }
        }
        Ok(PackTags { tags, failures })
    }

    // -----------------------------------------------------------------
    // Internal helpers
    // -----------------------------------------------------------------

    async fn curseforge_categories(&self) -> Result<Vec<provider_curseforge::Category>, ApiError> {
        let game = self.modpack().curseforge.game_id().await.map_err(|error| {
            ApiError::from(pack_resolver::ProviderError::Network {
                provider: "curseforge".to_owned(),
                message: error.to_string(),
            })
        })?;
        self.modpack()
            .curseforge
            .categories(game, false)
            .await
            .map_err(|error| {
                ApiError::from(pack_resolver::ProviderError::Network {
                    provider: "curseforge".to_owned(),
                    message: error.to_string(),
                })
            })
    }

    fn selected_providers(&self, requested: &[String]) -> Result<Vec<String>, ApiError> {
        let ids: Vec<String> = if requested.is_empty() {
            vec!["modrinth".to_owned(), "curseforge".to_owned()]
        } else {
            requested.to_vec()
        };
        for id in &ids {
            ProviderId::new(id.clone()).map_err(|error| ApiError::invalid(error.to_string()))?;
        }
        Ok(ids)
    }

    async fn pack_remote(
        &self,
        instance: &InstanceId,
        request: &PackSyncRequest,
    ) -> Result<(Arc<dyn pack_workflow::PackRemote>, RemoteSelector), ApiError> {
        let paths = self.inner.instances.paths(instance)?;
        let provenance_path = paths.state_dir().join("pack").join(PROVENANCE_FILE);
        if !provenance_path.is_file() {
            return Err(ApiError::not_found(
                "the instance is not attached to a remote pack; import it from a repository or attach one first",
            ));
        }
        let provenance: RemoteProvenance = read_json(&provenance_path)?;
        let mut selector = parse_selector(&request.selector)?;
        if provenance.provider == "git" && matches!(selector, RemoteSelector::Latest) {
            // a local Git remote has no host release ordering, so "latest" means
            // the tag the instance was last attached to
            selector = RemoteSelector::Tag(provenance.tag.clone().ok_or_else(|| {
                ApiError::invalid("this Git remote has no tag; select a channel or an explicit tag")
            })?);
        }
        let remote: Arc<dyn pack_workflow::PackRemote> = match provenance.provider.as_str() {
            "github" | "gitlab" => {
                let url = Url::parse(&provenance.url).map_err(|error| {
                    ApiError::invalid(format!("invalid repository URL: {error}"))
                })?;
                let mut repository = RepositoryRef::from_git_url(url)?;
                if provenance.provider == "github" {
                    repository.provider = RepositoryProviderKind::GitHub;
                } else if provenance.provider == "gitlab" {
                    repository.provider = RepositoryProviderKind::GitLab;
                }
                let provider = self.modpack().repositories.provider(repository.provider);
                Arc::new(pack_workflow::RepositoryRemote::new(provider, repository))
            }
            "git" => {
                let mut remote = RemoteRef::new(&provenance.url).map_err(|error| {
                    self.modpack()
                        .repository_error(RepositoryProviderKind::GenericGit, error)
                })?;
                if let Some(branch) = &request.branch {
                    remote = remote.with_selector(RefSelector::branch(branch.clone()).map_err(
                        |error| {
                            self.modpack()
                                .repository_error(RepositoryProviderKind::GenericGit, error)
                        },
                    )?);
                }
                let cached = self
                    .modpack()
                    .generic_git
                    .cache
                    .ensure_cloned(
                        &remote,
                        self.modpack().credentials.as_ref(),
                        ClonePolicy::default(),
                    )
                    .await
                    .map_err(|error| {
                        self.modpack()
                            .repository_error(RepositoryProviderKind::GenericGit, error)
                    })?;
                Arc::new(pack_workflow::GitPackRemote::new(cached))
            }
            other => {
                return Err(ApiError::invalid(format!(
                    "remote provider `{other}` cannot be read as a pack repository"
                )));
            }
        };
        Ok((remote, selector))
    }

    async fn resolved_pack(
        &self,
        instance: &InstanceId,
        operation: OperationId,
    ) -> Result<ResolvedPack, ApiError> {
        let manifest = self.inner.instances.get(instance).await?;
        let paths = self.inner.instances.paths(instance)?;
        let game_dir = paths.game_dir_for(&manifest.paths.game_directory)?;
        let state = load_installed_pack(paths.root(), instance)?;
        let pack_manifest = self.pack_manifest_for(&state).await?;
        let mut overrides = pack_format_api::OverrideTrees::empty(&game_dir);
        for (entries, tree) in [
            (&state.lock.overrides.common, &mut overrides.common),
            (&state.lock.overrides.client, &mut overrides.client),
            (&state.lock.overrides.server, &mut overrides.server),
        ] {
            for entry in entries {
                tree.files.push(pack_format_api::PackFile {
                    path: entry.path.clone(),
                    size: entry.size,
                    hashes: entry.hashes.clone(),
                });
            }
        }
        let embedded = state
            .lock
            .artifacts
            .iter()
            .filter_map(|artifact| match &artifact.source {
                pack_core::ArtifactSource::Embedded { path } => {
                    Some(pack_format_api::EmbeddedFile {
                        path: path.clone(),
                        size: artifact.size,
                        hashes: artifact.hashes.clone(),
                        artifact_id: Some(artifact.id.clone()),
                    })
                }
                _ => None,
            })
            .collect();
        self.pack_event(
            operation,
            PackEventView::Progress {
                stage: PackStage::Export,
                phase: "resolve".to_owned(),
                done: 0,
                total: 1,
                detail: Some(state.lock.pack.version.to_string()),
            },
        );
        Ok(ResolvedPack {
            manifest: pack_manifest,
            lock: state.lock,
            overrides,
            embedded,
            repository_files: Vec::new(),
            content_root: game_dir,
        })
    }

    async fn pack_manifest_for(
        &self,
        state: &pack_install::InstalledPackState,
    ) -> Result<PackManifest, ApiError> {
        let releases = self.inner.db.pack_releases();
        let record = match &state.release_id {
            Some(id) => releases.get(id).await?,
            None => releases
                .list_for_pack(&state.pack_id)
                .await?
                .into_iter()
                .next(),
        };
        let record = record.ok_or_else(|| {
            ApiError::new(
                ApiErrorCode::NotFound,
                "the installed pack manifest is no longer recorded; reinstall the pack before exporting it",
            )
        })?;
        let json = record.manifest_json.ok_or_else(|| {
            ApiError::new(
                ApiErrorCode::NotFound,
                "the installed pack manifest was not stored for this release",
            )
        })?;
        serde_json::from_str(&json).map_err(ApiError::from)
    }

    async fn stage_embedded(
        &self,
        mut pack: ResolvedPack,
        operation: OperationId,
    ) -> Result<(ResolvedPack, Option<PathBuf>), ApiError> {
        if pack.embedded.is_empty() {
            return Ok((pack, None));
        }
        let root = self
            .modpack()
            .staging_root
            .join(format!("export-{}", operation.to_string().replace('-', "")));
        create_dir_all(&root)?;
        // An installed pack keeps embedded bytes at their artifact target, not at
        // the pack-relative source path. Prefer the source path when the caller
        // exports from an unpacked pack tree, then fall back to the target and CAS.
        let targets: BTreeMap<&str, &str> = pack
            .lock
            .artifacts
            .iter()
            .filter_map(|artifact| match &artifact.source {
                pack_core::ArtifactSource::Embedded { path } => {
                    Some((path.as_str(), artifact.target.as_str()))
                }
                _ => None,
            })
            .collect();
        for file in &pack.embedded {
            let mut candidates = vec![launcher_utils::safe_join(
                &pack.content_root,
                Path::new(&file.path),
            )?];
            if let Some(target) = targets.get(file.path.as_str()) {
                candidates.push(launcher_utils::safe_join(
                    &pack.content_root,
                    Path::new(target),
                )?);
            }
            let mut bytes = None;
            for candidate in candidates {
                if candidate.is_file() {
                    bytes = Some(std::fs::read(&candidate)?);
                    break;
                }
            }
            let bytes = match bytes {
                Some(bytes) => bytes,
                None => {
                    let sha256 = file.sha256().ok_or_else(|| {
                        ApiError::integrity(format!("embedded file `{}` has no SHA-256", file.path))
                    })?;
                    let hash = ContentHash::new(HashAlgorithm::Sha256, sha256)?;
                    let path = self.inner.storage.cas().path_for(&hash).await?;
                    std::fs::read(path)?
                }
            };
            if let Some(expected) = file.sha256() {
                let actual = launcher_utils::hash_reader(
                    HashAlgorithm::Sha256,
                    std::io::Cursor::new(&bytes),
                )
                .map_err(|error| {
                    ApiError::integrity(format!(
                        "could not hash embedded file `{}`: {error}",
                        file.path
                    ))
                })?;
                if actual != expected {
                    return Err(ApiError::integrity(format!(
                        "embedded file `{}` no longer matches its lock digest",
                        file.path
                    )));
                }
            }
            let destination = launcher_utils::safe_join(&root, Path::new(&file.path))?;
            if let Some(parent) = destination.parent() {
                create_dir_all(parent)?;
            }
            launcher_utils::atomic_write(&destination, &bytes)?;
        }
        pack.content_root = root.clone();
        Ok((pack, Some(root)))
    }

    async fn publish_plan(
        &self,
        request: &PackPublishRequest,
    ) -> Result<(PublishPlan, RepositoryRef), ApiError> {
        let instance = InstanceId::parse(&request.instance_id)?;
        let manifest = self.inner.instances.get(&instance).await?;
        let paths = self.inner.instances.paths(&instance)?;
        let game_dir = paths.game_dir_for(&manifest.paths.game_directory)?;
        let scan = scan_game_dir(&game_dir, &ScanOptions::default())?;
        let modrinth: Arc<dyn pack_publish::ModrinthLookup> =
            Arc::clone(&self.modpack().modrinth) as Arc<dyn pack_publish::ModrinthLookup>;
        let curseforge: Arc<dyn pack_publish::CurseForgeLookup> =
            Arc::clone(&self.modpack().curseforge) as Arc<dyn pack_publish::CurseForgeLookup>;
        let match_options = MatchOptions {
            modrinth: Some(modrinth),
            curseforge: Some(curseforge),
            curseforge_assignments: request
                .curseforge_files
                .iter()
                .map(|(path, value)| {
                    (
                        path.clone(),
                        pack_publish::CurseForgeAssignment {
                            project_id: value.project_id,
                            file_id: value.file_id,
                        },
                    )
                })
                .collect(),
            decisions: request
                .decisions
                .iter()
                .map(|(path, decision)| (path.clone(), unmatched_decision(decision)))
                .collect(),
            max_embedded_bytes: request
                .max_embedded_bytes
                .unwrap_or(pack_publish::matching::DEFAULT_MAX_EMBEDDED_BYTES),
        };
        let matches = match_files(&scan, &match_options).await?;
        let version = Version::parse(&request.version)
            .map_err(|error| ApiError::invalid(format!("invalid pack version: {error}")))?;
        let pack_id: pack_core::PackId = request
            .pack_id
            .parse()
            .map_err(|error: pack_core::PackError| ApiError::invalid(error.to_string()))?;
        let mut identity = PublishIdentity::from_instance(&manifest, pack_id, version)?;
        identity.name = request.name.clone();
        identity.summary = request.summary.clone();
        identity.description = request.description.clone();
        identity.authors = request.authors.clone();
        identity.license = request.license.clone();
        identity.channel = parse_channel(&request.channel)?;
        let plan = build_plan(&scan, &matches, &PlanOptions::new(identity))?;
        let repository = self.publish_repository(&request.repository)?;
        Ok((plan, repository))
    }

    fn publish_repository(
        &self,
        target: &PackPublishRepository,
    ) -> Result<RepositoryRef, ApiError> {
        let provider = match target.provider.as_str() {
            "github" => RepositoryProviderKind::GitHub,
            "gitlab" => RepositoryProviderKind::GitLab,
            "git" | "generic-git" => RepositoryProviderKind::GenericGit,
            other => {
                return Err(ApiError::invalid(format!(
                    "unknown publish provider `{other}`"
                )));
            }
        };
        if let Some(url) = &target.url {
            let url = Url::parse(url)
                .map_err(|error| ApiError::invalid(format!("invalid repository URL: {error}")))?;
            let mut repository = RepositoryRef::from_git_url(url)?;
            repository.provider = provider;
            repository.validate()?;
            return Ok(repository);
        }
        let owner = target
            .owner
            .as_deref()
            .ok_or_else(|| ApiError::invalid("publishing needs an owner or a full URL"))?;
        let name = target
            .name
            .as_deref()
            .ok_or_else(|| ApiError::invalid("publishing needs a repository name or a full URL"))?;
        Ok(match provider {
            RepositoryProviderKind::GitHub => RepositoryRef::github(owner, name)?,
            RepositoryProviderKind::GitLab => RepositoryRef::gitlab(owner, name)?,
            RepositoryProviderKind::GenericGit => {
                return Err(ApiError::invalid(
                    "a generic Git target needs the full clone URL",
                ));
            }
        })
    }

    async fn publish_generic_git(
        &self,
        request: &PackPublishRequest,
        plan: &PublishPlan,
        repository: &RepositoryRef,
        operation: OperationId,
        preview: PackPublishPreview,
    ) -> Result<PackPublished, ApiError> {
        let author = CommitAuthor::new(request.author_name.clone(), request.author_email.clone());
        let mut publisher = Publisher::new(
            Arc::new(GenericGitHandle(Arc::clone(&self.modpack().generic_git))),
            repository.clone(),
            author,
        );
        if let Some(branch) = &request.repository.branch {
            publisher = publisher.with_branch(branch.clone());
        }
        if request.force {
            publisher = publisher.with_force(true);
        }
        let options = PublishOptions {
            release: ReleaseSpec {
                tag: request.tag.clone(),
                body: request.release_body.clone(),
                ..ReleaseSpec::default()
            },
            commit_message: request.commit_message.clone(),
            ..PublishOptions::default()
        };
        let published = publisher.publish(plan, &options).await?;
        self.pack_event(
            operation,
            PackEventView::Finished {
                stage: PackStage::Publish,
                artifacts: Some(preview.files.len() as u64),
                bytes: Some(preview.size),
                commit: Some(published.commit.clone()),
                tag: published.tag.clone(),
            },
        );
        Ok(PackPublished {
            published: true,
            repository: repository.full_name(),
            commit: Some(published.commit),
            tag: published.tag,
            release_url: None,
            preview,
        })
    }

    async fn format_loss_preview(
        &self,
        pack: &pack_format_api::NormalizedPack,
    ) -> Result<Vec<PackFormatLoss>, ApiError> {
        let mut out = Vec::new();
        let sources: BTreeSet<&'static str> = pack
            .lock
            .artifacts
            .iter()
            .map(|artifact| artifact.source.kind_tag())
            .collect();
        for exporter in self.modpack().formats.exporters() {
            let capabilities = exporter.capabilities().await;
            let format = exporter.format();
            if !format.is_known() {
                continue;
            }
            let mut report = LossReport::new();
            for source in &sources {
                if !source_supported(&capabilities, source) {
                    report.push(FormatLossEntry::field(
                        pack_format_api::LossLevel::Unsupported,
                        format!("sources.{source}"),
                        format!("{format} cannot reference `{source}` sources"),
                    ));
                }
            }
            if !pack.overrides.client.files.is_empty() && !capabilities.overrides.client.is_usable()
            {
                report.push(FormatLossEntry::field(
                    pack_format_api::LossLevel::Unsupported,
                    "overrides.client",
                    format!("{format} cannot carry a client override layer"),
                ));
            }
            if !pack.overrides.server.files.is_empty() && !capabilities.overrides.server.is_usable()
            {
                report.push(FormatLossEntry::field(
                    pack_format_api::LossLevel::Unsupported,
                    "overrides.server",
                    format!("{format} cannot carry a server override layer"),
                ));
            }
            if !pack.embedded.is_empty() && !capabilities.embedded_files.is_usable() {
                report.push(FormatLossEntry::field(
                    pack_format_api::LossLevel::Unsupported,
                    "embedded",
                    format!("{format} cannot carry embedded files"),
                ));
            }
            out.push(PackFormatLoss {
                format: format.as_str().to_owned(),
                level: report.level().as_str().to_owned(),
                entries: loss_entries(&report),
            });
        }
        Ok(out)
    }
}

fn source_supported(capabilities: &FormatCapabilities, source: &str) -> bool {
    let capability: &Capability = match source {
        "modrinth" => &capabilities.provider_sources.modrinth,
        "curseforge" => &capabilities.provider_sources.curseforge,
        "direct" => &capabilities.provider_sources.direct,
        "git" => &capabilities.provider_sources.git,
        "artifact_store" | "artifact-store" => &capabilities.provider_sources.artifact_store,
        "embedded" => &capabilities.provider_sources.embedded,
        _ => return true,
    };
    capability.is_usable()
}

/// Newtype that lets the facade keep one owned generic-Git provider behind an
/// `Arc<dyn RepositoryProvider>` for `pack-publish`.
struct GenericGitHandle(Arc<GenericGitProvider>);

#[async_trait]
impl RepositoryProvider for GenericGitHandle {
    fn provider(&self) -> RepositoryProviderKind {
        RepositoryProviderKind::GenericGit
    }

    async fn inspect(&self, repository: &RepositoryRef) -> RepositoryResult<RepositoryInfo> {
        self.0.inspect(repository).await
    }

    async fn branches(&self, repository: &RepositoryRef) -> RepositoryResult<Vec<BranchInfo>> {
        self.0.branches(repository).await
    }

    async fn tags(&self, repository: &RepositoryRef) -> RepositoryResult<Vec<TagInfo>> {
        self.0.tags(repository).await
    }

    async fn fetch_release(
        &self,
        repository: &RepositoryRef,
        selector: ReleaseSelector,
    ) -> RepositoryResult<PackReleaseInfo> {
        self.0.fetch_release(repository, selector).await
    }

    async fn publish(&self, request: &PublishRequest) -> RepositoryResult<PublishedRelease> {
        self.0.publish(request).await
    }

    async fn read_file(
        &self,
        repository: &RepositoryRef,
        path: &str,
        reference: Option<&str>,
    ) -> RepositoryResult<repository_api::FileContent> {
        self.0.read_file(repository, path, reference).await
    }
}

// ---------------------------------------------------------------------------
// Small conversions
// ---------------------------------------------------------------------------

fn detection_view(result: &pack_format_api::DetectionResult) -> PackDetection {
    PackDetection {
        format: result.format.as_str().to_owned(),
        confidence: result.confidence,
        confident: result.is_confident(),
        evidence: result
            .evidence
            .iter()
            .map(|evidence| PackDetectionEvidence {
                code: evidence.code.clone(),
                detail: evidence.detail.clone(),
                weight: evidence.weight,
            })
            .collect(),
    }
}

fn review_view(review: &pack_workflow::ImportReview) -> PackImportReview {
    let pack = &review.pack;
    let loader = pack
        .lock
        .runtime
        .loader
        .as_ref()
        .map(|loader| (loader.loader_type.to_string(), loader.version.clone()));
    PackImportReview {
        format: review.format.as_str().to_owned(),
        detections: review.detections.iter().map(detection_view).collect(),
        pack_id: pack.lock.pack.id.to_string(),
        pack_version: pack.lock.pack.version.to_string(),
        name: pack.manifest.name.clone(),
        game_version: pack.lock.runtime.game.version.clone(),
        loader: loader.as_ref().map(|(kind, _)| kind.clone()),
        loader_version: loader.map(|(_, version)| version),
        artifacts: pack.lock.artifacts.len(),
        overrides: pack.overrides.all_files().count(),
        embedded: pack.embedded.len(),
        download_bytes: review.download_bytes,
        lock_digest: pack_core::digest::compute(&pack.lock)
            .map(|digest| digest.to_string())
            .unwrap_or_default(),
        lock_stage: pack.lock.stage.as_str().to_owned(),
        unresolved_providers: review
            .unresolved_providers
            .iter()
            .map(|file| PackUnresolvedFile {
                artifact: file.artifact.clone(),
                target: file.target.clone(),
                provider: file.provider.clone(),
                project: file.project.clone(),
                file: file.file.clone(),
                reason: file.reason.clone(),
            })
            .collect(),
        warnings: review.warnings.clone(),
        self_contained: review.is_self_contained(),
        loss: PackImportLoss {
            draft_lock: review.loss.draft_lock,
            provider_only_artifacts: review.loss.provider_only_artifacts,
            embedded_files: review.loss.embedded_files,
            repository_files: review.loss.repository_files,
            override_files: review.loss.override_files,
            warnings: review.loss.warnings.clone(),
        },
        trust: PackImportTrust {
            format: review.trust.format.as_str().to_owned(),
            origin: review
                .trust
                .origin
                .as_ref()
                .map(|origin| origin.kind.as_str().to_owned()),
            hashed_artifacts: review.trust.hashed_artifacts,
            unhashed_artifacts: review.trust.unhashed_artifacts,
            local_content_verified: review.trust.local_content_verified,
            warnings: review.trust.warnings.clone(),
        },
    }
}

fn project_view(project: &pack_resolver::ProjectSummary) -> PackProject {
    PackProject {
        provider: project.provider.to_string(),
        project_id: project.project_id.clone(),
        slug: project.slug.clone(),
        title: project.title.clone(),
        project_type: project.project_type.as_str().to_owned(),
        authors: project.authors.clone(),
        license: project.license.clone(),
        project_url: project.project_url.clone(),
        game_versions: project.game_versions.clone(),
        loaders: project
            .loaders
            .iter()
            .map(|loader| loader.as_str().to_owned())
            .collect(),
    }
}

fn version_view(version: &pack_resolver::VersionSummary) -> PackProjectVersion {
    PackProjectVersion {
        provider: version.provider.to_string(),
        project_id: version.project_id.clone(),
        version_id: version.version_id.clone(),
        version_number: version.version_number.clone(),
        channel: version.channel.as_str().to_owned(),
        game_versions: version.game_versions.clone(),
        loaders: version
            .loaders
            .iter()
            .map(|loader| loader.as_str().to_owned())
            .collect(),
        dependencies: version
            .dependencies
            .iter()
            .map(|dependency| PackVersionDependency {
                project_id: dependency.project_id.clone(),
                version_id: dependency.version_id.clone(),
                kind: match dependency.kind {
                    pack_resolver::ProviderDependencyKind::Required => "required",
                    pack_resolver::ProviderDependencyKind::Optional => "optional",
                    pack_resolver::ProviderDependencyKind::Incompatible => "incompatible",
                    pack_resolver::ProviderDependencyKind::Embedded => "embedded",
                }
                .to_owned(),
            })
            .collect(),
        files: version
            .files
            .iter()
            .map(|file| PackVersionFile {
                file_id: file.file_id.clone(),
                filename: file.filename.clone(),
                size: file.size,
                sha1: file.hashes.sha1.clone(),
                sha256: file.hashes.sha256.clone(),
                distribution_allowed: file.distribution_allowed,
            })
            .collect(),
    }
}

fn update_review_view(review: &pack_workflow::UpdateReview) -> PackUpdateReview {
    PackUpdateReview {
        instance_id: review.instance_id.to_string(),
        pack_id: review.pack_id.clone(),
        current_version: review.current_version.to_string(),
        target_version: review.target_version.to_string(),
        target_reference: review.target_reference.clone(),
        channel: review.channel.as_ref().map(ToString::to_string),
        artifacts_added: review.diff.artifacts.added.len(),
        artifacts_removed: review.diff.artifacts.removed.len(),
        artifacts_updated: review.diff.artifacts.updated.len(),
        runtime_changes: review.diff.runtime.len(),
        overrides_changed: review.diff.overrides.added.len()
            + review.diff.overrides.removed.len()
            + review.diff.overrides.updated.len(),
        actions: review.summary.total,
        download: review.summary.download,
        replace: review.summary.replace,
        delete: review.summary.delete,
        merge: review.summary.merge,
        download_bytes: review.download_bytes,
        bytes_to_remove: review.summary.bytes_to_remove,
        breaking: review.breaking.iter().map(breaking_token).collect(),
        conflicts: review
            .conflicts
            .iter()
            .map(|conflict| PackConflict {
                path: conflict.path.clone(),
                policy: conflict.policy.as_str().to_owned(),
                strategy: conflict.strategy.as_str().to_owned(),
                reason: conflict.reason.summary().to_owned(),
                hunks: conflict.hunks,
            })
            .collect(),
        pending_merges: review.pending_merges.clone(),
        noop: review.is_noop(),
        clean: review.is_clean(),
    }
}

fn side_token(side: pack_core::Side) -> String {
    match side {
        pack_core::Side::Client => "client",
        pack_core::Side::Server => "server",
        pack_core::Side::Both => "both",
        pack_core::Side::Optional(_) => "optional",
    }
    .to_owned()
}

fn breaking_token(change: &pack_diff::BreakingChange) -> String {
    use pack_diff::BreakingChange;
    match change {
        BreakingChange::MinecraftLine { .. } => "minecraft_line",
        BreakingChange::LoaderFamily { .. } => "loader_family",
        BreakingChange::LoaderLine { .. } => "loader_line",
        BreakingChange::JavaMajorIncrease { .. } => "java_major_increase",
        BreakingChange::RemovedRequiredMod { .. } => "removed_required_mod",
        BreakingChange::SideNarrowed { .. } => "side_narrowed",
        BreakingChange::RemovedOverride { .. } => "removed_override",
    }
    .to_owned()
}

fn conflict_paths(conflicts: &[PackConflict]) -> Vec<String> {
    conflicts
        .iter()
        .take(MAX_CONFLICT_PATHS)
        .map(|conflict| conflict.path.clone())
        .collect()
}

fn fork_comparison_view(fork: &InstanceId, comparison: &ForkComparison) -> PackForkComparison {
    PackForkComparison {
        instance_id: fork.to_string(),
        upstream: comparison.upstream.repository.clone(),
        commit: comparison.upstream.commit.clone(),
        upstream_digest: comparison.upstream_digest.to_string(),
        local_digest: comparison.local_digest.to_string(),
        equivalent: comparison.equivalent,
        added_artifacts: comparison.diff.artifacts.added.len(),
        removed_artifacts: comparison.diff.artifacts.removed.len(),
        changed_artifacts: comparison.diff.artifacts.updated.len(),
        changed_overrides: comparison.diff.overrides.added.len()
            + comparison.diff.overrides.removed.len()
            + comparison.diff.overrides.updated.len(),
        changelog: comparison.changelog.clone(),
        markdown: comparison.markdown.clone(),
    }
}

fn emit_install_progress(
    launcher: &Launcher,
    operation: OperationId,
    event: &PackInstallEvent,
    throttle: &mut ProgressThrottle,
) {
    let view = match event {
        PackInstallEvent::Started { .. } => PackEventView::Progress {
            stage: PackStage::Install,
            phase: "start".to_owned(),
            done: 0,
            total: 0,
            detail: None,
        },
        PackInstallEvent::Resumed { .. } => PackEventView::Progress {
            stage: PackStage::Install,
            phase: "resume".to_owned(),
            done: 0,
            total: 0,
            detail: None,
        },
        PackInstallEvent::PlanReady {
            artifacts,
            download_bytes,
        } => PackEventView::Ready {
            stage: PackStage::Install,
            format: "pack".to_owned(),
            artifacts: *artifacts as u64,
            overrides: 0,
            download_bytes: *download_bytes,
            unresolved: 0,
            ready: true,
        },
        PackInstallEvent::BaseReady { .. } => PackEventView::Progress {
            stage: PackStage::Install,
            phase: "base".to_owned(),
            done: 0,
            total: 0,
            detail: None,
        },
        PackInstallEvent::ArtifactProgress { done, total, .. } => PackEventView::Progress {
            stage: PackStage::Install,
            phase: "artifact".to_owned(),
            done: *done as u64,
            total: *total as u64,
            detail: None,
        },
        PackInstallEvent::LockFinalized { .. } => PackEventView::Progress {
            stage: PackStage::Install,
            phase: "lock".to_owned(),
            done: 0,
            total: 0,
            detail: None,
        },
        PackInstallEvent::Staged { files } => PackEventView::Progress {
            stage: PackStage::Install,
            phase: "stage".to_owned(),
            done: *files as u64,
            total: *files as u64,
            detail: None,
        },
        PackInstallEvent::Committed { .. } => PackEventView::Progress {
            stage: PackStage::Install,
            phase: "commit".to_owned(),
            done: 1,
            total: 1,
            detail: None,
        },
        PackInstallEvent::Repaired { files } => PackEventView::Progress {
            stage: PackStage::Install,
            phase: "repair".to_owned(),
            done: *files as u64,
            total: *files as u64,
            detail: None,
        },
        PackInstallEvent::Cancelled { .. } => {
            launcher.pack_event(
                operation,
                PackEventView::Cancelled {
                    stage: PackStage::Install,
                },
            );
            return;
        }
        PackInstallEvent::Failed { message, .. } => {
            launcher.pack_event(
                operation,
                PackEventView::Progress {
                    stage: PackStage::Install,
                    phase: "failed".to_owned(),
                    done: 0,
                    total: 0,
                    detail: Some(crate::error::scrub_text(message.clone())),
                },
            );
            return;
        }
    };
    if let Some((key, fraction)) = view.progress_key()
        && !throttle.should_emit(&key, fraction)
    {
        return;
    }
    launcher.pack_event(operation, view);
}

fn parse_environment(value: &str) -> Result<Environment, ApiError> {
    match value {
        "client" => Ok(Environment::Client),
        "server" => Ok(Environment::Server),
        other => Err(ApiError::invalid(format!("unknown environment `{other}`"))),
    }
}

fn parse_mode(value: &str) -> Result<PackMode, ApiError> {
    match value {
        "snapshot" => Ok(PackMode::Snapshot),
        "track" => Ok(PackMode::Track),
        "auto_update" | "auto-update" | "autoupdate" => Ok(PackMode::AutoUpdate),
        other => Err(ApiError::invalid(format!("unknown pack mode `{other}`"))),
    }
}

fn parse_channel(value: &str) -> Result<ReleaseChannel, ApiError> {
    value
        .parse()
        .map_err(|error| ApiError::invalid(format!("invalid release channel: {error}")))
}

fn parse_selector(value: &str) -> Result<RemoteSelector, ApiError> {
    if value == "latest" {
        return Ok(RemoteSelector::Latest);
    }
    if let Some(tag) = value.strip_prefix("tag:") {
        if tag.is_empty() {
            return Err(ApiError::invalid("tag selector is empty"));
        }
        return Ok(RemoteSelector::Tag(tag.to_owned()));
    }
    Ok(RemoteSelector::Channel(parse_channel(value)?))
}

fn parse_target_side(value: &str) -> Result<TargetSide, ApiError> {
    match value {
        "both" => Ok(TargetSide::Both),
        "client" => Ok(TargetSide::Client),
        "server" => Ok(TargetSide::Server),
        other => Err(ApiError::invalid(format!("unknown target side `{other}`"))),
    }
}

fn parse_loader(value: &str) -> Result<pack_core::LoaderType, ApiError> {
    value
        .parse()
        .map_err(|error: pack_core::PackError| ApiError::invalid(error.to_string()))
}

fn parse_project_type(value: &str) -> Result<pack_resolver::ProjectType, ApiError> {
    match value {
        "mod" => Ok(pack_resolver::ProjectType::Mod),
        "resourcepack" | "resource_pack" => Ok(pack_resolver::ProjectType::ResourcePack),
        "shaderpack" | "shader_pack" => Ok(pack_resolver::ProjectType::ShaderPack),
        "datapack" | "data_pack" => Ok(pack_resolver::ProjectType::Datapack),
        "modpack" | "mod_pack" => Ok(pack_resolver::ProjectType::Modpack),
        "other" => Ok(pack_resolver::ProjectType::Other),
        other => Err(ApiError::invalid(format!("unknown project type `{other}`"))),
    }
}

fn remote_provenance(remote: &PackRemoteLink) -> RemoteProvenance {
    RemoteProvenance {
        provider: remote.provider.clone(),
        url: remote.url.clone(),
        reference: remote.reference.clone(),
        tag: remote.tag.clone(),
        channel: remote.channel.clone(),
        pack_version: "unknown".to_owned(),
    }
}

fn unmatched_decision(decision: &PackUnmatchedDecision) -> UnmatchedDecision {
    match decision {
        PackUnmatchedDecision::Embed { consent } => UnmatchedDecision::Embed { consent: *consent },
        PackUnmatchedDecision::Direct { url } => UnmatchedDecision::Direct { url: url.clone() },
        PackUnmatchedDecision::Exclude => UnmatchedDecision::Exclude,
    }
}

fn repository_branch(target: &PackPublishRepository) -> Option<String> {
    target.branch.clone()
}

fn missing_provider(id: &str) -> PackProviderFailure {
    PackProviderFailure {
        provider: id.to_owned(),
        code: "provider_not_registered".to_owned(),
        message: format!("provider `{id}` is not registered"),
        retryable: false,
    }
}

fn provider_failure(error: &pack_resolver::ProviderError) -> PackProviderFailure {
    PackProviderFailure {
        provider: match error {
            pack_resolver::ProviderError::AuthRequired { provider }
            | pack_resolver::ProviderError::NotFound { provider, .. }
            | pack_resolver::ProviderError::DistributionDenied { provider, .. }
            | pack_resolver::ProviderError::Network { provider, .. }
            | pack_resolver::ProviderError::InvalidResponse { provider, .. }
            | pack_resolver::ProviderError::Unsupported { provider, .. } => provider.clone(),
            pack_resolver::ProviderError::RateLimited { provider, .. } => provider.clone(),
            _ => "unknown".to_owned(),
        },
        code: error.code().to_owned(),
        message: error.to_string(),
        retryable: matches!(
            error,
            pack_resolver::ProviderError::Network { .. }
                | pack_resolver::ProviderError::RateLimited { .. }
        ),
    }
}

fn signature_token(status: &pack_security::SignatureStatus) -> String {
    match status {
        pack_security::SignatureStatus::NotRequired => "not_required".to_owned(),
        pack_security::SignatureStatus::Verified { .. } => "verified".to_owned(),
    }
}

fn inspect_archive(path: &Path) -> Result<Option<PackArchiveSummary>, ApiError> {
    if path.is_dir() {
        return Ok(None);
    }
    let report = pack_security::inspect_path(path, &ArchiveLimits::default())?;
    Ok(Some(PackArchiveSummary {
        safe: report.is_safe(),
        entries: report.entries.len(),
        violations: report.violations.iter().map(ToString::to_string).collect(),
        warnings: report.warnings.iter().map(ToString::to_string).collect(),
    }))
}

fn load_installed_pack(
    instance_root: &Path,
    instance: &InstanceId,
) -> Result<pack_install::InstalledPackState, ApiError> {
    let path = pack_workflow::installed_state_path(instance_root);
    if !path.is_file() {
        return Err(ApiError::new(
            ApiErrorCode::NotFound,
            format!(
                "instance `{instance}` has no installed pack state at {}",
                path.display()
            ),
        ));
    }
    read_json(&path).map_err(ApiError::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proxied_config() -> LauncherConfig {
        let mut config = LauncherConfig::default();
        config.network.proxy = Some("socks5h://127.0.0.1:1080".to_owned());
        config
    }

    #[test]
    fn provider_and_repository_configs_forward_the_launcher_proxy() {
        let config = proxied_config();

        let modrinth = modrinth_config(&config);
        assert_eq!(modrinth.proxy.as_deref(), Some("socks5h://127.0.0.1:1080"));
        // constructing the real provider client proves the forwarded config is
        // accepted, not just a struct field we happened to set
        provider_modrinth::ModrinthClient::new(modrinth).expect("Modrinth client with proxy");

        assert_eq!(
            curseforge_config(&config).proxy.as_deref(),
            Some("socks5h://127.0.0.1:1080")
        );
        assert_eq!(
            direct_http_config(&config).proxy.as_deref(),
            Some("socks5h://127.0.0.1:1080")
        );
        assert_eq!(
            artifact_store_config(&config).proxy.as_deref(),
            Some("socks5h://127.0.0.1:1080")
        );
        assert_eq!(
            github_config(&config).proxy.as_deref(),
            Some("socks5h://127.0.0.1:1080")
        );
        assert_eq!(
            gitlab_config(&config).proxy.as_deref(),
            Some("socks5h://127.0.0.1:1080")
        );
    }

    #[test]
    fn store_proxy_stays_when_the_launcher_proxy_is_empty() {
        let mut config = LauncherConfig::default();
        config.modpack.artifact_stores.proxy = Some("http://store-proxy:8080".to_owned());
        assert_eq!(
            artifact_store_config(&config).proxy.as_deref(),
            Some("http://store-proxy:8080")
        );
    }

    #[test]
    fn git_config_defaults_to_automatic_and_forwards_http_proxies() {
        assert!(git_config(&LauncherConfig::default()).is_automatic());

        let mut config = LauncherConfig::default();
        config.network.proxy = Some("http://127.0.0.1:3128".to_owned());
        let git = git_config(&config);
        assert!(!git.is_automatic());
        assert_eq!(
            git.proxy_endpoint().as_deref(),
            Some("http://127.0.0.1:3128")
        );
    }

    #[test]
    fn git_config_falls_back_to_automatic_for_endpoints_libgit2_cannot_use() {
        for proxy in [
            "socks5h://127.0.0.1:1080",
            "http://proxy-user:proxy-secret@proxy.example:8080",
        ] {
            let mut config = LauncherConfig::default();
            config.network.proxy = Some(proxy.to_owned());
            let git = git_config(&config);
            assert!(git.is_automatic(), "{proxy} must fall back to automatic");
            assert_eq!(git.proxy(), None);
            assert!(!format!("{git:?}").contains("proxy-secret"), "{proxy}");
        }
    }

    #[test]
    fn the_publish_writer_uses_the_configured_proxy() {
        let temp = tempfile::tempdir().expect("temp dir");
        let mut config = LauncherConfig::default();
        config.network.proxy = Some("http://127.0.0.1:3128".to_owned());
        let provider = GenericGitProvider::new(
            RepositoryCache::with_config(temp.path().join("cache"), git_config(&config)),
            temp.path().join("publish"),
            Arc::new(credential_store::MemoryStore::new()),
        );

        let writer = provider
            .writer_for_publish(&temp.path().join("work"), "main")
            .expect("writer");
        assert_eq!(
            writer.config().proxy_endpoint().as_deref(),
            Some("http://127.0.0.1:3128")
        );
        assert!(!format!("{provider:?}").contains("127.0.0.1:3128/"));
    }
}
