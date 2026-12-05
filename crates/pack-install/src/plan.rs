//! Deterministic install plans.
//!
//! A plan is the pure result of four inputs: the instance id, the normalized
//! pack manifest, the lock, and the provider files that were resolved for the
//! artifacts the install will actually use. It performs structural preflight
//! only - no network, no filesystem probe - so the same inputs always produce
//! the same plan and the plan can be compared in tests.
//!
//! The installer does the impure part before calling [`PackInstallPlan::build`]:
//! it asks each [`pack_resolver::ContentProvider`] for the authoritative file
//! and passes the result map in. Excluded optional and wrong-side artifacts do
//! not need provider metadata, so their entries carry only lock data.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use launcher_core::InstanceId;
use launcher_utils::sanitize_file_name;
use pack_core::{
    Artifact, ArtifactHashes, ArtifactKind, ArtifactMetadata, ArtifactSource, Environment,
    FilePolicy, LockStage, LockedRuntime, OverrideEntry, PackLock, PackManifest, Side,
};
use pack_resolver::{ProviderFile, provider_id_for_source};
use serde::{Deserialize, Serialize};

use crate::error::PackInstallError;
use crate::options::PackInstallOptions;

/// Schema version of the plan document.
pub const PLAN_SCHEMA_VERSION: u32 = 1;

/// Where an override entry came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverrideScope {
    /// Applied in every environment.
    Common,
    /// Applied on top of common for a client.
    Client,
    /// Applied on top of common for a server.
    Server,
}

impl OverrideScope {
    /// Wire token.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Common => "common",
            Self::Client => "client",
            Self::Server => "server",
        }
    }
}

/// Directories that hold override files, one per scope.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OverrideRoots {
    /// Shared overrides.
    pub common: Option<PathBuf>,
    /// Client overrides.
    pub client: Option<PathBuf>,
    /// Server overrides.
    pub server: Option<PathBuf>,
}

impl OverrideRoots {
    /// Root for one scope.
    pub fn root_for(&self, scope: OverrideScope) -> Option<&Path> {
        match scope {
            OverrideScope::Common => self.common.as_deref(),
            OverrideScope::Client => self.client.as_deref(),
            OverrideScope::Server => self.server.as_deref(),
        }
    }

    /// True when no scope has a root.
    pub fn is_empty(&self) -> bool {
        self.common.is_none() && self.client.is_none() && self.server.is_none()
    }
}

/// Local directories the installer reads from: overrides and embedded files.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PackSources {
    /// Override roots.
    pub overrides: OverrideRoots,
    /// Root of `ArtifactSource::Embedded` files.
    pub embedded_root: Option<PathBuf>,
}

impl PackSources {
    /// No local bytes.
    pub fn none() -> Self {
        Self::default()
    }
}

/// One request to plan or install a pack.
#[derive(Clone, Debug)]
pub struct PackInstallRequest {
    /// Instance to install into.
    pub instance_id: InstanceId,
    /// Normalized pack manifest.
    pub manifest: PackManifest,
    /// Exact lock to install.
    pub lock: PackLock,
    /// Local file roots.
    pub sources: PackSources,
    /// Installation options.
    pub options: PackInstallOptions,
}

impl PackInstallRequest {
    /// Build a request with default client options.
    pub fn new(instance_id: InstanceId, manifest: PackManifest, lock: PackLock) -> Self {
        Self {
            instance_id,
            manifest,
            lock,
            sources: PackSources::default(),
            options: PackInstallOptions::default(),
        }
    }

    /// Attach override and embedded roots.
    #[must_use]
    pub fn with_sources(mut self, sources: PackSources) -> Self {
        self.sources = sources;
        self
    }

    /// Attach install options.
    #[must_use]
    pub fn with_options(mut self, options: PackInstallOptions) -> Self {
        self.options = options;
        self
    }

    /// Check options and the basic manifest/lock invariants. Provider files and
    /// target collisions are checked by [`PackInstallPlan::build`].
    pub fn validate(&self) -> Result<(), PackInstallError> {
        self.options.validate()?;
        pack_core::validation::validate_manifest(&self.manifest)?;
        pack_core::schema::SupportedCapabilities::current()
            .require_manifest(&self.manifest)
            .map_err(PackInstallError::Pack)?;
        Ok(())
    }
}

/// Why an artifact or override is present in the plan but not installed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackSkipReason {
    /// The artifact targets the other environment.
    SideExcluded,
    /// The artifact is optional and optional content is excluded.
    OptionalExcluded,
    /// The override would replace a `user_data` or `preserve` file.
    ProtectedPath,
}

impl PackSkipReason {
    /// Stable machine code.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SideExcluded => "side_excluded",
            Self::OptionalExcluded => "optional_excluded",
            Self::ProtectedPath => "protected_path",
        }
    }
}

