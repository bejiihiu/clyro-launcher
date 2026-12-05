//! Import review and install.
//!
//! The two operations are deliberately separate:
//!
//! - [`ImportWorkflow::review`] detects, imports and explains what the pack will
//!   cost and where it is weak. It does not install and does not resolve provider
//!   files, so a user can look at a CurseForge pack with a missing API key and
//!   still see exactly which files need resolution.
//! - [`ImportWorkflow::install`] uses the same normalized pack, creates the
//!   instance when asked, and hands the work to `pack-install`.
//!
//! Both operations read the same `ImportInput`; a bytes/archive input gets a
//! staging directory under the workflow's own root, so the caller never has to
//! invent one.

use std::path::PathBuf;

use launcher_core::{
    CreateInstanceRequest, GameSpec, InstanceId, InstanceManager, LoaderId, LoaderSpec, MemorySpec,
    PackLink, PackMode, RuntimeSpec,
};
use launcher_db::{
    PackInstallMode, PackRecord, PackReleaseRecord, PackRepositoryRecord, PackSourceType,
    RepositoryProviderKind,
};
use launcher_install::CancelToken;
use launcher_storage::LocalStorage;
use launcher_utils::{
    ContentHash, HashAlgorithm, OperationId, atomic_write_json, now_unix, remove_dir_all_retry,
};
use pack_core::{ArtifactSource, PackManifest};
use pack_format_api::{ArchiveLimits, DetectionResult, FormatKind, ImportInput, NormalizedPack};
use pack_install::{
    OverrideRoots, PackInstallOptions, PackInstallOutcome, PackInstallRequest, PackInstaller,
    PackSources,
};
use pack_resolver::provider_id_for_source;
use repository_git::GitConfig;
use serde::{Deserialize, Serialize};

use crate::error::WorkflowError;
use crate::registry::{BestImport, ImporterRegistry};
use crate::source::{SourceKind, SourceProvenance};

/// Directory under `state/` that holds workflow-owned pack state.
pub const PACK_STATE_DIR: &str = "pack";
const PROVENANCE_FILE: &str = "provenance.json";

/// One artifact that only a provider can resolve.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnresolvedProviderFile {
    /// Artifact id.
    pub artifact: String,
    /// Placeholder target from the imported lock.
    pub target: String,
    /// Provider that has to resolve it.
    pub provider: String,
    /// Provider project id, when the source carries one.
    pub project: Option<String>,
    /// Provider file id, when the source carries one.
    pub file: Option<String>,
    /// Why it is unresolved.
    pub reason: String,
}

/// What an import loses or defers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportLoss {
    /// The imported lock is a draft.
    pub draft_lock: bool,
    /// Artifacts whose bytes and hashes are not in the document.
    pub provider_only_artifacts: usize,
    /// Files carried inside the pack.
    pub embedded_files: usize,
    /// Auxiliary repository files.
    pub repository_files: usize,
    /// Override files across all layers.
    pub override_files: usize,
    /// Non-fatal notes from the adapter.
    pub warnings: Vec<String>,
}

/// What the import says about trust and integrity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportTrust {
    /// Detected format.
    pub format: FormatKind,
    /// Origin supplied by the caller.
    pub origin: Option<pack_format_api::ImportOrigin>,
    /// Root all content paths resolve against.
    pub content_root: PathBuf,
    /// Artifacts that already carry SHA-256.
    pub hashed_artifacts: usize,
    /// Artifacts that need a provider to produce a hash.
    pub unhashed_artifacts: usize,
    /// Embedded and override bytes were hashed by the adapter while reading.
    pub local_content_verified: bool,
    /// Adapter warnings that affect the trust decision.
    pub warnings: Vec<String>,
}

