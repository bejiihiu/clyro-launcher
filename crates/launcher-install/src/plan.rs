//! Serializable, deterministic installation plans.
//!
//! A plan is the contract between planning and execution: it names every file,
//! every digest, the asset index, the Java requirement and the ordered steps.
//! Execution never re-resolves metadata, so a persisted plan keeps working
//! offline and after a restart. Versions are pinned strings here, never labels.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use launcher_core::{GameChannel, InstanceId, LoaderId, RuntimeStrategy};
use launcher_metadata::{Library, LibraryDownloads, VersionJson};
use launcher_resolver::{LibrarySource, MergedVersion};
use launcher_storage::StorageCategory;
use launcher_utils::{ContentHash, HashAlgorithm, validate_relative_path};
use serde::{Deserialize, Serialize};

use crate::assets::{PlanAssetLayout, PlannedAssets};
use crate::error::InstallError;

/// Schema version written into every plan.
pub const PLAN_SCHEMA_VERSION: u32 = 1;

/// Version id, channel and nothing floating.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GameRef {
    /// Exact Minecraft version string.
    pub version: String,
    /// Release channel from the manifest.
    #[serde(default)]
    pub channel: GameChannel,
}

/// Pinned loader selection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoaderRef {
    /// Loader id.
    pub id: LoaderId,
    /// Exact loader version.
    pub version: String,
}

/// Java selection recorded by the plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedRuntime {
    /// Managed, system or custom.
    pub strategy: RuntimeStrategy,
    /// Required Java major version.
    pub java_major: u16,
    /// Absolute custom executable, when the strategy is custom.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_path: Option<String>,
    /// Mojang runtime component, when metadata names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub component: Option<String>,
    /// Platform string from metadata, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
}

impl PlannedRuntime {
    /// Convert back into the instance manifest's runtime selection.
    pub fn to_spec(&self) -> launcher_core::RuntimeSpec {
        launcher_core::RuntimeSpec {
            strategy: self.strategy,
            java_major: self.java_major,
            custom_path: self.custom_path.clone(),
        }
    }
}

/// Explicit consent and hard bounds for installer processors.
///
/// Forge and NeoForge installers describe third-party Java programs. The default is
/// deny: a plan that needs processors cannot execute until the caller records consent
/// here. The knobs are persisted with the plan so a resume keeps the same policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessorConsent {
    /// Consent decision. `false` turns every processor step into a typed consent error.
    pub enabled: bool,
    /// Whether processor JVMs may use the network. Best effort, see the policy docs.
    #[serde(default)]
    pub allow_network: bool,
    /// Wall-clock cap for one processor.
    #[serde(default = "default_processor_runtime_secs")]
    pub max_runtime_secs: u64,
    /// JVM heap cap in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_memory_bytes: Option<u64>,
}

const fn default_processor_runtime_secs() -> u64 {
    crate::processor::DEFAULT_MAX_RUNTIME.as_secs()
}

impl Default for ProcessorConsent {
    fn default() -> Self {
        Self {
            enabled: false,
            allow_network: false,
            max_runtime_secs: default_processor_runtime_secs(),
            max_memory_bytes: None,
        }
    }
}

/// Where a stored profile lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileKind {
    /// Mojang's own version document.
    Vanilla,
    /// A loader profile derived from a vanilla version.
    Derived,
}

impl ProfileKind {
    /// Storage kind for the version tree.
    pub const fn storage_kind(self) -> launcher_storage::VersionKind {
        match self {
            Self::Vanilla => launcher_storage::VersionKind::Vanilla,
            Self::Derived => launcher_storage::VersionKind::Derived,
        }
    }
}

/// The flattened version document written into the version store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedProfile {
    /// Version id used by the launcher.
    pub id: String,
    /// Vanilla or derived.
    pub kind: ProfileKind,
    /// Loader id for derived profiles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader: Option<String>,
    /// Where the document came from.
    pub source: String,
    /// Self-contained version JSON with inheritance flattened away.
    pub raw_json: String,
}