/// One artifact as the installer will see it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedPackArtifact {
    /// Stable artifact id.
    pub id: String,
    /// Content kind.
    pub kind: ArtifactKind,
    /// Game-relative destination after provider resolution.
    pub target: String,
    /// Environment applicability.
    pub side: Side,
    /// Whether the pack can load without this file.
    pub required: bool,
    /// True for optional artifacts (including an optional side matrix).
    pub optional: bool,
    /// Whether the file is installed.
    pub included: bool,
    /// Why it is not installed, when excluded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_reason: Option<PackSkipReason>,
    /// Exact size in bytes.
    pub size: u64,
    /// Hashes used for verification, with provider values merged in.
    pub hashes: ArtifactHashes,
    /// Lock source.
    pub source: ArtifactSource,
    /// Provider that resolved the file, when it was resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Download URL, when the provider returned one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Local file, when the provider materialized the bytes itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_path: Option<PathBuf>,
    /// Whether the provider allows third-party distribution.
    pub distribution_allowed: bool,
    /// Descriptive metadata carried from the lock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<ArtifactMetadata>,
    /// Full provider object, kept for diagnostics and resume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_file: Option<ProviderFile>,
}

/// One effective override file. A later scope replaces an earlier file with the
/// same path, so only the winner appears here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedOverride {
    /// Scope that supplied the winning file.
    pub scope: OverrideScope,
    /// Game-relative path, also the source path inside the scope root.
    pub path: String,
    /// Exact size in bytes.
    pub size: u64,
    /// SHA-256 of the file.
    pub sha256: String,
    /// Ownership policy derived from the path.
    pub policy: FilePolicy,
    /// Whether the file is installed.
    pub included: bool,
    /// Why it is not installed, when excluded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_reason: Option<PackSkipReason>,
    /// Absolute source file, when a root was supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<PathBuf>,
}

/// Machine-readable warning code.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackInstallWarningCode {
    /// Optional content was left out.
    OptionalExcluded,
    /// Content for the other environment was left out.
    SideExcluded,
    /// A protected override was not written.
    ProtectedSkipped,
    /// A protected override was written because the user confirmed it.
    UserDataOverwrite,
    /// The lock is a draft and will be finalized after download.
    DraftLock,
    /// The lock verifier reported a non-fatal finding.
    LockWarning,
    /// A provider file is local and will be ingested into the content store.
    LocalSource,
    /// The loader needs installer processors.
    ProcessorsRequired,
}

impl PackInstallWarningCode {
    /// Stable machine code.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OptionalExcluded => "optional_excluded",
            Self::SideExcluded => "side_excluded",
            Self::ProtectedSkipped => "protected_skipped",
            Self::UserDataOverwrite => "user_data_overwrite",
            Self::DraftLock => "draft_lock",
            Self::LockWarning => "lock_warning",
            Self::LocalSource => "local_source",
            Self::ProcessorsRequired => "processors_required",
        }
    }
}

/// One non-fatal planning finding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackInstallWarning {
    /// Machine code.
    pub code: PackInstallWarningCode,
    /// Artifact id, path or field this belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    /// Human-readable explanation.
    pub message: String,
}

impl PackInstallWarning {
    /// True when the warning means declared content will not be installed.
    pub const fn is_lossy(&self) -> bool {
        matches!(self.code, PackInstallWarningCode::ProtectedSkipped)
    }
}

/// One ordered execution step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum PackInstallStep {
    /// Ensure the vanilla/loader installation exists.
    EnsureBase {
        /// Minecraft version.
        game: String,
        /// Loader version, when a loader is used.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        loader: Option<String>,
    },
    /// Fetch remote artifacts.
    DownloadArtifacts {
        /// Artifact ids in plan order.
        artifacts: Vec<String>,
    },
    /// Ingest provider-local or embedded artifacts.
    IngestLocalArtifacts {
        /// Artifact ids in plan order.
        artifacts: Vec<String>,
    },
    /// Fill SHA-256 and flip a draft to final.
    FinalizeLock {
        /// Number of included artifacts.
        artifacts: usize,
    },
    /// Materialize artifacts into the run staging directory.
    StageArtifacts {
        /// Number of included artifacts.
        artifacts: usize,
    },
    /// Materialize effective overrides into the run staging directory.
    ApplyOverrides {
        /// Number of included overrides.
        overrides: usize,
    },
    /// Atomically move staged files into the instance.
    Commit {
        /// Number of files that will be committed.
        files: usize,
    },
    /// Persist the pack/release/install rows and base state.
    Record {
        /// Pack id.
        pack_id: String,
        /// Pack version.
        version: String,
    },
}