/// Result of an import review.
#[derive(Clone, Debug)]
pub struct ImportReview {
    /// Format selected by detection.
    pub format: FormatKind,
    /// Every probe result and its evidence.
    pub detections: Vec<DetectionResult>,
    /// Imported normalized pack.
    pub pack: NormalizedPack,
    /// Artifacts that need provider resolution before install can finish.
    pub unresolved_providers: Vec<UnresolvedProviderFile>,
    /// Bytes with a known size that will be downloaded.
    pub download_bytes: u64,
    /// Adapter warnings.
    pub warnings: Vec<String>,
    /// Loss and deferral information.
    pub loss: ImportLoss,
    /// Trust and integrity information.
    pub trust: ImportTrust,
    /// Directory the pack content was materialized into.
    pub workspace: PathBuf,
}

impl ImportReview {
    /// True when the pack can be installed without provider credentials.
    pub fn is_self_contained(&self) -> bool {
        self.unresolved_providers.is_empty()
    }
}

/// Knobs for a review.
#[derive(Clone, Debug, Default)]
pub struct ReviewOptions {
    /// Override archive limits.
    pub limits: Option<ArchiveLimits>,
    /// Caller's expected format; evidence, never a decision.
    pub hint: Option<FormatKind>,
}

/// Where an imported pack came from on the network.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteProvenance {
    /// Hosting family: `git`, `github` or `gitlab`.
    pub provider: String,
    /// Clone or browse URL. Never contains credentials.
    pub url: String,
    /// Immutable reference that was installed.
    pub reference: String,
    /// Tag the reference came from, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    /// Release channel followed by the instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    /// Pack version that was installed.
    pub pack_version: String,
}

/// Provenance recorded after an import.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportProvenance {
    /// Schema version.
    pub schema_version: u32,
    /// Detected format token.
    pub format: String,
    /// Origin family, when the caller supplied one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_kind: Option<String>,
    /// Origin reference, when the caller supplied one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_reference: Option<String>,
    /// Remote repository facts, when installed from one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<RemoteProvenance>,
    /// Full facts about the acquired source, when it came through
    /// [`crate::source::ImportSource`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceProvenance>,
    /// Unix seconds.
    pub recorded_at: i64,
}

/// Where and how to install an imported pack.
#[derive(Clone, Debug)]
pub struct InstallTarget {
    /// Target instance.
    pub instance_id: InstanceId,
    /// Display name for a newly created instance.
    pub name: Option<String>,
    /// Create the instance when it does not exist.
    pub create_if_missing: bool,
    /// Game directory inside the instance.
    pub game_directory: String,
    /// Install options.
    pub options: PackInstallOptions,
    /// Remote facts to record.
    pub remote: Option<RemoteProvenance>,
    /// Subscription mode written to the instance link.
    pub mode: PackMode,
}

impl InstallTarget {
    /// A client install into `instance_id`, creating it when needed.
    pub fn new(instance_id: InstanceId) -> Self {
        Self {
            instance_id,
            name: None,
            create_if_missing: true,
            game_directory: launcher_core::GAME_DIR.to_owned(),
            options: PackInstallOptions::default(),
            remote: None,
            mode: PackMode::Snapshot,
        }
    }

    /// Records remote provenance and switches the link to track mode.
    #[must_use]
    pub fn with_remote(mut self, remote: RemoteProvenance) -> Self {
        self.remote = Some(remote);
        self.mode = PackMode::Track;
        self
    }

    /// Replaces the install options.
    #[must_use]
    pub fn with_options(mut self, options: PackInstallOptions) -> Self {
        self.options = options;
        self
    }
}

/// Import review and install on top of the format registry and `pack-install`.
#[derive(Clone)]
pub struct ImportWorkflow {
    registry: ImporterRegistry,
    installer: PackInstaller,
    instances: InstanceManager,
    storage: LocalStorage,
    staging_root: PathBuf,
    git_config: GitConfig,
}