/// Stable reference to the installed profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileRef {
    /// Profile id.
    pub id: String,
    /// Vanilla or derived.
    pub kind: ProfileKind,
    /// Loader id for derived profiles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader: Option<String>,
    /// Document source.
    pub source: String,
    /// SHA-256 of the stored raw JSON.
    pub sha256: PlannedHash,
}

/// The launcher-visible logging configuration installed beside a version.
///
/// Minecraft publishes `logging.client.file` (normally a log4j2 XML) plus a JVM
/// argument template such as `-Dlog4j.configurationFile=${path}`. The launcher
/// downloads the file during install and records where it landed, because the
/// launch side must pass the argument with the real local path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedLogging {
    /// Published id from `logging.client.file` (the file name in practice).
    pub id: String,
    /// Argument template with `${path}`.
    pub argument: String,
    /// Path relative to the versions root, `/` separated.
    pub relative_path: String,
    /// Digest of the published file.
    pub hash: PlannedHash,
}

/// Logging configuration as written into instance state.
///
/// This is the launch-facing form: the absolute path is resolved at commit time,
/// and the template is kept so the read side can fill it exactly like Mojang does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeLogging {
    /// Published id.
    pub id: String,
    /// Argument template with `${path}`.
    pub argument: String,
    /// Absolute local path of the installed file.
    pub path: String,
    /// Path relative to the versions root, `/` separated.
    pub relative_path: String,
    /// Digest of the installed file.
    pub hash: PlannedHash,
}

/// A loader installer jar a processor step needs at execution time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedInstaller {
    /// Loader id (`forge`, `neoforge`).
    pub loader: String,
    /// Path relative to the installers storage root, `/` separated.
    pub relative_path: String,
    /// SHA-1 of the installer jar as published by Maven.
    pub sha1: PlannedHash,
    /// Full Maven version (`1.20.1-47.4.10`, `21.1.268`).
    pub maven_version: String,
}

/// A jar that only exists inside the installer's `maven/` tree.
///
/// These are extracted from the validated installer into the global libraries
/// tree, never downloaded. 1.12.2's forge jar and several legacy launch
/// libraries are published this way only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedEmbeddedLibrary {
    /// Stable id used by the extraction step.
    pub id: String,
    /// Maven path under the libraries root, `/` separated.
    pub relative_path: String,
    /// Digest declared or computed from the installer entry.
    pub sha1: PlannedHash,
    /// Declared size, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

/// Which storage category receives an artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanCategory {
    /// Global Maven-shaped libraries tree.
    Libraries,
    /// Global asset objects/indexes tree.
    Assets,
    /// Global version profile tree.
    Versions,
    /// Content-addressed object store (used for the disk estimate).
    Objects,
}

impl PlanCategory {
    /// Stable text form.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Libraries => "libraries",
            Self::Assets => "assets",
            Self::Versions => "versions",
            Self::Objects => "objects",
        }
    }

    /// Storage category that serves this plan category.
    pub const fn storage_category(self) -> StorageCategory {
        match self {
            Self::Libraries => StorageCategory::Libraries,
            Self::Assets => StorageCategory::Assets,
            Self::Versions => StorageCategory::Versions,
            Self::Objects => StorageCategory::Objects,
        }
    }
}

/// What an artifact is used for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactRole {
    /// Client jar.
    Client,
    /// Server jar.
    Server,
    /// Launch classpath library.
    Library,
    /// Native jar for the target platform.
    Native,
    /// Asset index document.
    AssetIndex,
    /// Logging configuration file (`logging.client.file`).
    Logging,
}

impl ArtifactRole {
    /// Stable text form.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Client => "client",
            Self::Server => "server",
            Self::Library => "library",
            Self::Native => "native",
            Self::AssetIndex => "asset-index",
            Self::Logging => "logging",
        }
    }
}

/// Scheduling class for a planned download.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanPriority {
    /// Needed before any later step can run.
    Critical,
    /// Regular libraries and natives.
    Normal,
    /// Assets and optional prefetch.
    Background,
}