impl PackInstallStep {
    /// Stable step name.
    pub const fn name(&self) -> &'static str {
        match self {
            Self::EnsureBase { .. } => "ensure_base",
            Self::DownloadArtifacts { .. } => "download_artifacts",
            Self::IngestLocalArtifacts { .. } => "ingest_local_artifacts",
            Self::FinalizeLock { .. } => "finalize_lock",
            Self::StageArtifacts { .. } => "stage_artifacts",
            Self::ApplyOverrides { .. } => "apply_overrides",
            Self::Commit { .. } => "commit",
            Self::Record { .. } => "record",
        }
    }
}

/// A deterministic install plan.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackInstallPlan {
    /// Plan schema version.
    pub schema_version: u32,
    /// Instance this plan targets.
    pub instance_id: InstanceId,
    /// Pack id from the lock.
    pub pack_id: String,
    /// Pack version from the lock.
    pub pack_version: String,
    /// Draft or final.
    pub stage: LockStage,
    /// Runtime the pack was resolved against.
    pub runtime: LockedRuntime,
    /// Every lock artifact, sorted by id, with inclusion decided.
    pub artifacts: Vec<PlannedPackArtifact>,
    /// Effective overrides, sorted by path.
    pub overrides: Vec<PlannedOverride>,
    /// Bytes that have to be downloaded.
    pub download_bytes: u64,
    /// Bytes that will be placed in the instance.
    pub install_bytes: u64,
    /// Conservative space estimate (download plus install).
    pub disk_bytes: u64,
    /// Non-fatal findings.
    pub warnings: Vec<PackInstallWarning>,
    /// Ordered work.
    pub steps: Vec<PackInstallStep>,
}

impl PackInstallPlan {
    /// Build a plan from a request and already-resolved provider files.
    ///
    /// `resolved` is keyed by artifact id and must contain an entry for every
    /// included artifact. Excluded artifacts are allowed to be absent.
    pub fn build(
        request: &PackInstallRequest,
        resolved: &BTreeMap<String, ProviderFile>,
    ) -> Result<Self, PackInstallError> {
        request.options.validate()?;
        pack_core::validation::validate_manifest(&request.manifest)?;

        let mut warnings = Vec::new();
        let artifacts: Vec<PlannedPackArtifact> = sorted_artifacts(&request.lock)
            .into_iter()
            .map(|artifact| plan_artifact(artifact, resolved, &request.options))
            .collect::<Result<_, _>>()?;
        let overrides = plan_overrides(&request.lock, request, &mut warnings)?;
        check_collisions(&artifacts, &overrides)?;
        validate_lock_against_manifest(&request.manifest, &request.lock)?;
        warnings.extend(lock_warnings(&request.manifest, &request.lock));

        if request.lock.stage.is_draft() {
            warnings.push(PackInstallWarning {
                code: PackInstallWarningCode::DraftLock,
                subject: Some("stage".to_owned()),
                message:
                    "lock is a draft; SHA-256 will be computed from the downloaded files and the lock will be finalized"
                        .to_owned(),
            });
        }
        if request.manifest.loader.as_ref().is_some_and(|loader| {
            matches!(
                loader.loader_type,
                pack_core::LoaderType::Forge | pack_core::LoaderType::NeoForge
            )
        }) {
            warnings.push(PackInstallWarning {
                code: PackInstallWarningCode::ProcessorsRequired,
                subject: request
                    .manifest
                    .loader
                    .as_ref()
                    .map(|loader| loader.loader_type.to_string()),
                message: if request.options.processor_consent.enabled {
                    "Forge/NeoForge processors are enabled by consent".to_owned()
                } else {
                    "Forge/NeoForge installers need processor consent before they can run"
                        .to_owned()
                },
            });
        }
        check_lossy(&warnings, &request.options)?;

        let download_bytes = artifacts
            .iter()
            .filter(|artifact| artifact.included && artifact.local_path.is_none())
            .filter(|artifact| artifact.url.is_some())
            .map(|artifact| artifact.size)
            .fold(0u64, u64::saturating_add);
        let install_bytes = artifacts
            .iter()
            .filter(|artifact| artifact.included)
            .map(|artifact| artifact.size)
            .chain(
                overrides
                    .iter()
                    .filter(|entry| entry.included)
                    .map(|entry| entry.size),
            )
            .fold(0u64, u64::saturating_add);
        let disk_bytes = download_bytes.saturating_add(install_bytes);

        let steps = plan_steps(request, &artifacts, &overrides);
        Ok(Self {
            schema_version: PLAN_SCHEMA_VERSION,
            instance_id: request.instance_id.clone(),
            pack_id: request.lock.pack.id.to_string(),
            pack_version: request.lock.pack.version.to_string(),
            stage: request.lock.stage,
            runtime: request.lock.runtime.clone(),
            artifacts,
            overrides,
            download_bytes,
            install_bytes,
            disk_bytes,
            warnings,
            steps,
        })
    }