impl ImportWorkflow {
    /// Builds a workflow with an explicit staging root.
    ///
    /// Git source import starts in automatic proxy mode; use
    /// [`Self::with_git_config`] to hand the clone an explicit one.
    pub fn new(
        registry: ImporterRegistry,
        installer: PackInstaller,
        instances: InstanceManager,
        storage: LocalStorage,
        staging_root: impl Into<PathBuf>,
    ) -> Self {
        Self {
            registry,
            installer,
            instances,
            storage,
            staging_root: staging_root.into(),
            git_config: GitConfig::new(),
        }
    }

    /// Replaces the Git transport settings used by [`Self::prepare_source`].
    #[must_use]
    pub fn with_git_config(mut self, git_config: GitConfig) -> Self {
        self.git_config = git_config;
        self
    }

    /// Git transport settings used for source imports.
    pub fn git_config(&self) -> &GitConfig {
        &self.git_config
    }

    /// Registry used for detection and import.
    pub fn registry(&self) -> &ImporterRegistry {
        &self.registry
    }

    /// Reviews an input without installing anything.
    pub async fn review(
        &self,
        input: &ImportInput,
        options: &ReviewOptions,
    ) -> Result<ImportReview, WorkflowError> {
        let imported = self.import(input, options).await?;
        Ok(self.build_review(imported))
    }

    /// Imports and installs the pack.
    ///
    /// The pack is imported into a fresh staging directory owned by this call; the
    /// installer receives the override and embedded roots through
    /// [`PackSources`], so override bytes never have to be copied twice.
    pub async fn install(
        &self,
        input: &ImportInput,
        target: &InstallTarget,
    ) -> Result<PackInstallOutcome, WorkflowError> {
        self.install_internal(input, target, None, CancelToken::new())
            .await
    }

    /// Shared install body for a plain input and a prepared source.
    pub(crate) async fn install_internal(
        &self,
        input: &ImportInput,
        target: &InstallTarget,
        source: Option<&SourceProvenance>,
        cancel: CancelToken,
    ) -> Result<PackInstallOutcome, WorkflowError> {
        let owned_staging = input.staging_dir.is_none() && needs_staging(input);
        let imported = self
            .import(
                input,
                &ReviewOptions {
                    limits: None,
                    hint: input.hint,
                },
            )
            .await?;
        let pack = imported.pack.clone();
        self.ensure_instance(target, &pack.manifest, &pack).await?;

        let sources = PackSources {
            overrides: OverrideRoots {
                common: Some(pack.overrides.common.root.clone()),
                client: Some(pack.overrides.client.root.clone()),
                server: Some(pack.overrides.server.root.clone()),
            },
            embedded_root: Some(pack.content_root.clone()),
        };
        let request = PackInstallRequest::new(
            target.instance_id.clone(),
            pack.manifest.clone(),
            pack.lock.clone(),
        )
        .with_sources(sources)
        .with_options(target.options.clone());
        let outcome = self.installer.install_cancellable(request, cancel).await?;

        self.record_provenance(target, &imported, &outcome, source)
            .await?;
        self.ingest_override_bytes(&pack).await;
        if owned_staging {
            let _ = remove_dir_all_retry(&pack.content_root);
        }
        Ok(outcome)
    }

    /// Puts imported override bytes into the CAS.
    ///
    /// `pack-install` already ingests artifacts, but overrides are copied straight
    /// from the staging tree. Keeping a content-addressed copy here is what makes
    /// a later three-way text merge able to read its base side.
    async fn ingest_override_bytes(&self, pack: &NormalizedPack) {
        for tree in [
            &pack.overrides.common,
            &pack.overrides.client,
            &pack.overrides.server,
        ] {
            for file in &tree.files {
                let Some(sha256) = file.sha256() else {
                    continue;
                };
                let Ok(hash) = ContentHash::new(HashAlgorithm::Sha256, sha256) else {
                    continue;
                };
                let Ok(path) = launcher_utils::safe_join(&tree.root, &file.path) else {
                    continue;
                };
                if let Err(error) = self.storage.cas().put_file(&path, Some(&hash)).await {
                    tracing::warn!(
                        error = %error,
                        path = %path.display(),
                        "could not cache an override for future merges"
                    );
                }
            }
        }
    }