impl PlanPriority {
    /// Map onto the download manager's scheduling class.
    pub const fn download_priority(self) -> launcher_download::DownloadPriority {
        match self {
            Self::Critical => launcher_download::DownloadPriority::Critical,
            Self::Normal => launcher_download::DownloadPriority::Normal,
            Self::Background => launcher_download::DownloadPriority::Background,
        }
    }
}

/// One digest carried by a plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedHash {
    /// Digest algorithm.
    pub algorithm: HashAlgorithm,
    /// Lowercase hex digest.
    pub hex: String,
}

impl PlannedHash {
    /// Build a validated hash.
    pub fn new(algorithm: HashAlgorithm, hex: impl AsRef<str>) -> Result<Self, InstallError> {
        let hash = ContentHash::new(algorithm, hex.as_ref())
            .map_err(|error| InstallError::request(format!("invalid planned hash: {error}")))?;
        Ok(Self {
            algorithm: hash.algorithm,
            hex: hash.hex,
        })
    }

    /// Convert to the shared content hash type.
    pub fn to_content_hash(&self) -> Result<ContentHash, InstallError> {
        ContentHash::new(self.algorithm, &self.hex)
            .map_err(|error| InstallError::request(format!("invalid planned hash: {error}")))
    }

    /// `algorithm:hex`.
    pub fn prefixed(&self) -> String {
        format!("{}:{}", self.algorithm, self.hex)
    }
}

/// A Maven sidecar used to verify an artifact that ships no inline digest.
///
/// The sidecar body is a single lowercase hex digest. The engine fetches it before
/// the artifact, verifies the download against it and then records our own SHA-256
/// as the content identity. The digest is deliberately not copied into the plan:
/// it is external, mutable metadata, and a persisted plan must not pretend it is
/// immutable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedSidecar {
    /// Digest algorithm the sidecar carries.
    pub algorithm: HashAlgorithm,
    /// Absolute HTTP(S) URL of the sidecar file.
    pub url: String,
}

impl PlannedSidecar {
    /// Validate the sidecar URL.
    fn validate(&self, artifact: &str) -> Result<(), InstallError> {
        let url = self.url.trim();
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(InstallError::request(format!(
                "sidecar url for `{artifact}` is not http(s)"
            )));
        }
        if url.chars().any(char::is_control) || url.chars().any(char::is_whitespace) {
            return Err(InstallError::request(format!(
                "sidecar url for `{artifact}` contains whitespace or control characters"
            )));
        }
        Ok(())
    }
}

/// Native extraction exclusions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractSpec {
    /// Path prefixes that must not be extracted.
    #[serde(default)]
    pub excludes: Vec<String>,
}

/// Execution knobs persisted with the plan so a resume keeps the same policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanExecution {
    /// Maximum transfers kept in flight by the step layer.
    pub concurrency: u8,
    /// Re-hash existing files before skipping them.
    pub verify_existing: bool,
    /// Free space kept untouched on every target volume.
    pub reserve_bytes: u64,
    /// Processor consent and bounds.
    #[serde(default)]
    pub processors: ProcessorConsent,
    /// Absolute Java executable used to run installer processors.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processor_java: Option<String>,
}

impl Default for PlanExecution {
    fn default() -> Self {
        Self {
            concurrency: 4,
            verify_existing: true,
            reserve_bytes: crate::engine::DEFAULT_RESERVE_BYTES,
            processors: ProcessorConsent::default(),
            processor_java: None,
        }
    }
}

/// One downloadable file in the plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedArtifact {
    /// Stable id used by steps (`library:<relative path>`).
    pub id: String,
    /// What the file is for.
    pub role: ArtifactRole,
    /// Destination category.
    pub category: PlanCategory,
    /// Destination path relative to the category root, `/` separated.
    pub relative_path: String,
    /// Absolute HTTP(S) URL.
    pub url: String,
    /// Expected size, when metadata publishes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// Every digest the source gave us; at least one is required unless a sidecar
    /// is present.
    pub hashes: Vec<PlannedHash>,
    /// Maven sidecar used when the source publishes no inline digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidecar: Option<PlannedSidecar>,
    /// Scheduling class.
    pub priority: PlanPriority,
    /// Native extraction rules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extract: Option<ExtractSpec>,
}