    /// Included artifacts in plan order.
    pub fn included_artifacts(&self) -> impl Iterator<Item = &PlannedPackArtifact> {
        self.artifacts.iter().filter(|artifact| artifact.included)
    }

    /// Included overrides in plan order.
    pub fn included_overrides(&self) -> impl Iterator<Item = &PlannedOverride> {
        self.overrides.iter().filter(|entry| entry.included)
    }

    /// Ids of included artifacts that need a remote transfer.
    pub fn download_ids(&self) -> Vec<String> {
        self.included_artifacts()
            .filter(|artifact| artifact.local_path.is_none() && artifact.url.is_some())
            .map(|artifact| artifact.id.clone())
            .collect()
    }

    /// Ids of included artifacts that come from a local file.
    pub fn local_ids(&self) -> Vec<String> {
        self.included_artifacts()
            .filter(|artifact| artifact.local_path.is_some() || artifact.url.is_none())
            .map(|artifact| artifact.id.clone())
            .collect()
    }

    /// Look up one artifact.
    pub fn artifact(&self, id: &str) -> Option<&PlannedPackArtifact> {
        self.artifacts.iter().find(|artifact| artifact.id == id)
    }

    /// Serialize for the persisted resume state.
    pub fn to_json(&self) -> Result<String, PackInstallError> {
        Ok(serde_json::to_string(self)?)
    }

    /// Parse a persisted plan.
    pub fn from_json(text: &str) -> Result<Self, PackInstallError> {
        Ok(serde_json::from_str(text)?)
    }
}

fn sorted_artifacts(lock: &PackLock) -> Vec<&Artifact> {
    let mut artifacts: Vec<_> = lock.artifacts.iter().collect();
    artifacts.sort_by(|left, right| left.id.cmp(&right.id));
    artifacts
}

fn plan_artifact(
    artifact: &Artifact,
    resolved: &BTreeMap<String, ProviderFile>,
    options: &PackInstallOptions,
) -> Result<PlannedPackArtifact, PackInstallError> {
    let id = artifact.id.to_string();
    let side_ok = artifact.side.applies_to(options.side);
    let optional = !artifact.required || artifact.side.is_optional();
    let skip_reason = if !side_ok {
        Some(PackSkipReason::SideExcluded)
    } else if optional && !options.include_optional {
        Some(PackSkipReason::OptionalExcluded)
    } else {
        None
    };
    let included = skip_reason.is_none();

    let mut planned = PlannedPackArtifact {
        id: id.clone(),
        kind: artifact.kind,
        target: artifact.target.clone(),
        side: artifact.side,
        required: artifact.required,
        optional,
        included,
        skip_reason,
        size: artifact.size,
        hashes: artifact.hashes.clone(),
        source: artifact.source.clone(),
        provider: None,
        url: None,
        local_path: None,
        distribution_allowed: true,
        metadata: artifact.metadata.clone(),
        provider_file: None,
    };

    if !included {
        validate_target(&planned.target)?;
        return Ok(planned);
    }

    let provider_file = resolved
        .get(&id)
        .ok_or_else(|| PackInstallError::MissingSource {
            artifact: id.clone(),
        })?;
    if !provider_file.distribution_allowed {
        return Err(PackInstallError::DistributionDenied {
            artifact: id.clone(),
            provider: provider_file.provider.to_string(),
        });
    }
    if provider_file.url.is_none() && provider_file.local_path.is_none() {
        return Err(PackInstallError::MissingSource {
            artifact: id.clone(),
        });
    }

    let target = resolved_target(artifact, provider_file)?;
    validate_target(&target)?;
    let hashes = merged_hashes(artifact, provider_file)?;
    validate_artifact_hashes(&id, &hashes, &artifact.hashes)?;
    let size = resolved_size(artifact, provider_file)?;

    planned.target = target;
    planned.size = size;
    planned.hashes = hashes;
    planned.provider = Some(provider_file.provider.to_string());
    planned.url = provider_file.url.clone();
    planned.local_path = provider_file.local_path.clone();
    planned.distribution_allowed = provider_file.distribution_allowed;
    planned.provider_file = Some(provider_file.clone());
    Ok(planned)
}