    async fn import(
        &self,
        input: &ImportInput,
        options: &ReviewOptions,
    ) -> Result<BestImport, WorkflowError> {
        let mut prepared = input.clone();
        if let Some(limits) = &options.limits {
            prepared = prepared.with_limits(limits.clone());
        }
        if let Some(hint) = options.hint {
            prepared = prepared.with_hint(hint);
        }
        if prepared.staging_dir.is_none() && needs_staging(&prepared) {
            let staging = self
                .staging_root
                .join(format!("import-{}", OperationId::new()));
            launcher_utils::create_dir_all(&staging)?;
            prepared = prepared.with_staging_dir(staging);
        }
        match self.registry.import_best(&prepared).await {
            Ok(imported) => Ok(imported),
            Err(WorkflowError::Format(pack_format_api::FormatError::StagingRequired { path })) => {
                Err(WorkflowError::StagingRequired { path })
            }
            Err(error) => Err(error),
        }
    }

    fn build_review(&self, imported: BestImport) -> ImportReview {
        let pack = imported.pack;
        let mut unresolved_providers = Vec::new();
        let mut download_bytes = 0u64;
        let mut hashed_artifacts = 0usize;
        let mut unhashed_artifacts = 0usize;

        for artifact in &pack.lock.artifacts {
            if artifact.source.is_provider_resolvable()
                && (artifact.hashes.sha256.is_none() || artifact.size == 0)
            {
                let (project, file) = provider_ref(&artifact.source);
                let mut reasons = Vec::new();
                if artifact.hashes.sha256.is_none() {
                    reasons.push("no SHA-256 in the document");
                }
                if artifact.size == 0 {
                    reasons.push("size is unknown");
                }
                unresolved_providers.push(UnresolvedProviderFile {
                    artifact: artifact.id.to_string(),
                    target: artifact.target.clone(),
                    provider: provider_id_for_source(&artifact.source).to_string(),
                    project,
                    file,
                    reason: reasons.join("; "),
                });
            }
            if artifact.hashes.sha256.is_some() {
                hashed_artifacts += 1;
            } else {
                unhashed_artifacts += 1;
            }
            if artifact.source.is_network() {
                download_bytes = download_bytes.saturating_add(artifact.size);
            }
        }

        let warnings = pack.warnings.clone();
        let loss = ImportLoss {
            draft_lock: pack.lock.stage.is_draft(),
            provider_only_artifacts: unresolved_providers.len(),
            embedded_files: pack.embedded.len(),
            repository_files: pack.repository_files.len(),
            override_files: pack.overrides.all_files().count(),
            warnings: warnings.clone(),
        };
        let trust = ImportTrust {
            format: pack.provenance.format,
            origin: pack.provenance.origin.clone(),
            content_root: pack.content_root.clone(),
            hashed_artifacts,
            unhashed_artifacts,
            local_content_verified: true,
            warnings: warnings.clone(),
        };
        ImportReview {
            format: imported.format,
            detections: imported.detections,
            workspace: pack.content_root.clone(),
            pack,
            unresolved_providers,
            download_bytes,
            warnings,
            loss,
            trust,
        }
    }