impl PlannedArtifact {
    /// The strongest digest available (SHA-256, then SHA-1, then the rest).
    pub fn primary_hash(&self) -> Option<&PlannedHash> {
        self.hashes
            .iter()
            .find(|hash| hash.algorithm == HashAlgorithm::Sha256)
            .or_else(|| {
                self.hashes
                    .iter()
                    .find(|hash| hash.algorithm == HashAlgorithm::Sha1)
            })
            .or_else(|| self.hashes.first())
    }

    fn validate(&self) -> Result<(), InstallError> {
        if self.id.trim().is_empty() {
            return Err(InstallError::request("planned artifact id is empty"));
        }
        validate_relative_path(Path::new(&self.relative_path)).map_err(|error| {
            InstallError::request(format!(
                "planned path `{}` is unsafe: {error}",
                self.relative_path
            ))
        })?;
        let url = self.url.trim();
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(InstallError::request(format!(
                "planned url for `{}` is not http(s)",
                self.id
            )));
        }
        if url.chars().any(char::is_control) || url.chars().any(char::is_whitespace) {
            return Err(InstallError::request(format!(
                "planned url for `{}` contains whitespace or control characters",
                self.id
            )));
        }
        if self.hashes.is_empty() && self.sidecar.is_none() {
            return Err(InstallError::request(format!(
                "planned artifact `{}` has no digest",
                self.id
            )));
        }
        if let Some(sidecar) = &self.sidecar {
            if !self.hashes.is_empty() {
                return Err(InstallError::request(format!(
                    "planned artifact `{}` has both inline digests and a sidecar",
                    self.id
                )));
            }
            sidecar.validate(&self.id)?;
        }
        for hash in &self.hashes {
            hash.to_content_hash()?;
        }
        Ok(())
    }
}

/// Ordered work for one installation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum InstallStep {
    /// Fetch one planned artifact.
    Download {
        /// Artifact id.
        artifact: String,
    },
    /// Fetch every object of the asset index.
    DownloadAssets {
        /// Index id.
        index_id: String,
    },
    /// Extract native jars to prove they are usable and path-safe.
    ExtractNatives {
        /// Native artifact ids.
        artifacts: Vec<String>,
    },
    /// Write the flattened version document into the version store.
    WriteVersionProfile {
        /// Profile id.
        profile_id: String,
    },
    /// Extract installer-embedded jars into the libraries tree.
    ExtractInstallerLibraries {
        /// Planned embedded library ids.
        libraries: Vec<String>,
    },
    /// Apply a loader profile overlay.
    ApplyProfile {
        /// Loader id.
        loader: String,
    },
    /// Run one Forge/NeoForge processor.
    RunProcessor {
        /// Processor id.
        processor: String,
    },
    /// Re-hash every installed artifact.
    Verify {
        /// Artifact ids.
        artifacts: Vec<String>,
        /// Also verify every asset object.
        include_assets: bool,
    },
    /// Commit the staged instance state as a new generation.
    Commit {
        /// Generation being produced.
        generation: u64,
    },
}

impl InstallStep {
    /// Stable step name for events and DB rows.
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Download { .. } => "download",
            Self::DownloadAssets { .. } => "download_assets",
            Self::ExtractNatives { .. } => "extract_natives",
            Self::WriteVersionProfile { .. } => "write_version_profile",
            Self::ExtractInstallerLibraries { .. } => "extract_installer_libraries",
            Self::ApplyProfile { .. } => "apply_profile",
            Self::RunProcessor { .. } => "run_processor",
            Self::Verify { .. } => "verify",
            Self::Commit { .. } => "commit",
        }
    }
}