fn plan_overrides(
    lock: &PackLock,
    request: &PackInstallRequest,
    warnings: &mut Vec<PackInstallWarning>,
) -> Result<Vec<PlannedOverride>, PackInstallError> {
    let scope_entries: [(OverrideScope, &[OverrideEntry]); 3] = [
        (OverrideScope::Common, &lock.overrides.common),
        (
            OverrideScope::Client,
            match request.options.side {
                Environment::Client => &lock.overrides.client,
                Environment::Server => &[],
            },
        ),
        (
            OverrideScope::Server,
            match request.options.side {
                Environment::Server => &lock.overrides.server,
                Environment::Client => &[],
            },
        ),
    ];

    let mut effective: BTreeMap<String, PlannedOverride> = BTreeMap::new();
    for (scope, entries) in scope_entries {
        let root = request.sources.overrides.root_for(scope);
        for entry in entries {
            validate_target(&entry.path)?;
            let policy = FilePolicy::default_for(&entry.path);
            let confirmed = request.options.confirmations.allows_overwrite(&entry.path);
            let included = !policy.is_user_owned() || confirmed;
            if included && policy.is_user_owned() {
                warnings.push(PackInstallWarning {
                    code: PackInstallWarningCode::UserDataOverwrite,
                    subject: Some(entry.path.clone()),
                    message: "a protected override will be replaced because the user confirmed it"
                        .to_owned(),
                });
            }
            if !included {
                warnings.push(PackInstallWarning {
                    code: PackInstallWarningCode::ProtectedSkipped,
                    subject: Some(entry.path.clone()),
                    message: format!(
                        "override `{}` targets a {} file and was left alone",
                        entry.path,
                        policy.as_str()
                    ),
                });
            }
            let source = if included {
                root.map(|root| root.join(&entry.path))
            } else {
                None
            };
            effective.insert(
                entry.path.clone(),
                PlannedOverride {
                    scope,
                    path: entry.path.clone(),
                    size: entry.size,
                    sha256: entry.hashes.sha256.clone().unwrap_or_default(),
                    policy,
                    included,
                    skip_reason: (!included).then_some(PackSkipReason::ProtectedPath),
                    source,
                },
            );
        }
    }

    Ok(effective.into_values().collect())
}

fn check_collisions(
    artifacts: &[PlannedPackArtifact],
    overrides: &[PlannedOverride],
) -> Result<(), PackInstallError> {
    let mut owners: BTreeMap<String, String> = BTreeMap::new();
    for artifact in artifacts.iter().filter(|artifact| artifact.included) {
        if let Some(first) =
            owners.insert(artifact.target.clone(), format!("artifact:{}", artifact.id))
        {
            return Err(PackInstallError::TargetCollision {
                target: artifact.target.clone(),
                first,
                second: format!("artifact:{}", artifact.id),
            });
        }
    }
    for entry in overrides.iter().filter(|entry| entry.included) {
        if let Some(first) = owners.insert(
            entry.path.clone(),
            format!("override:{}", entry.scope.as_str()),
        ) {
            return Err(PackInstallError::TargetCollision {
                target: entry.path.clone(),
                first,
                second: format!("override:{}", entry.scope.as_str()),
            });
        }
    }
    Ok(())
}

fn check_lossy(
    warnings: &[PackInstallWarning],
    options: &PackInstallOptions,
) -> Result<(), PackInstallError> {
    if !options.fail_on_loss || options.confirmations.accept_loss {
        return Ok(());
    }
    if let Some(warning) = warnings.iter().find(|warning| warning.is_lossy()) {
        return Err(PackInstallError::LossRejected {
            detail: warning.message.clone(),
        });
    }
    Ok(())
}

fn plan_steps(
    request: &PackInstallRequest,
    artifacts: &[PlannedPackArtifact],
    overrides: &[PlannedOverride],
) -> Vec<PackInstallStep> {
    let download_ids: Vec<String> = artifacts
        .iter()
        .filter(|artifact| artifact.included)
        .filter(|artifact| artifact.local_path.is_none() && artifact.url.is_some())
        .map(|artifact| artifact.id.clone())
        .collect();
    let local_ids: Vec<String> = artifacts
        .iter()
        .filter(|artifact| artifact.included)
        .filter(|artifact| artifact.local_path.is_some() || artifact.url.is_none())
        .map(|artifact| artifact.id.clone())
        .collect();
    let included = artifacts
        .iter()
        .filter(|artifact| artifact.included)
        .count();
    let override_count = overrides.iter().filter(|entry| entry.included).count();

    let mut steps = vec![PackInstallStep::EnsureBase {
        game: request.lock.runtime.game.version.clone(),
        loader: request
            .lock
            .runtime
            .loader
            .as_ref()
            .map(|loader| loader.version.clone()),
    }];
    if !download_ids.is_empty() {
        steps.push(PackInstallStep::DownloadArtifacts {
            artifacts: download_ids,
        });
    }
    if !local_ids.is_empty() {
        steps.push(PackInstallStep::IngestLocalArtifacts {
            artifacts: local_ids,
        });
    }
    if request.lock.stage.is_draft() {
        steps.push(PackInstallStep::FinalizeLock {
            artifacts: included,
        });
    }
    if included > 0 {
        steps.push(PackInstallStep::StageArtifacts {
            artifacts: included,
        });
    }
    if override_count > 0 {
        steps.push(PackInstallStep::ApplyOverrides {
            overrides: override_count,
        });
    }
    steps.push(PackInstallStep::Commit {
        files: included + override_count,
    });
    steps.push(PackInstallStep::Record {
        pack_id: request.lock.pack.id.to_string(),
        version: request.lock.pack.version.to_string(),
    });
    steps
}