    async fn ensure_instance(
        &self,
        target: &InstallTarget,
        manifest: &PackManifest,
        pack: &NormalizedPack,
    ) -> Result<(), WorkflowError> {
        match self.instances.get(&target.instance_id).await {
            Ok(_) => return Ok(()),
            Err(launcher_core::InstanceError::NotFound { .. }) if target.create_if_missing => {}
            Err(error) => return Err(WorkflowError::Instance(error)),
        }
        if manifest.name.trim().is_empty() {
            return Err(WorkflowError::InvalidInput {
                detail: "the pack has an empty display name".to_owned(),
            });
        }
        let loader = match &pack.lock.runtime.loader {
            Some(loader) => LoaderSpec::with_version(
                LoaderId::parse(loader.loader_type.as_str()).map_err(|error| {
                    WorkflowError::InvalidInput {
                        detail: format!("invalid loader id: {error}"),
                    }
                })?,
                loader.version.clone(),
            ),
            None => LoaderSpec::vanilla(),
        };
        let request = CreateInstanceRequest {
            id: target.instance_id.clone(),
            name: target.name.clone().unwrap_or_else(|| manifest.name.clone()),
            game: GameSpec::release(pack.lock.runtime.game.version.clone()),
            loader,
            runtime: RuntimeSpec::default(),
            memory: MemorySpec::default(),
            game_directory: target.game_directory.clone(),
        };
        self.instances.create(request).await?;
        Ok(())
    }

    async fn record_provenance(
        &self,
        target: &InstallTarget,
        imported: &BestImport,
        outcome: &PackInstallOutcome,
        source: Option<&SourceProvenance>,
    ) -> Result<(), WorkflowError> {
        let paths = self.instances.paths(&target.instance_id)?;
        let state = paths.state_dir().join(PACK_STATE_DIR);
        launcher_utils::create_dir_all(&state)?;
        let origin = imported.pack.provenance.origin.clone();
        let remote = target
            .remote
            .clone()
            .or_else(|| source.and_then(|source| git_remote(source, &outcome.pack_version)));
        let record = ImportProvenance {
            schema_version: 1,
            format: imported.format.to_string(),
            origin_kind: origin
                .as_ref()
                .map(|origin| origin.kind.as_str().to_owned()),
            origin_reference: origin.and_then(|origin| origin.reference),
            remote,
            source: source.cloned(),
            recorded_at: now_unix(),
        };
        atomic_write_json(state.join(PROVENANCE_FILE), &record)?;

        let mode = target.mode;
        self.instances
            .set_pack(
                &target.instance_id,
                Some(PackLink {
                    id: outcome.pack_id.clone(),
                    release: Some(outcome.pack_version.clone()),
                    channel: target
                        .remote
                        .as_ref()
                        .and_then(|remote| remote.channel.clone()),
                    mode,
                }),
            )
            .await?;

        if let Some(remote) = &record.remote {
            self.mirror_remote(&imported.pack.manifest, outcome, remote)
                .await;
        }
        Ok(())
    }

    /// Mirrors the remote link into the pack tables. The installed state files
    /// are authoritative; a DB failure must not make a successful install look
    /// failed, so it is logged and reported as a warning by callers that inspect
    /// the rows.
    async fn mirror_remote(
        &self,
        manifest: &PackManifest,
        outcome: &PackInstallOutcome,
        remote: &RemoteProvenance,
    ) {
        let database = self.instances.database();
        let now = now_unix();
        let source_type = pack_source_type(&remote.provider);
        if let Err(error) = database
            .packs()
            .upsert(&PackRecord {
                id: outcome.pack_id.clone(),
                name: manifest.name.clone(),
                slug: Some(outcome.pack_id.clone()),
                description: None,
                source_type,
                source_url: Some(remote.url.clone()),
                created_at: now,
                updated_at: now,
            })
            .await
        {
            tracing::warn!(error = %error, pack = %outcome.pack_id, "could not mirror pack provenance");
        }
        if let Err(error) = database
            .pack_releases()
            .upsert(&PackReleaseRecord {
                id: OperationId::new().to_string(),
                pack_id: outcome.pack_id.clone(),
                version: outcome.pack_version.clone(),
                channel: db_channel(remote.channel.as_deref()),
                commit_ref: remote
                    .tag
                    .clone()
                    .or_else(|| Some(remote.reference.clone())),
                lock_digest: Some(outcome.lock_digest.clone()),
                manifest_json: serde_json::to_string(manifest).ok(),
                published_at: None,
                created_at: now,
            })
            .await
        {
            tracing::warn!(error = %error, pack = %outcome.pack_id, "could not mirror release provenance");
        }
        if let Err(error) = database
            .pack_repositories()
            .upsert(&PackRepositoryRecord {
                id: OperationId::new().to_string(),
                pack_id: outcome.pack_id.clone(),
                provider: repository_provider_kind(&remote.provider),
                url: remote.url.clone(),
                default_branch: None,
                credential_ref: None,
                last_synced_at: Some(now),
                created_at: now,
            })
            .await
        {
            tracing::warn!(error = %error, pack = %outcome.pack_id, "could not mirror pack repository");
        }
        if let Some(install) = database
            .pack_installs()
            .get_by_instance(outcome.instance_id.as_str())
            .await
            .ok()
            .flatten()
        {
            let _ = database
                .pack_installs()
                .set_mode(
                    &install.id,
                    match remote.channel.as_deref() {
                        Some(_) => PackInstallMode::Track,
                        None => install.mode,
                    },
                    now,
                )
                .await;
        }
    }
}