/// Everything the executor needs, persisted as one JSON document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallPlan {
    /// Plan schema version.
    pub schema_version: u32,
    /// Instance this plan belongs to.
    pub instance_id: InstanceId,
    /// Generation the commit will produce.
    pub generation: u64,
    /// Game version.
    pub game: GameRef,
    /// Loader, when one is used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader: Option<LoaderRef>,
    /// Client or server.
    pub side: crate::request::InstallSide,
    /// Java requirement.
    pub runtime: PlannedRuntime,
    /// Execution policy snapshotted from the request.
    pub execution: PlanExecution,
    /// Flattened profile document.
    pub profile: PlannedProfile,
    /// Loader installer jar, when processor steps need it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installer: Option<PlannedInstaller>,
    /// Logging configuration, when the version publishes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logging: Option<PlannedLogging>,
    /// Installer-embedded jars to extract into the libraries tree.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub embedded_libraries: Vec<PlannedEmbeddedLibrary>,
    /// Every non-asset-object file.
    pub artifacts: Vec<PlannedArtifact>,
    /// Asset index and objects, when the side needs them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assets_index: Option<PlannedAssets>,
    /// Ordered steps.
    pub steps: Vec<InstallStep>,
    /// Conservative total for the disk preflight.
    pub estimated_disk_bytes: u64,
    /// Per-category estimate used by the preflight.
    pub estimated_by_category: BTreeMap<PlanCategory, u64>,
}

impl InstallPlan {
    /// Recompute both disk estimates from the artifact list.
    pub fn refresh_estimates(&mut self) {
        let mut by_category: BTreeMap<PlanCategory, u64> = BTreeMap::new();
        let mut total = 0u64;
        for artifact in &self.artifacts {
            let size = artifact.size.unwrap_or(0);
            total = total.saturating_add(size);
            *by_category.entry(artifact.category).or_default() += size;
        }
        for library in &self.embedded_libraries {
            let size = library.size.unwrap_or(0);
            total = total.saturating_add(size);
            *by_category.entry(PlanCategory::Libraries).or_default() += size;
        }
        if let Some(assets) = &self.assets_index {
            total = total.saturating_add(assets.total_size);
            *by_category.entry(PlanCategory::Assets).or_default() += assets.total_size;
        }
        by_category.insert(PlanCategory::Objects, total);
        self.estimated_by_category = by_category;
        self.estimated_disk_bytes = self
            .estimated_by_category
            .values()
            .fold(0u64, |acc, value| acc.saturating_add(*value));
    }