fn validate_lock_against_manifest(
    manifest: &PackManifest,
    lock: &PackLock,
) -> Result<(), PackInstallError> {
    let verification = pack_lock::verify_lock(manifest, lock);
    if let Some(issue) = verification.errors().next() {
        return Err(PackInstallError::InvalidLock {
            detail: issue.message.clone(),
        });
    }
    Ok(())
}

fn lock_warnings(manifest: &PackManifest, lock: &PackLock) -> Vec<PackInstallWarning> {
    pack_lock::verify_lock(manifest, lock)
        .issues
        .into_iter()
        .filter(|issue| issue.severity == pack_lock::LockSeverity::Warning)
        .filter(|issue| issue.code != pack_lock::LockIssueCode::DraftLock)
        .map(|issue| PackInstallWarning {
            code: PackInstallWarningCode::LockWarning,
            subject: issue.subject,
            message: issue.message,
        })
        .collect()
}

fn resolved_target(
    artifact: &Artifact,
    provider_file: &ProviderFile,
) -> Result<String, PackInstallError> {
    if let ArtifactSource::CurseForge {
        project_id,
        file_id,
    } = &artifact.source
    {
        let placeholder = format!("mods/{project_id}-{file_id}.jar");
        if artifact.target == placeholder {
            let name = sanitize_file_name(&provider_file.filename);
            if name.is_empty() {
                return Err(PackInstallError::MetadataMismatch {
                    artifact: artifact.id.to_string(),
                    detail: "provider returned an empty file name".to_owned(),
                });
            }
            return Ok(format!("mods/{name}"));
        }
    }
    Ok(artifact.target.clone())
}

fn merged_hashes(
    artifact: &Artifact,
    provider_file: &ProviderFile,
) -> Result<ArtifactHashes, PackInstallError> {
    let merged = ArtifactHashes {
        sha256: provider_file
            .hashes
            .sha256
            .clone()
            .or_else(|| artifact.hashes.sha256.clone()),
        sha1: provider_file
            .hashes
            .sha1
            .clone()
            .or_else(|| artifact.hashes.sha1.clone()),
        sha512: provider_file
            .hashes
            .sha512
            .clone()
            .or_else(|| artifact.hashes.sha512.clone()),
    };
    if merged.is_empty() {
        return Err(PackInstallError::MissingHash {
            artifact: artifact.id.to_string(),
            detail: "provider and lock both returned no hash".to_owned(),
        });
    }
    if let (Some(locked), Some(provider)) = (
        artifact.hashes.sha256.as_deref(),
        provider_file.hashes.sha256.as_deref(),
    ) && locked != provider
    {
        return Err(PackInstallError::MetadataMismatch {
            artifact: artifact.id.to_string(),
            detail: "provider SHA-256 differs from the lock".to_owned(),
        });
    }
    if let (Some(locked), Some(provider)) = (
        artifact.hashes.sha1.as_deref(),
        provider_file.hashes.sha1.as_deref(),
    ) && locked != provider
    {
        return Err(PackInstallError::MetadataMismatch {
            artifact: artifact.id.to_string(),
            detail: "provider SHA-1 differs from the lock".to_owned(),
        });
    }
    if let (Some(locked), Some(provider)) = (
        artifact.hashes.sha512.as_deref(),
        provider_file.hashes.sha512.as_deref(),
    ) && locked != provider
    {
        return Err(PackInstallError::MetadataMismatch {
            artifact: artifact.id.to_string(),
            detail: "provider SHA-512 differs from the lock".to_owned(),
        });
    }
    Ok(merged)
}

fn validate_artifact_hashes(
    id: &str,
    hashes: &ArtifactHashes,
    locked: &ArtifactHashes,
) -> Result<(), PackInstallError> {
    if let Some(sha256) = hashes.sha256.as_deref() {
        pack_core::model::hashes::validate_hash(id, "sha256", sha256)?;
    }
    if let Some(sha1) = hashes.sha1.as_deref() {
        pack_core::model::hashes::validate_hash(id, "sha1", sha1)?;
    }
    if let Some(sha512) = hashes.sha512.as_deref() {
        pack_core::model::hashes::validate_hash(id, "sha512", sha512)?;
    }
    // provider-resolvable or not, an install needs one digest to verify the bytes
    if hashes.sha256.is_none() && hashes.sha1.is_none() && hashes.sha512.is_none() {
        return Err(PackInstallError::MissingHash {
            artifact: id.to_owned(),
            detail: "no usable hash".to_owned(),
        });
    }
    if locked.sha256.is_some() && hashes.sha256.is_none() {
        return Err(PackInstallError::MissingHash {
            artifact: id.to_owned(),
            detail: "lock SHA-256 was lost during provider merge".to_owned(),
        });
    }
    Ok(())
}