fn needs_staging(input: &ImportInput) -> bool {
    if input.bytes.is_some() {
        return true;
    }
    !input.path.is_dir()
}

fn provider_ref(source: &ArtifactSource) -> (Option<String>, Option<String>) {
    match source {
        ArtifactSource::Modrinth {
            project_id,
            version_id,
            file_id,
        } => (
            Some(project_id.clone()),
            Some(format!("{version_id}/{file_id}")),
        ),
        ArtifactSource::CurseForge {
            project_id,
            file_id,
        } => (Some(project_id.to_string()), Some(file_id.to_string())),
        ArtifactSource::Git {
            repository,
            commit,
            path,
        } => (Some(repository.clone()), Some(format!("{commit}:{path}"))),
        ArtifactSource::ArtifactStore { store, object } => {
            (Some(store.clone()), Some(object.clone()))
        }
        ArtifactSource::Direct { .. } | ArtifactSource::Embedded { .. } => (None, None),
    }
}

/// Turns a Git source's immutable commit into the remote provenance shape the
/// installed pack state already understands.
fn git_remote(source: &SourceProvenance, pack_version: &str) -> Option<RemoteProvenance> {
    if source.kind != SourceKind::Git {
        return None;
    }
    let commit = source.commit.clone()?;
    Some(RemoteProvenance {
        provider: "git".to_owned(),
        url: source.location.clone(),
        reference: commit,
        tag: source.tag().map(str::to_owned),
        channel: None,
        pack_version: pack_version.to_owned(),
    })
}

fn pack_source_type(provider: &str) -> PackSourceType {
    match provider {
        "github" | "gitlab" | "git" => PackSourceType::Git,
        _ => PackSourceType::Local,
    }
}

fn db_channel(channel: Option<&str>) -> launcher_db::PackChannel {
    match channel {
        Some("beta") => launcher_db::PackChannel::Beta,
        Some("alpha") => launcher_db::PackChannel::Alpha,
        Some("stable") | None => launcher_db::PackChannel::Stable,
        Some(_) => launcher_db::PackChannel::Dev,
    }
}

fn repository_provider_kind(provider: &str) -> RepositoryProviderKind {
    match provider {
        "github" => RepositoryProviderKind::Github,
        "gitlab" => RepositoryProviderKind::Gitlab,
        _ => RepositoryProviderKind::Git,
    }
}

impl std::fmt::Debug for ImportWorkflow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ImportWorkflow")
            .field("registry", &self.registry)
            .field("staging_root", &self.staging_root)
            .finish()
    }
}

/// True when the review still needs provider credentials.
pub fn needs_providers(review: &ImportReview) -> bool {
    !review.unresolved_providers.is_empty()
}