    /// Validate a plan read from the database or built by an adapter.
    pub fn validate(&self) -> Result<(), InstallError> {
        if self.schema_version != PLAN_SCHEMA_VERSION {
            return Err(InstallError::unsupported(format!(
                "plan schema {} (this build writes {})",
                self.schema_version, PLAN_SCHEMA_VERSION
            )));
        }
        if self.generation == 0 {
            return Err(InstallError::request("plan generation must be positive"));
        }
        self.game.validate()?;
        if let Some(loader) = &self.loader {
            if loader.id == LoaderId::Vanilla {
                return Err(InstallError::request(
                    "plan loader must be `None` for vanilla",
                ));
            }
            crate::request::validate_exact_label("loader version", &loader.version, 128)?;
        }
        if self.profile.id.trim().is_empty() {
            return Err(InstallError::request("plan profile id is empty"));
        }
        if self.execution.concurrency == 0 || self.execution.concurrency > 64 {
            return Err(InstallError::request(
                "plan execution concurrency must be between 1 and 64",
            ));
        }
        if self.profile.raw_json.trim().is_empty() {
            return Err(InstallError::request("plan profile json is empty"));
        }
        // the profile must at least parse as a JSON object; storage::versions will
        // re-check before writing it
        let profile: serde_json::Value = serde_json::from_str(&self.profile.raw_json)
            .map_err(|error| InstallError::request(format!("profile json is invalid: {error}")))?;
        if !profile.is_object() {
            return Err(InstallError::request("profile json is not an object"));
        }
        if self.artifacts.is_empty() {
            return Err(InstallError::request("plan has no artifacts"));
        }
        if self.execution.processors.max_runtime_secs == 0 {
            return Err(InstallError::request(
                "processor runtime limit must be positive",
            ));
        }
        if let Some(java) = &self.execution.processor_java {
            let path = Path::new(java);
            if !path.is_absolute() {
                return Err(InstallError::request(
                    "processor java executable must be an absolute path",
                ));
            }
            if java.contains('\0') {
                return Err(InstallError::request(
                    "processor java executable contains a NUL byte",
                ));
            }
        }
        if let Some(logging) = &self.logging {
            if logging.id.trim().is_empty() {
                return Err(InstallError::request("planned logging id is empty"));
            }
            if logging.argument.trim().is_empty() {
                return Err(InstallError::request("planned logging argument is empty"));
            }
            validate_relative_path(Path::new(&logging.relative_path)).map_err(|error| {
                InstallError::request(format!(
                    "planned logging path `{}` is unsafe: {error}",
                    logging.relative_path
                ))
            })?;
            logging.hash.to_content_hash()?;
        }
        if let Some(installer) = &self.installer {
            if installer.loader.trim().is_empty() {
                return Err(InstallError::request("planned installer loader is empty"));
            }
            validate_relative_path(Path::new(&installer.relative_path)).map_err(|error| {
                InstallError::request(format!(
                    "planned installer path `{}` is unsafe: {error}",
                    installer.relative_path
                ))
            })?;
            installer.sha1.to_content_hash()?;
        }

        let mut embedded = BTreeSet::new();
        for library in &self.embedded_libraries {
            if library.id.trim().is_empty() {
                return Err(InstallError::request("embedded library id is empty"));
            }
            validate_relative_path(Path::new(&library.relative_path)).map_err(|error| {
                InstallError::request(format!(
                    "embedded library path `{}` is unsafe: {error}",
                    library.relative_path
                ))
            })?;
            if library.sha1.algorithm != HashAlgorithm::Sha1 {
                return Err(InstallError::request("embedded library digests are SHA-1"));
            }
            library.sha1.to_content_hash()?;
            if !embedded.insert(library.id.as_str()) {
                return Err(InstallError::request(format!(
                    "duplicate embedded library id `{}`",
                    library.id
                )));
            }
        }
        if !self.embedded_libraries.is_empty() && self.installer.is_none() {
            return Err(InstallError::request(
                "embedded libraries need the installer jar path",
            ));
        }
        if self.needs_processors() && self.installer.is_none() {
            return Err(InstallError::request(
                "processor steps need the installer jar path",
            ));
        }

        let mut ids = BTreeSet::new();
        for artifact in &self.artifacts {
            artifact.validate()?;
            if !ids.insert(artifact.id.as_str()) {
                return Err(InstallError::request(format!(
                    "duplicate planned artifact id `{}`",
                    artifact.id
                )));
            }
        }
        if let Some(assets) = &self.assets_index {
            assets.validate()?;
        }

        let mut downloaded = BTreeSet::new();
        for step in &self.steps {
            match step {
                InstallStep::Download { artifact } => {
                    if !ids.contains(artifact.as_str()) {
                        return Err(InstallError::request(format!(
                            "download step references unknown artifact `{artifact}`"
                        )));
                    }
                    downloaded.insert(artifact.as_str());
                }
                InstallStep::DownloadAssets { index_id } => {
                    let Some(assets) = &self.assets_index else {
                        return Err(InstallError::request(
                            "download_assets step exists without an asset plan",
                        ));
                    };
                    if assets.index_id != *index_id {
                        return Err(InstallError::request(format!(
                            "download_assets index `{index_id}` does not match `{}`",
                            assets.index_id
                        )));
                    }
                }
                InstallStep::ExtractNatives { artifacts } => {
                    for id in artifacts {
                        let artifact = self.artifacts.iter().find(|item| item.id == *id);
                        match artifact {
                            Some(artifact) if artifact.role == ArtifactRole::Native => {}
                            _ => {
                                return Err(InstallError::request(format!(
                                    "extract step references non-native artifact `{id}`"
                                )));
                            }
                        }
                    }
                }
                InstallStep::WriteVersionProfile { profile_id } => {
                    if *profile_id != self.profile.id {
                        return Err(InstallError::request(format!(
                            "profile step `{profile_id}` does not match `{}`",
                            self.profile.id
                        )));
                    }
                }
                InstallStep::ExtractInstallerLibraries { libraries } => {
                    for id in libraries {
                        if !embedded.contains(id.as_str()) {
                            return Err(InstallError::request(format!(
                                "extract step references unknown embedded library `{id}`"
                            )));
                        }
                    }
                }
                InstallStep::ApplyProfile { .. } => {}
                InstallStep::RunProcessor { processor } => {
                    if processor_index(processor).is_none() {
                        return Err(InstallError::request(format!(
                            "processor step `{processor}` has no numeric index"
                        )));
                    }
                }
                InstallStep::Verify { artifacts, .. } => {
                    for id in artifacts {
                        if !ids.contains(id.as_str()) {
                            return Err(InstallError::request(format!(
                                "verify step references unknown artifact `{id}`"
                            )));
                        }
                    }
                }
                InstallStep::Commit { generation } => {
                    if *generation != self.generation {
                        return Err(InstallError::request(format!(
                            "commit generation `{generation}` does not match plan generation `{}`",
                            self.generation
                        )));
                    }
                }
            }
        }

        for artifact in &self.artifacts {
            if !downloaded.contains(artifact.id.as_str()) {
                return Err(InstallError::request(format!(
                    "artifact `{}` has no download step",
                    artifact.id
                )));
            }
        }
        if !self.embedded_libraries.is_empty() {
            let extracted: BTreeSet<&str> = self
                .steps
                .iter()
                .filter_map(|step| match step {
                    InstallStep::ExtractInstallerLibraries { libraries } => Some(libraries),
                    _ => None,
                })
                .flatten()
                .map(String::as_str)
                .collect();
            for library in &self.embedded_libraries {
                if !extracted.contains(library.id.as_str()) {
                    return Err(InstallError::request(format!(
                        "embedded library `{}` has no extraction step",
                        library.id
                    )));
                }
            }
        }
        if self.needs_processors()
            && self.execution.processors.enabled
            && self.execution.processor_java.is_none()
        {
            return Err(InstallError::request(
                "processor steps need a java executable in the plan",
            ));
        }
        if !matches!(
            self.steps.last(),
            Some(InstallStep::Commit { generation }) if *generation == self.generation
        ) {
            return Err(InstallError::request("plan must end with its commit step"));
        }
        if let Some(assets) = &self.assets_index
            && !assets.is_empty()
            && !self
                .steps
                .iter()
                .any(|step| matches!(step, InstallStep::DownloadAssets { .. }))
        {
            return Err(InstallError::request(
                "plan has asset objects but no download_assets step",
            ));
        }
        Ok(())
    }