fn resolved_size(
    artifact: &Artifact,
    provider_file: &ProviderFile,
) -> Result<u64, PackInstallError> {
    if artifact.size > 0 && provider_file.size > 0 && artifact.size != provider_file.size {
        return Err(PackInstallError::MetadataMismatch {
            artifact: artifact.id.to_string(),
            detail: format!(
                "lock size {} differs from provider size {}",
                artifact.size, provider_file.size
            ),
        });
    }
    Ok(if provider_file.size > 0 {
        provider_file.size
    } else {
        artifact.size
    })
}

fn validate_target(target: &str) -> Result<(), PackInstallError> {
    launcher_utils::validate_relative_path(Path::new(target)).map_err(|error| {
        PackInstallError::InvalidTarget {
            target: target.to_owned(),
            detail: error.to_string(),
        }
    })?;
    if target.trim().is_empty() {
        return Err(PackInstallError::InvalidTarget {
            target: target.to_owned(),
            detail: "target is empty".to_owned(),
        });
    }
    Ok(())
}

/// Names used by providers for a source, useful in diagnostics.
pub fn provider_name(source: &ArtifactSource) -> String {
    provider_id_for_source(source).to_string()
}

/// Serialize a set of planned targets, mainly for tests and logs.
pub fn target_set(plan: &PackInstallPlan) -> BTreeSet<String> {
    plan.artifacts
        .iter()
        .filter(|artifact| artifact.included)
        .map(|artifact| artifact.target.clone())
        .chain(
            plan.overrides
                .iter()
                .filter(|entry| entry.included)
                .map(|entry| entry.path.clone()),
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pack_core::{ArtifactId, GameRef, LoaderRef, LoaderType, LockedPack, OverrideSet, Side};
    use pack_resolver::{ProjectRef, ProviderId, VersionRef};
    use semver::Version;
    use std::collections::BTreeMap;

    fn manifest() -> PackManifest {
        pack_core::io::parse_manifest(
            r#"
schema_version = 1
id = "com.example.pack"
name = "Example"
version = "1.0.0"
[game]
id = "minecraft"
version = "1.21.1"
[loader]
type = "fabric"
version = "0.16.9"
"#,
        )
        .expect("manifest")
        .manifest
    }

    fn lock() -> PackLock {
        PackLock {
            schema_version: 1,
            stage: LockStage::Final,
            pack: LockedPack {
                id: pack_core::PackId::new("com.example.pack").expect("id"),
                version: Version::new(1, 0, 0),
            },
            runtime: LockedRuntime {
                game: GameRef::minecraft("1.21.1"),
                loader: Some(LoaderRef::new(LoaderType::Fabric, "0.16.9")),
                java: None,
            },
            artifacts: vec![Artifact {
                id: ArtifactId::new("mod").expect("id"),
                kind: ArtifactKind::Mod,
                target: "mods/mod.jar".into(),
                side: Side::Both,
                required: true,
                size: 10,
                hashes: ArtifactHashes::from_sha256("a".repeat(64)),
                source: ArtifactSource::Direct {
                    url: "https://example.org/mod.jar".into(),
                },
                metadata: None,
            }],
            overrides: OverrideSet::default(),
            release: None,
        }
    }

    fn provider_file() -> ProviderFile {
        ProviderFile {
            provider: ProviderId::new("direct-http").expect("provider"),
            project: ProjectRef {
                project_id: "mod".into(),
                slug: None,
                title: "Mod".into(),
                authors: Vec::new(),
                license: None,
                project_url: None,
            },
            version: VersionRef {
                version_id: "1".into(),
                version_number: "1.0.0".into(),
                channel: pack_core::ReleaseChannel::Stable,
                game_versions: vec!["1.21.1".into()],
                loaders: vec![LoaderType::Fabric],
            },
            file_id: "mod".into(),
            filename: "mod.jar".into(),
            size: 10,
            hashes: ArtifactHashes::from_sha256("a".repeat(64)),
            distribution_allowed: true,
            url: Some("https://example.org/mod.jar".into()),
            local_path: None,
            side: Side::Both,
        }
    }

    fn request() -> PackInstallRequest {
        PackInstallRequest::new(
            InstanceId::parse("test-instance").expect("id"),
            manifest(),
            lock(),
        )
    }

    #[test]
    fn plan_is_deterministic() {
        let request = request();
        let resolved = BTreeMap::from([("mod".to_owned(), provider_file())]);
        let first = PackInstallPlan::build(&request, &resolved).expect("plan");
        let second = PackInstallPlan::build(&request, &resolved).expect("plan");
        assert_eq!(first, second);
        assert_eq!(first.artifacts.len(), 1);
        assert!(first.artifacts[0].included);
    }

    #[test]
    fn optional_content_is_excluded_by_default_and_included_on_request() {
        let mut request = request();
        request.lock.artifacts[0].required = false;
        request.lock.artifacts[0].id = ArtifactId::new("optional").expect("id");
        let resolved = BTreeMap::from([("optional".to_owned(), provider_file())]);
        let plan = PackInstallPlan::build(&request, &resolved).expect("plan");
        assert!(!plan.artifacts[0].included);
        assert_eq!(
            plan.artifacts[0].skip_reason,
            Some(PackSkipReason::OptionalExcluded)
        );

        request.options.include_optional = true;
        let plan = PackInstallPlan::build(&request, &resolved).expect("plan");
        assert!(plan.artifacts[0].included);
    }

    #[test]
    fn protected_overrides_are_skipped_unless_confirmed() {
        let mut request = request();
        request.lock.overrides.common.push(OverrideEntry {
            path: "options.txt".into(),
            size: 3,
            hashes: ArtifactHashes::from_sha256("b".repeat(64)),
        });
        let resolved = BTreeMap::from([("mod".to_owned(), provider_file())]);
        let plan = PackInstallPlan::build(&request, &resolved).expect("plan");
        assert!(!plan.overrides[0].included);
        assert_eq!(
            plan.overrides[0].skip_reason,
            Some(PackSkipReason::ProtectedPath)
        );

        request
            .options
            .confirmations
            .overwrite_paths
            .insert("options.txt".into());
        let plan = PackInstallPlan::build(&request, &resolved).expect("plan");
        assert!(plan.overrides[0].included);
    }

    #[test]
    fn duplicate_targets_are_rejected() {
        let mut request = request();
        let mut duplicate = request.lock.artifacts[0].clone();
        duplicate.id = ArtifactId::new("mod2").expect("id");
        request.lock.artifacts.push(duplicate);
        let resolved = BTreeMap::from([
            ("mod".to_owned(), provider_file()),
            ("mod2".to_owned(), provider_file()),
        ]);
        let error = PackInstallPlan::build(&request, &resolved).expect_err("collision");
        assert!(matches!(
            error,
            PackInstallError::TargetCollision { .. } | PackInstallError::InvalidLock { .. }
        ));
    }

    #[test]
    fn an_artifact_and_an_override_cannot_share_a_target() {
        let mut request = request();
        request.lock.overrides.common.push(OverrideEntry {
            path: "mods/mod.jar".into(),
            size: 4,
            hashes: ArtifactHashes::from_sha256("b".repeat(64)),
        });
        let resolved = BTreeMap::from([("mod".to_owned(), provider_file())]);
        let error = PackInstallPlan::build(&request, &resolved).expect_err("collision");
        assert!(matches!(error, PackInstallError::TargetCollision { .. }));
    }

    #[test]
    fn provider_resolvable_hashes_still_need_one_digest() {
        // used to have a second, unreachable provider-resolvable branch after the
        // all-empty check; the single check now covers both
        let error = validate_artifact_hashes(
            "mod",
            &ArtifactHashes::default(),
            &ArtifactHashes::default(),
        )
        .expect_err("no digest");
        assert!(matches!(error, PackInstallError::MissingHash { .. }));

        validate_artifact_hashes(
            "mod",
            &ArtifactHashes {
                sha1: Some("a".repeat(40)),
                ..ArtifactHashes::default()
            },
            &ArtifactHashes::default(),
        )
        .expect("one external digest verifies the download");
    }

    #[test]
    fn draft_lock_adds_a_finalize_step() {
        let mut request = request();
        request.lock.stage = LockStage::Draft;
        request.lock.artifacts[0].hashes = ArtifactHashes {
            sha1: Some("c".repeat(40)),
            ..ArtifactHashes::default()
        };
        let mut provider = provider_file();
        provider.hashes = ArtifactHashes::from_sha256("a".repeat(64));
        let resolved = BTreeMap::from([("mod".to_owned(), provider)]);
        let plan = PackInstallPlan::build(&request, &resolved).expect("plan");
        assert!(
            plan.steps
                .iter()
                .any(|step| matches!(step, PackInstallStep::FinalizeLock { .. }))
        );
    }
}