    /// Serialize for `installations.plan_json`.
    pub fn to_json(&self) -> Result<String, InstallError> {
        self.validate()?;
        serde_json::to_string(self)
            .map_err(|error| InstallError::request(format!("plan serialization failed: {error}")))
    }

    /// Parse a persisted plan and validate it before execution.
    pub fn from_json(text: &str) -> Result<Self, InstallError> {
        let plan: Self = serde_json::from_str(text)
            .map_err(|error| InstallError::request(format!("stored plan is invalid: {error}")))?;
        plan.validate()?;
        Ok(plan)
    }

    /// Find one artifact by id.
    pub fn artifact(&self, id: &str) -> Option<&PlannedArtifact> {
        self.artifacts.iter().find(|artifact| artifact.id == id)
    }

    /// Every artifact id in deterministic order.
    pub fn artifact_ids(&self) -> Vec<String> {
        self.artifacts
            .iter()
            .map(|artifact| artifact.id.clone())
            .collect()
    }

    /// Whether the plan runs any installer processor.
    pub fn needs_processors(&self) -> bool {
        self.steps
            .iter()
            .any(|step| matches!(step, InstallStep::RunProcessor { .. }))
    }
}

/// Numeric installer index encoded in a [`InstallStep::RunProcessor`] value.
///
/// Adapters write `<loader>:<index>`; the suffix is the position in the
/// installer's \`processors\` array, which stays stable across sides.
pub fn processor_index(value: &str) -> Option<usize> {
    let (_, index) = value.rsplit_once(':')?;
    index.parse().ok()
}

/// Build the step value for one processor index.
pub fn processor_step_name(loader: &str, index: usize) -> String {
    format!("{loader}:{index}")
}

/// Runtime profile written to `state/runtime.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeProfile {
    /// Profile schema.
    pub schema_version: u32,
    /// Strategy the instance follows.
    pub strategy: RuntimeStrategy,
    /// Required Java major version.
    pub java_major: u16,
    /// Absolute custom executable, when the strategy is custom.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_path: Option<String>,
    /// Mojang component, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub component: Option<String>,
    /// Platform string, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    /// Selected runtime id, when the runtime manager has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_runtime: Option<String>,
    /// Logging configuration the launch side must pass to the JVM.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logging: Option<RuntimeLogging>,
}

impl RuntimeProfile {
    /// Build the profile from a planned runtime.
    pub fn from_plan(runtime: &PlannedRuntime) -> Self {
        Self {
            schema_version: 1,
            strategy: runtime.strategy,
            java_major: runtime.java_major,
            custom_path: runtime.custom_path.clone(),
            component: runtime.component.clone(),
            platform: runtime.platform.clone(),
            selected_runtime: None,
            logging: None,
        }
    }
}

/// The instance-local record of what a committed generation contains.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstalledState {
    /// Schema version.
    pub schema_version: u32,
    /// Installation attempt that produced this generation.
    pub installation_id: String,
    /// Instance id.
    pub instance_id: String,
    /// Committed generation.
    pub generation: u64,
    /// Game version and channel.
    pub game: GameRef,
    /// Loader, when used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader: Option<LoaderRef>,
    /// Java requirement.
    pub runtime: PlannedRuntime,
    /// Installed profile reference.
    pub profile: ProfileRef,
    /// Asset index id, when the side uses assets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assets_index: Option<String>,
    /// Asset layout, when the side uses assets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assets_layout: Option<PlanAssetLayout>,
    /// Installed logging configuration, when the version publishes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logging: Option<RuntimeLogging>,
    /// Number of installed artifact files.
    pub artifacts: usize,
    /// Total artifact bytes.
    pub bytes: u64,
    /// Unix seconds when the generation became live.
    pub committed_at: i64,
}

/// Flatten a merged version into a self-contained version document.
///
/// Scalar fields come from the merged version; libraries keep their origin
/// (Mojang, installer or loader profile) so the stored document can still be
/// launched without the parent chain. Loader adapters are responsible for
/// resolving their own profile content before this is called.
pub fn flatten_profile(
    merged: &MergedVersion,
    kind: ProfileKind,
    loader: Option<&str>,
    source: &str,
) -> Result<PlannedProfile, InstallError> {
    let libraries: Vec<Library> = merged
        .libraries
        .iter()
        .map(|library| match library {
            LibrarySource::Mojang(library) | LibrarySource::Installer(library) => library.clone(),
            LibrarySource::Loader(profile) => Library {
                name: profile.name.clone(),
                downloads: LibraryDownloads::default(),
                natives: BTreeMap::new(),
                rules: Vec::new(),
                extract: None,
                url: Some(profile.url.clone()),
            },
        })
        .collect();

    let document = VersionJson {
        id: merged.id.clone(),
        version_type: merged.version_type.clone(),
        time: merged.time.clone(),
        release_time: merged.release_time.clone(),
        main_class: merged.main_class.clone(),
        assets: merged.assets.clone(),
        asset_index: merged.asset_index.clone(),
        downloads: merged.downloads.clone(),
        libraries,
        java_version: merged.java_version.clone(),
        arguments: merged.arguments.clone(),
        minecraft_arguments: merged.minecraft_arguments.clone(),
        logging: merged.logging.clone(),
        compliance_level: merged.compliance_level,
        inherits_from: None,
        jar: merged.jar.clone(),
    };

    let raw_json = serde_json::to_string(&document)
        .map_err(|error| InstallError::request(format!("profile serialization failed: {error}")))?;

    Ok(PlannedProfile {
        id: merged.id.to_string(),
        kind,
        loader: loader.map(str::to_owned),
        source: source.to_owned(),
        raw_json,
    })
}
