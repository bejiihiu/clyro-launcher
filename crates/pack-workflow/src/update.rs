//! Remote update checks, apply and rollback.
//!
//! The update is a three-way sync, never a reinstall. The three states are:
//!
//! - **base** — the exact lock recorded by `pack-install` in
//!   `state/pack/installed-pack.json`;
//! - **local** — the current game directory, hashed by `pack-sync`;
//! - **remote** — `pack.toml` and `pack.lock.json` read at a channel's immutable
//!   tag/commit.
//!
//! [`UpdateWorkflow::check`] builds the diff and the plan and downloads nothing.
//! [`UpdateWorkflow::apply`] executes the plan through
//! [`ProviderContentFetcher`], pushes the
//! previous state into a bounded history, and only then rewrites the installed
//! state. [`UpdateWorkflow::rollback`] syncs back to the last history entry.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use launcher_core::{InstanceId, InstanceManager, PackLink, PackMode};
use launcher_db::{
    FilePolicy as DbFilePolicy, PackChannel, PackInstallMode, PackInstallRecord, PackInstallState,
    PackRecord, PackReleaseRecord, PackSyncStateRecord, SyncState,
};
use launcher_download::DownloadManager;
use launcher_install::CancelToken;
use launcher_storage::LocalStorage;
use launcher_utils::{
    ContentHash, HashAlgorithm, OperationId, atomic_write_json, create_dir_all, now_unix,
    read_json, remove_dir_all_retry,
};
use pack_core::{Environment, FilePolicy, LockStage, PackLock, PackManifest, ReleaseChannel};
use pack_diff::FileFingerprint;
use pack_diff::{
    BreakingChange, OverrideFile, ReleaseDiff, ReleaseInfo, ReleaseSnapshot, diff_releases,
};
use pack_install::{
    BaseFile, InstalledArtifact, InstalledOverride, InstalledPackState, OverrideScope,
    PackBaseManifest,
};
use pack_resolver::ProviderRegistry;
use pack_sync::{
    AppliedAction, Cancellation, ConflictSummary, ContentFetcher, ContentSide, ExecutionReport,
    InstanceSnapshot, OverrideScope as SyncOverrideScope, PlanSummary, SnapshotOptions, SyncAction,
    SyncExecutor, SyncPlan, SyncPolicy, plan, summarize,
};
use semver::Version;

use crate::error::WorkflowError;
use crate::fetcher::ProviderContentFetcher;
use crate::import::{ImportProvenance, PACK_STATE_DIR};
use crate::remote::{PackRemote, RemoteSelector, ResolvedRemote};

const INSTALLED_PACK_FILE: &str = "installed-pack.json";
const BASE_MANIFEST_FILE: &str = "base-manifest.json";
const HISTORY_FILE: &str = "history.json";
const PROVENANCE_FILE: &str = "provenance.json";
const WORK_DIR: &str = "work";
const STAGING_DIR: &str = "staging";
const ROLLBACK_DIR: &str = "rollback";
const HISTORY_LIMIT: usize = 5;

/// Directory inside `state/` that holds pack workflow state.
pub fn pack_state_dir(instance_root: &Path) -> PathBuf {
    instance_root.join("state").join(PACK_STATE_DIR)
}

/// Path of the installed-pack record.
pub fn installed_state_path(instance_root: &Path) -> PathBuf {
    pack_state_dir(instance_root).join(INSTALLED_PACK_FILE)
}

/// One saved state that a rollback can return to.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackHistoryEntry {
    /// Exact installed state at the time.
    pub state: InstalledPackState,
    /// Base manifest at the time.
    pub base: PackBaseManifest,
    /// Manifest of that release.
    pub manifest: PackManifest,
    /// Remote commit/tag, when the release came from a repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// Release channel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
}

/// Bounded rollback history for one instance.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackStateHistory {
    /// Schema version.
    pub schema_version: u32,
    /// Oldest first.
    #[serde(default)]
    pub entries: Vec<PackHistoryEntry>,
}

impl Default for PackStateHistory {
    fn default() -> Self {
        Self {
            schema_version: 1,
            entries: Vec::new(),
        }
    }
}

impl PackStateHistory {
    /// Pushes one entry and drops the oldest beyond the limit.
    pub fn push(&mut self, entry: PackHistoryEntry) {
        self.entries.push(entry);
        while self.entries.len() > HISTORY_LIMIT {
            self.entries.remove(0);
        }
    }

    /// Removes and returns the newest entry.
    pub fn pop(&mut self) -> Option<PackHistoryEntry> {
        self.entries.pop()
    }

    /// True when there is nothing to roll back to.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// What an update check found.
#[derive(Clone)]
pub struct UpdateReview {
    /// Instance being reviewed.
    pub instance_id: InstanceId,
    /// Pack the instance follows.
    pub pack_id: String,
    /// Currently installed version.
    pub current_version: Version,
    /// Target version.
    pub target_version: Version,
    /// Immutable commit the target documents were read at.
    pub target_reference: String,
    /// Channel the target came from, when it came from one.
    pub channel: Option<ReleaseChannel>,
    /// Release-level diff (artifacts, runtime, overrides, metadata, breaking).
    pub diff: ReleaseDiff,
    /// Per-path three-way plan.
    pub sync_plan: SyncPlan,
    /// Counts and byte totals for the plan.
    pub summary: PlanSummary,
    /// Paths that need a decision.
    pub conflicts: Vec<ConflictSummary>,
    /// Bytes this instance has to fetch.
    pub download_bytes: u64,
    /// Changes that can stop an existing instance from working.
    pub breaking: Vec<BreakingChange>,
    /// Text merges that will be resolved when the plan is applied.
    pub pending_merges: Vec<String>,
    /// Environment the plan was built for.
    pub environment: Environment,
    /// Whether optional artifacts are included.
    pub include_optional: bool,
    /// Subscription mode from the instance link.
    pub mode: PackMode,
    /// Remote access used to build the review.
    pub remote: Arc<dyn PackRemote>,
    /// The resolved target release.
    pub release: ResolvedRemote,
}

impl UpdateReview {
    /// True when the plan has no decisions left.
    pub fn is_clean(&self) -> bool {
        self.conflicts.is_empty()
    }

    /// True when there is nothing to apply.
    pub fn is_noop(&self) -> bool {
        self.summary.is_noop()
    }

    /// Turns the review into an executable plan.
    pub fn into_plan(self) -> UpdatePlan {
        UpdatePlan {
            instance_id: self.instance_id,
            remote: self.remote,
            release: self.release,
            sync_plan: self.sync_plan,
            environment: self.environment,
            include_optional: self.include_optional,
            mode: self.mode,
            channel: self.channel,
        }
    }
}

impl std::fmt::Debug for UpdateReview {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("UpdateReview")
            .field("instance_id", &self.instance_id)
            .field("pack_id", &self.pack_id)
            .field("current_version", &self.current_version)
            .field("target_version", &self.target_version)
            .field("summary", &self.summary)
            .field("breaking", &self.breaking.len())
            .finish()
    }
}

/// Everything [`UpdateWorkflow::apply`] needs.
#[derive(Clone)]
pub struct UpdatePlan {
    /// Instance to update.
    pub instance_id: InstanceId,
    /// Remote access for the target release.
    pub remote: Arc<dyn PackRemote>,
    /// Target release.
    pub release: ResolvedRemote,
    /// Plan produced by the review.
    pub sync_plan: SyncPlan,
    /// Environment to install.
    pub environment: Environment,
    /// Include optional artifacts.
    pub include_optional: bool,
    /// Subscription mode to keep.
    pub mode: PackMode,
    /// Release channel to record.
    pub channel: Option<ReleaseChannel>,
}

/// One update check request.
pub struct UpdateCheckRequest {
    /// Instance to check.
    pub instance_id: InstanceId,
    /// Remote access for the pack.
    pub remote: Arc<dyn PackRemote>,
    /// Which release to compare against.
    pub selector: RemoteSelector,
    /// Merge policy for the instance.
    pub policy: SyncPolicy,
    /// Environment to plan for.
    pub environment: Environment,
    /// Include optional artifacts.
    pub include_optional: bool,
    /// Bounds used while hashing the local instance.
    pub snapshot: SnapshotOptions,
}

impl UpdateCheckRequest {
    /// A client check of `selector` with the default sync policy.
    pub fn new(
        instance_id: InstanceId,
        remote: Arc<dyn PackRemote>,
        selector: RemoteSelector,
    ) -> Self {
        Self {
            instance_id,
            remote,
            selector,
            policy: SyncPolicy::default(),
            environment: Environment::Client,
            include_optional: false,
            snapshot: SnapshotOptions::default(),
        }
    }

    /// Replaces the merge policy.
    #[must_use]
    pub fn with_policy(mut self, policy: SyncPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Selects the environment.
    #[must_use]
    pub const fn with_environment(mut self, environment: Environment) -> Self {
        self.environment = environment;
        self
    }

    /// Includes optional artifacts.
    #[must_use]
    pub const fn with_optional(mut self, include: bool) -> Self {
        self.include_optional = include;
        self
    }
}

/// One rollback request.
#[derive(Clone)]
pub struct RollbackOptions {
    /// Merge policy used for the reverse plan.
    pub policy: SyncPolicy,
    /// Environment installed by the instance.
    pub environment: Environment,
    /// Bounds used while hashing the local instance.
    pub snapshot: SnapshotOptions,
    /// Remote access used for old override bytes that are not in the CAS.
    pub remote: Option<Arc<dyn PackRemote>>,
}

impl Default for RollbackOptions {
    fn default() -> Self {
        Self {
            policy: SyncPolicy::default(),
            environment: Environment::Client,
            snapshot: SnapshotOptions::default(),
            remote: None,
        }
    }
}

/// Result of a successful update or rollback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateOutcome {
    /// Instance that changed.
    pub instance_id: InstanceId,
    /// Pack id.
    pub pack_id: String,
    /// Version before the operation.
    pub from_version: Version,
    /// Version after the operation.
    pub to_version: Version,
    /// Canonical digest of the newly installed lock.
    pub lock_digest: String,
    /// Changes the executor applied.
    pub applied: Vec<AppliedAction>,
    /// Bytes fetched.
    pub bytes_downloaded: u64,
    /// Bytes removed.
    pub bytes_removed: u64,
    /// Executor run id.
    pub run_id: String,
    /// Non-fatal mirror/diagnostic notes.
    pub warnings: Vec<String>,
}

/// Update, apply and rollback over one launcher installation.
#[derive(Clone)]
pub struct UpdateWorkflow {
    instances: InstanceManager,
    downloads: DownloadManager,
    providers: ProviderRegistry,
    storage: LocalStorage,
}

impl UpdateWorkflow {
    /// Builds the workflow from the launcher seams.
    pub fn new(
        instances: InstanceManager,
        downloads: DownloadManager,
        providers: ProviderRegistry,
        storage: LocalStorage,
    ) -> Self {
        Self {
            instances,
            downloads,
            providers,
            storage,
        }
    }

    /// Resolves a selector (including a channel pointer) to an immutable release.
    pub async fn resolve(
        &self,
        remote: &dyn PackRemote,
        selector: &RemoteSelector,
    ) -> Result<ResolvedRemote, WorkflowError> {
        remote.resolve(selector).await
    }

    /// Builds the update review without applying anything.
    pub async fn check(&self, request: &UpdateCheckRequest) -> Result<UpdateReview, WorkflowError> {
        let manifest = self.instances.get(&request.instance_id).await?;
        let link = manifest
            .pack
            .clone()
            .ok_or_else(|| WorkflowError::MissingPackLink {
                instance: request.instance_id.to_string(),
            })?;
        let paths = self.instances.paths(&request.instance_id)?;
        let instance_root = paths.root().to_path_buf();
        let state = load_installed(&instance_root, &request.instance_id)?;
        let release = request.remote.resolve(&request.selector).await?;
        if release.lock.pack.id.to_string() != link.id {
            return Err(WorkflowError::PackMismatch {
                expected: link.id,
                actual: release.lock.pack.id.to_string(),
            });
        }
        let channel = request
            .selector
            .channel()
            .cloned()
            .or_else(|| link.channel.as_ref().and_then(|text| text.parse().ok()));
        let mode = link.mode;

        let base_manifest = self.base_manifest(&state, &release.manifest).await;
        let base_snapshot = InstanceSnapshot::from_lock(&state.lock, request.environment)?;
        let remote_snapshot = InstanceSnapshot::from_lock(&release.lock, request.environment)?;
        let game_dir = paths.game_dir_for(&manifest.paths.game_directory)?;
        let local_snapshot =
            InstanceSnapshot::scan_directory(&game_dir, &request.snapshot)?.snapshot;

        let base_release = ReleaseSnapshot {
            manifest: base_manifest,
            lock: state.lock.clone(),
            overrides: release_overrides(&state.lock),
            info: release_info(&state.lock, &release.manifest),
        };
        let remote_release = ReleaseSnapshot {
            manifest: release.manifest.clone(),
            lock: release.lock.clone(),
            overrides: release_overrides(&release.lock),
            info: release_info(&release.lock, &release.manifest),
        };
        let diff = diff_releases(base_release, remote_release);
        let sync_plan = plan(
            &base_snapshot,
            &local_snapshot,
            &remote_snapshot,
            &request.policy,
        )?;
        let summary = summarize(&sync_plan);
        let pending_merges = sync_plan
            .actions
            .iter()
            .filter(|action| action.kind == pack_sync::SyncActionKind::Merge)
            .map(|action| action.path.clone())
            .collect();
        let breaking = diff.breaking.clone();
        Ok(UpdateReview {
            instance_id: request.instance_id.clone(),
            pack_id: link.id,
            current_version: state.lock.pack.version.clone(),
            target_version: release.lock.pack.version.clone(),
            target_reference: release.reference.clone(),
            channel,
            diff,
            conflicts: summary.conflicts.clone(),
            download_bytes: summary.bytes_to_download,
            summary,
            sync_plan,
            breaking,
            pending_merges,
            environment: request.environment,
            include_optional: request.include_optional,
            mode,
            remote: request.remote.clone(),
            release,
        })
    }

    /// Applies a plan without external cancellation.
    pub async fn apply(&self, plan: UpdatePlan) -> Result<UpdateOutcome, WorkflowError> {
        self.apply_inner(plan, CancelToken::new()).await
    }

    /// Applies a plan with an explicit cancellation token.
    pub async fn apply_cancellable(
        &self,
        plan: UpdatePlan,
        cancellation: CancelToken,
    ) -> Result<UpdateOutcome, WorkflowError> {
        self.apply_inner(plan, cancellation).await
    }

    /// Applies a plan and checks that it targets `instance_id`.
    pub async fn apply_to(
        &self,
        instance_id: &InstanceId,
        plan: UpdatePlan,
    ) -> Result<UpdateOutcome, WorkflowError> {
        if plan.instance_id != *instance_id {
            return Err(WorkflowError::InvalidInput {
                detail: format!("plan targets `{}`, not `{instance_id}`", plan.instance_id),
            });
        }
        self.apply_inner(plan, CancelToken::new()).await
    }

    /// Rolls the instance back to the newest history entry.
    pub async fn rollback(
        &self,
        instance_id: &InstanceId,
        options: RollbackOptions,
    ) -> Result<UpdateOutcome, WorkflowError> {
        self.rollback_inner(instance_id, options).await
    }

    /// Makes sure every text merge in `plan` has both sides available before the
    /// executor touches the instance.
    ///
    /// The base side must be in the CAS: the executor can only read it from there.
    /// If the CAS misses, a disk file that still matches the base hash is a valid
    /// source (that is the "release was installed but the CAS copy was never
    /// cached" case). The remote side is read through the fetcher and ingested
    /// into the CAS, so a later rollback can use this release as its base without
    /// the old bytes being on disk or in some other cache.
    async fn prepare_merge_content(
        &self,
        plan: &SyncPlan,
        game_dir: &Path,
        fetcher: &ProviderContentFetcher,
    ) -> Result<(), WorkflowError> {
        for action in &plan.actions {
            if action.kind != pack_sync::SyncActionKind::Merge {
                continue;
            }
            let Some(merge) = action.merge.as_ref() else {
                return Err(WorkflowError::InvalidInput {
                    detail: format!(
                        "merge action for `{}` has no three-way merge plan",
                        action.path
                    ),
                });
            };
            self.ensure_base_content(action, &merge.base, game_dir)
                .await?;
            self.ingest_remote_merge_content(action, &merge.remote, fetcher)
                .await?;
        }
        Ok(())
    }

    async fn ensure_base_content(
        &self,
        action: &SyncAction,
        base: &FileFingerprint,
        game_dir: &Path,
    ) -> Result<(), WorkflowError> {
        let Some(base_hash) = base.sha256.as_deref() else {
            // no digest means the executor cannot verify the base either; let it
            // report the missing-content error with its own context
            return Ok(());
        };
        let hash = ContentHash::new(HashAlgorithm::Sha256, base_hash)?;
        if self.storage.cas().contains(&hash).await? {
            return Ok(());
        }
        let path = launcher_utils::safe_join(game_dir, &action.path)?;
        if path.is_file() {
            let verify_path = path.clone();
            let expected = hash.clone();
            let matches = tokio::task::spawn_blocking(move || {
                launcher_utils::verify_file(&verify_path, &expected)
            })
            .await
            .map_err(|error| WorkflowError::Boundary {
                boundary: "merge base verification",
                detail: error.to_string(),
            })??;
            if matches {
                self.storage.cas().put_file(&path, Some(&hash)).await?;
                return Ok(());
            }
        }
        Err(WorkflowError::MissingContent {
            path: action.path.clone(),
            detail:
                "the base copy needed for a text merge is not in the content store; choose replace or keep for this file"
                    .to_owned(),
        })
    }

    async fn ingest_remote_merge_content(
        &self,
        action: &SyncAction,
        remote: &FileFingerprint,
        fetcher: &ProviderContentFetcher,
    ) -> Result<(), WorkflowError> {
        let Some(remote_hash) = remote.sha256.as_deref() else {
            return Ok(());
        };
        let hash = ContentHash::new(HashAlgorithm::Sha256, remote_hash)?;
        if self.storage.cas().contains(&hash).await? {
            return Ok(());
        }
        let bytes = fetcher.read(ContentSide::Remote, action).await?;
        // put_reader verifies the digest before committing the object, so a
        // remote that changed under us never poisons the CAS
        self.storage
            .cas()
            .put_reader(Some(&hash), bytes.as_slice())
            .await?;
        Ok(())
    }

    async fn base_manifest(
        &self,
        state: &InstalledPackState,
        fallback: &PackManifest,
    ) -> PackManifest {
        if let Some(release_id) = &state.release_id
            && let Ok(Some(record)) = self
                .instances
                .database()
                .pack_releases()
                .get(release_id)
                .await
            && let Some(json) = record.manifest_json
            && let Ok(manifest) = serde_json::from_str::<PackManifest>(&json)
        {
            return manifest;
        }
        let mut manifest = fallback.clone();
        manifest.id = state.lock.pack.id.clone();
        manifest.version = state.lock.pack.version.clone();
        manifest
    }

    async fn apply_inner(
        &self,
        plan: UpdatePlan,
        cancellation: CancelToken,
    ) -> Result<UpdateOutcome, WorkflowError> {
        let manifest = self.instances.get(&plan.instance_id).await?;
        let link = manifest
            .pack
            .clone()
            .ok_or_else(|| WorkflowError::MissingPackLink {
                instance: plan.instance_id.to_string(),
            })?;
        if plan.release.lock.pack.id.to_string() != link.id {
            return Err(WorkflowError::PackMismatch {
                expected: link.id,
                actual: plan.release.lock.pack.id.to_string(),
            });
        }
        let paths = self.instances.paths(&plan.instance_id)?;
        let instance_root = paths.root().to_path_buf();
        let game_dir = paths.game_dir_for(&manifest.paths.game_directory)?;
        let state = load_installed(&instance_root, &plan.instance_id)?;
        if let Some(base) = &plan.sync_plan.base_lock_digest
            && base != &state.lock_digest
        {
            return Err(WorkflowError::StalePlan {
                detail: format!(
                    "the plan was built from {base}, the instance has {}",
                    state.lock_digest
                ),
            });
        }
        ensure_runtime_unchanged(&state.lock, &plan.release.lock)?;
        let conflict_count = plan.sync_plan.conflicts().count();
        if conflict_count > 0 {
            return Err(WorkflowError::ConflictsPending {
                count: conflict_count,
            });
        }

        let work = pack_state_dir(&instance_root).join(WORK_DIR);
        create_dir_all(&work)?;
        let fetcher = ProviderContentFetcher::new(
            self.storage.clone(),
            self.downloads.clone(),
            self.providers.clone(),
            plan.remote.clone(),
            plan.release.clone(),
            cancellation.clone(),
            work.clone(),
        );
        self.prepare_merge_content(&plan.sync_plan, &game_dir, &fetcher)
            .await?;

        let executor = SyncExecutor::new(
            game_dir.clone(),
            pack_state_dir(&instance_root).join(STAGING_DIR),
            pack_state_dir(&instance_root).join(ROLLBACK_DIR),
        );

        let old_base = load_base_manifest(&instance_root, &plan.instance_id)?;
        let old_manifest = self.base_manifest(&state, &plan.release.manifest).await;
        let references = read_provenance(&instance_root);
        let mut history = load_history(&instance_root)?;
        history.push(PackHistoryEntry {
            state: state.clone(),
            base: old_base.clone(),
            manifest: old_manifest,
            reference: references
                .as_ref()
                .and_then(|provenance| provenance.remote.as_ref())
                .map(|remote| remote.reference.clone()),
            channel: references
                .as_ref()
                .and_then(|provenance| provenance.remote.as_ref())
                .and_then(|remote| remote.channel.clone()),
        });
        write_history(&instance_root, &history)?;

        let runs_before = run_ids(&executor);
        let sync_cancel = Cancellation::new();
        let bridge = tokio::spawn({
            let token = cancellation.clone();
            let sync_cancel = sync_cancel.clone();
            async move {
                token.cancelled().await;
                sync_cancel.cancel();
            }
        });

        let executed = executor
            .execute(&plan.sync_plan, &fetcher, &sync_cancel)
            .await;
        bridge.abort();

        let report = match executed {
            Ok(report) => report,
            Err(error) => {
                recover_runs(&executor, &runs_before);
                pop_history(&instance_root, &mut history)?;
                return Err(match error {
                    pack_sync::SyncError::Cancelled => WorkflowError::Cancelled,
                    other => WorkflowError::Sync(other),
                });
            }
        };
        if !report.conflicts.is_empty() {
            let _ = executor.rollback(&report.rollback);
            pop_history(&instance_root, &mut history)?;
            return Err(WorkflowError::ConflictsPending {
                count: report.conflicts.len(),
            });
        }

        let channel = plan
            .channel
            .clone()
            .or_else(|| {
                plan.release
                    .lock
                    .release
                    .as_ref()
                    .map(|r| r.channel.clone())
            })
            .unwrap_or_else(|| plan.release.manifest.distribution.default_channel.clone());
        let release_id = self
            .upsert_release(&plan.release, &channel)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(error = %error, "could not upsert pack release");
                OperationId::new().to_string()
            });
        let (installed, base) = build_installed_state(
            &plan.release,
            plan.environment,
            plan.include_optional,
            release_id.clone(),
        )?;

        if let Err(error) = write_installed(&instance_root, &installed, &base) {
            let _ = executor.rollback(&report.rollback);
            let _ = write_installed(&instance_root, &state, &old_base);
            pop_history(&instance_root, &mut history)?;
            return Err(error);
        }
        update_remote_provenance(&instance_root, &plan.release, Some(&channel));

        let mut warnings = self
            .mirror_update(&plan, &installed, &release_id, &report)
            .await;
        if let Err(error) = self
            .instances
            .set_pack(
                &plan.instance_id,
                Some(PackLink {
                    id: plan.release.lock.pack.id.to_string(),
                    release: Some(plan.release.lock.pack.version.to_string()),
                    channel: plan.channel.as_ref().map(ToString::to_string),
                    mode: plan.mode,
                }),
            )
            .await
        {
            warnings.push(format!("could not update the instance pack link: {error}"));
        }

        Ok(outcome(
            &plan.instance_id,
            &installed,
            state.lock.pack.version.clone(),
            &report,
            warnings,
        ))
    }

    async fn rollback_inner(
        &self,
        instance_id: &InstanceId,
        options: RollbackOptions,
    ) -> Result<UpdateOutcome, WorkflowError> {
        let manifest = self.instances.get(instance_id).await?;
        let paths = self.instances.paths(instance_id)?;
        let instance_root = paths.root().to_path_buf();
        let game_dir = paths.game_dir_for(&manifest.paths.game_directory)?;
        let current = load_installed(&instance_root, instance_id)?;
        let current_base = load_base_manifest(&instance_root, instance_id)?;
        let mut history = load_history(&instance_root)?;
        let entry = history.pop().ok_or_else(|| WorkflowError::NoRollback {
            instance: instance_id.to_string(),
        })?;
        let target = ResolvedRemote::new(
            entry
                .reference
                .clone()
                .unwrap_or_else(|| "history".to_owned()),
            None,
            None,
            entry.manifest.clone(),
            entry.state.lock.clone(),
        )?;
        ensure_runtime_unchanged(&current.lock, &target.lock)?;

        let base_snapshot = InstanceSnapshot::from_lock(&current.lock, options.environment)?;
        let remote_snapshot = InstanceSnapshot::from_lock(&target.lock, options.environment)?;
        let local_snapshot =
            InstanceSnapshot::scan_directory(&game_dir, &options.snapshot)?.snapshot;
        let sync_plan = plan(
            &base_snapshot,
            &local_snapshot,
            &remote_snapshot,
            &options.policy,
        )?;
        if sync_plan.conflicts().next().is_some() {
            return Err(WorkflowError::ConflictsPending {
                count: sync_plan.conflicts().count(),
            });
        }

        let remote: Arc<dyn PackRemote> =
            options.remote.clone().unwrap_or_else(|| Arc::new(NoRemote));
        let cancellation = CancelToken::new();
        let work = pack_state_dir(&instance_root).join(WORK_DIR);
        create_dir_all(&work)?;
        let fetcher = ProviderContentFetcher::new(
            self.storage.clone(),
            self.downloads.clone(),
            self.providers.clone(),
            remote,
            target.clone(),
            cancellation.clone(),
            work,
        );
        self.prepare_merge_content(&sync_plan, &game_dir, &fetcher)
            .await?;
        let executor = SyncExecutor::new(
            game_dir,
            pack_state_dir(&instance_root).join(STAGING_DIR),
            pack_state_dir(&instance_root).join(ROLLBACK_DIR),
        );
        let runs_before = run_ids(&executor);
        let sync_cancel = Cancellation::new();
        let bridge = tokio::spawn({
            let token = cancellation.clone();
            let sync_cancel = sync_cancel.clone();
            async move {
                token.cancelled().await;
                sync_cancel.cancel();
            }
        });
        let executed = executor.execute(&sync_plan, &fetcher, &sync_cancel).await;
        bridge.abort();
        let report = match executed {
            Ok(report) => report,
            Err(error) => {
                recover_runs(&executor, &runs_before);
                return Err(match error {
                    pack_sync::SyncError::Cancelled => WorkflowError::Cancelled,
                    other => WorkflowError::Sync(other),
                });
            }
        };
        if !report.conflicts.is_empty() {
            let _ = executor.rollback(&report.rollback);
            return Err(WorkflowError::ConflictsPending {
                count: report.conflicts.len(),
            });
        }
        if let Err(error) = write_installed(&instance_root, &entry.state, &entry.base) {
            let _ = executor.rollback(&report.rollback);
            let _ = write_installed(&instance_root, &current, &current_base);
            return Err(error);
        }
        update_remote_provenance_reference(
            &instance_root,
            entry.reference.as_deref(),
            entry.channel.as_deref(),
            &entry.state.pack_version,
        );
        write_history(&instance_root, &history)?;
        let mut warnings = Vec::new();
        if let Err(error) = self.mirror_rollback(instance_id, &entry.state).await {
            warnings.push(error);
        }
        if let Err(error) = self
            .instances
            .set_pack(
                instance_id,
                Some(PackLink {
                    id: entry.state.pack_id.clone(),
                    release: Some(entry.state.pack_version.clone()),
                    channel: entry.channel.clone(),
                    mode: PackMode::Track,
                }),
            )
            .await
        {
            warnings.push(format!("could not update the instance pack link: {error}"));
        }
        Ok(outcome(
            instance_id,
            &entry.state,
            current.lock.pack.version.clone(),
            &report,
            warnings,
        ))
    }

    async fn mirror_rollback(
        &self,
        instance_id: &InstanceId,
        state: &InstalledPackState,
    ) -> Result<(), String> {
        let database = self.instances.database();
        let now = now_unix();
        match database
            .pack_installs()
            .get_by_instance(instance_id.as_str())
            .await
        {
            Ok(Some(record)) => database
                .pack_installs()
                .record_release(
                    &record.id,
                    state.release_id.as_deref(),
                    Some(&state.lock_digest),
                    now,
                )
                .await
                .map(|_| ())
                .map_err(|error| format!("could not record the rollback release: {error}")),
            Ok(None) => Ok(()),
            Err(error) => Err(format!("could not read pack install row: {error}")),
        }
    }

    async fn ensure_pack_row(&self, pack_id: &str, name: &str) -> Result<(), WorkflowError> {
        let database = self.instances.database();
        let now = now_unix();
        let existing = database.packs().get(pack_id).await?;
        let (source_type, source_url, created_at) = match existing {
            Some(record) => (record.source_type, record.source_url, record.created_at),
            None => (launcher_db::PackSourceType::Git, None, now),
        };
        database
            .packs()
            .upsert(&PackRecord {
                id: pack_id.to_owned(),
                name: name.to_owned(),
                slug: Some(pack_id.to_owned()),
                description: None,
                source_type,
                source_url,
                created_at,
                updated_at: now,
            })
            .await?;
        Ok(())
    }

    async fn upsert_release(
        &self,
        release: &ResolvedRemote,
        channel: &ReleaseChannel,
    ) -> Result<String, WorkflowError> {
        let now = now_unix();
        let pack_id = release.lock.pack.id.to_string();
        // pack_releases has a FK to packs, so the pack row has to exist first.
        self.ensure_pack_row(&pack_id, &release.manifest.name)
            .await?;
        let manifest_json = serde_json::to_string(&release.manifest)?;
        let id = self
            .instances
            .database()
            .pack_releases()
            .upsert(&PackReleaseRecord {
                id: OperationId::new().to_string(),
                pack_id: release.lock.pack.id.to_string(),
                version: release.lock.pack.version.to_string(),
                channel: db_channel(channel),
                commit_ref: release
                    .tag
                    .clone()
                    .or_else(|| Some(release.reference.clone())),
                lock_digest: Some(release.digest.to_string()),
                manifest_json: Some(manifest_json),
                published_at: None,
                created_at: now,
            })
            .await?;
        Ok(id)
    }

    async fn mirror_update(
        &self,
        plan: &UpdatePlan,
        installed: &InstalledPackState,
        release_id: &str,
        report: &ExecutionReport,
    ) -> Vec<String> {
        let mut warnings = Vec::new();
        let database = self.instances.database();
        let now = now_unix();
        let pack_id = plan.release.lock.pack.id.to_string();
        let install_id = match database
            .pack_installs()
            .get_by_instance(plan.instance_id.as_str())
            .await
        {
            Ok(Some(record)) => record.id,
            Ok(None) => {
                let id = OperationId::new().to_string();
                let record = PackInstallRecord {
                    id: id.clone(),
                    instance_id: plan.instance_id.to_string(),
                    pack_id: pack_id.clone(),
                    release_id: Some(release_id.to_owned()),
                    base_release_id: Some(release_id.to_owned()),
                    mode: db_mode(plan.mode),
                    state: PackInstallState::Ready,
                    lock_digest: Some(installed.lock_digest.clone()),
                    installed_at: now,
                    updated_at: now,
                };
                if let Err(error) = database.pack_installs().upsert(&record).await {
                    warnings.push(format!("could not create pack install row: {error}"));
                    return warnings;
                }
                id
            }
            Err(error) => {
                warnings.push(format!("could not read pack install row: {error}"));
                return warnings;
            }
        };
        if let Err(error) = self
            .ensure_pack_row(&pack_id, &plan.release.manifest.name)
            .await
        {
            warnings.push(format!("could not mirror pack row: {error}"));
        }
        if let Err(error) = database
            .pack_installs()
            .record_release(
                &install_id,
                Some(release_id),
                Some(&installed.lock_digest),
                now,
            )
            .await
        {
            warnings.push(format!("could not record installed release: {error}"));
        }
        if let Err(error) = database
            .pack_installs()
            .set_mode(&install_id, db_mode(plan.mode), now)
            .await
        {
            warnings.push(format!("could not record pack mode: {error}"));
        }
        for action in &report.applied {
            let row = PackSyncStateRecord {
                id: OperationId::new().to_string(),
                pack_install_id: install_id.clone(),
                file_path: action.path.clone(),
                policy: db_policy(pack_core::FilePolicy::default_for(&action.path)),
                base_hash: None,
                local_hash: plan_remote_hash(&plan.sync_plan, &action.path),
                remote_hash: plan_remote_hash(&plan.sync_plan, &action.path),
                state: SyncState::InSync,
                updated_at: now,
            };
            if let Err(error) = database.pack_sync_states().upsert(&row).await {
                warnings.push(format!("could not mirror sync state: {error}"));
                break;
            }
        }
        warnings
    }
}

impl std::fmt::Debug for UpdateWorkflow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("UpdateWorkflow")
            .finish_non_exhaustive()
    }
}

fn load_installed(
    instance_root: &Path,
    instance_id: &InstanceId,
) -> Result<InstalledPackState, WorkflowError> {
    let path = installed_state_path(instance_root);
    if !path.is_file() {
        return Err(WorkflowError::MissingInstalledState {
            instance: instance_id.to_string(),
            path,
        });
    }
    Ok(read_json(&path)?)
}

fn load_base_manifest(
    instance_root: &Path,
    instance_id: &InstanceId,
) -> Result<PackBaseManifest, WorkflowError> {
    let path = pack_state_dir(instance_root).join(BASE_MANIFEST_FILE);
    if !path.is_file() {
        return Err(WorkflowError::MissingInstalledState {
            instance: instance_id.to_string(),
            path,
        });
    }
    Ok(read_json(&path)?)
}

fn load_history(instance_root: &Path) -> Result<PackStateHistory, WorkflowError> {
    let path = pack_state_dir(instance_root).join(HISTORY_FILE);
    if !path.is_file() {
        return Ok(PackStateHistory::default());
    }
    Ok(read_json(&path)?)
}

fn write_history(instance_root: &Path, history: &PackStateHistory) -> Result<(), WorkflowError> {
    let path = pack_state_dir(instance_root).join(HISTORY_FILE);
    atomic_write_json(path, history)?;
    Ok(())
}

fn pop_history(instance_root: &Path, history: &mut PackStateHistory) -> Result<(), WorkflowError> {
    history.pop();
    write_history(instance_root, history)
}

fn write_installed(
    instance_root: &Path,
    state: &InstalledPackState,
    base: &PackBaseManifest,
) -> Result<(), WorkflowError> {
    let dir = pack_state_dir(instance_root);
    create_dir_all(&dir)?;
    atomic_write_json(dir.join(INSTALLED_PACK_FILE), state)?;
    atomic_write_json(dir.join(BASE_MANIFEST_FILE), base)?;
    Ok(())
}

fn read_provenance(instance_root: &Path) -> Option<ImportProvenance> {
    let path = pack_state_dir(instance_root).join(PROVENANCE_FILE);
    if !path.is_file() {
        return None;
    }
    read_json(&path).ok()
}

fn update_remote_provenance(
    instance_root: &Path,
    release: &ResolvedRemote,
    channel: Option<&ReleaseChannel>,
) {
    update_remote_provenance_reference(
        instance_root,
        Some(&release.reference),
        channel.map(ReleaseChannel::as_str),
        &release.lock.pack.version.to_string(),
    );
}

fn update_remote_provenance_reference(
    instance_root: &Path,
    reference: Option<&str>,
    channel: Option<&str>,
    version: &str,
) {
    let Some(mut provenance) = read_provenance(instance_root) else {
        return;
    };
    let Some(remote) = provenance.remote.as_mut() else {
        return;
    };
    if let Some(reference) = reference {
        remote.reference = reference.to_owned();
    }
    remote.channel = channel.map(str::to_owned);
    remote.pack_version = version.to_owned();
    provenance.recorded_at = now_unix();
    let path = pack_state_dir(instance_root).join(PROVENANCE_FILE);
    if let Err(error) = atomic_write_json(path, &provenance) {
        tracing::warn!(error = %error, "could not update pack provenance");
    }
}

fn release_overrides(lock: &PackLock) -> Vec<OverrideFile> {
    let mut files = Vec::new();
    for (scope, entries) in [
        (pack_diff::OverrideScope::Common, &lock.overrides.common),
        (pack_diff::OverrideScope::Client, &lock.overrides.client),
        (pack_diff::OverrideScope::Server, &lock.overrides.server),
    ] {
        for entry in entries {
            files.push(OverrideFile::from_entry(scope, entry, None));
        }
    }
    files
}

fn release_info(lock: &PackLock, manifest: &PackManifest) -> ReleaseInfo {
    match &lock.release {
        Some(release) => ReleaseInfo {
            license: manifest.license.clone(),
            sources: Vec::new(),
            channel: release.channel.clone(),
            git_tag: release.git_tag.clone(),
            min_launcher_version: release.min_launcher_version.clone(),
        },
        None => ReleaseInfo::new(manifest.distribution.default_channel.clone()),
    }
}

fn build_installed_state(
    release: &ResolvedRemote,
    environment: Environment,
    include_optional: bool,
    release_id: String,
) -> Result<(InstalledPackState, PackBaseManifest), WorkflowError> {
    let mut lock = release.lock.clone();
    lock.artifacts.retain(|artifact| {
        if !artifact.side.applies_to(environment) {
            return false;
        }
        let optional = !artifact.required || artifact.side.is_optional();
        include_optional || !optional
    });
    if environment == Environment::Server {
        lock.overrides.client.clear();
    } else {
        lock.overrides.server.clear();
    }
    // the installed lock describes what is on disk, not the published release;
    // a release block would carry the digest of the unfiltered remote lock
    lock.release = None;
    lock.stage = LockStage::Final;
    let digest = pack_lock::digest::compute(&lock)?;
    let now = now_unix();

    let mut artifacts = Vec::with_capacity(lock.artifacts.len());
    let mut base_files = Vec::new();
    for artifact in &lock.artifacts {
        let sha256 =
            artifact
                .hashes
                .sha256
                .clone()
                .ok_or_else(|| WorkflowError::InconsistentRemote {
                    detail: format!("final artifact `{}` has no SHA-256", artifact.id),
                })?;
        let optional = !artifact.required || artifact.side.is_optional();
        artifacts.push(InstalledArtifact {
            id: artifact.id.to_string(),
            target: artifact.target.clone(),
            size: artifact.size,
            sha256: sha256.clone(),
            side: artifact.side,
            optional,
        });
        base_files.push(BaseFile {
            path: artifact.target.clone(),
            size: artifact.size,
            sha256,
            policy: FilePolicy::default_for(&artifact.target),
            origin: "artifact".to_owned(),
        });
    }

    let mut overrides = Vec::new();
    for (scope, entries) in [
        (OverrideScope::Common, &lock.overrides.common),
        (OverrideScope::Client, &lock.overrides.client),
        (OverrideScope::Server, &lock.overrides.server),
    ] {
        for entry in entries {
            let sha256 = entry.hashes.sha256.clone().unwrap_or_default();
            let policy = FilePolicy::default_for(&entry.path);
            overrides.push(InstalledOverride {
                scope,
                path: entry.path.clone(),
                size: entry.size,
                sha256: sha256.clone(),
                policy,
            });
            base_files.push(BaseFile {
                path: entry.path.clone(),
                size: entry.size,
                sha256,
                policy,
                origin: "override".to_owned(),
            });
        }
    }
    base_files.sort_by(|left, right| left.path.cmp(&right.path));

    let state = InstalledPackState {
        schema_version: 1,
        pack_id: lock.pack.id.to_string(),
        pack_version: lock.pack.version.to_string(),
        release_id: Some(release_id),
        lock_digest: digest.to_string(),
        stage: LockStage::Final,
        installed_at: now,
        lock,
        artifacts,
        overrides,
    };
    let base = PackBaseManifest {
        schema_version: 1,
        pack_id: state.pack_id.clone(),
        pack_version: state.pack_version.clone(),
        lock_digest: state.lock_digest.clone(),
        files: base_files,
    };
    Ok((state, base))
}

fn ensure_runtime_unchanged(current: &PackLock, target: &PackLock) -> Result<(), WorkflowError> {
    let before = runtime_key(current);
    let after = runtime_key(target);
    if before != after {
        return Err(WorkflowError::RuntimeChangeRequiresReinstall {
            from: before,
            to: after,
        });
    }
    Ok(())
}

fn runtime_key(lock: &PackLock) -> String {
    let loader = lock
        .runtime
        .loader
        .as_ref()
        .map(|loader| format!("{} {}", loader.loader_type, loader.version))
        .unwrap_or_else(|| "vanilla".to_owned());
    format!("minecraft {} / {loader}", lock.runtime.game.version)
}

fn outcome(
    instance_id: &InstanceId,
    installed: &InstalledPackState,
    from_version: Version,
    report: &ExecutionReport,
    warnings: Vec<String>,
) -> UpdateOutcome {
    UpdateOutcome {
        instance_id: instance_id.clone(),
        pack_id: installed.pack_id.clone(),
        from_version,
        to_version: installed.lock.pack.version.clone(),
        lock_digest: installed.lock_digest.clone(),
        applied: report.applied.clone(),
        bytes_downloaded: report.bytes_downloaded,
        bytes_removed: report.bytes_removed,
        run_id: report.run_id.clone(),
        warnings,
    }
}

fn run_ids(executor: &SyncExecutor) -> Vec<String> {
    let root = executor.backup_root();
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect()
}

fn recover_runs(executor: &SyncExecutor, before: &[String]) {
    let known: BTreeMap<String, ()> = before.iter().cloned().map(|id| (id, ())).collect();
    for run in run_ids(executor) {
        if known.contains_key(&run) {
            continue;
        }
        let recovered = match executor.read_descriptor(&run) {
            Ok(descriptor) => match executor.rollback(&descriptor) {
                Ok(_) => true,
                Err(error) => {
                    tracing::warn!(run, error = %error, "could not roll back a failed sync run");
                    false
                }
            },
            Err(error) => {
                tracing::warn!(run, error = %error, "could not read a failed sync descriptor");
                false
            }
        };
        if recovered {
            let _ = remove_dir_all_retry(executor.backup_root().join(&run));
        }
    }
}

fn plan_remote_hash(plan: &SyncPlan, path: &str) -> Option<String> {
    plan.action(path)
        .and_then(|action| action.remote.as_ref())
        .and_then(|remote| remote.sha256.clone())
}

fn db_channel(channel: &ReleaseChannel) -> PackChannel {
    match channel {
        ReleaseChannel::Stable => PackChannel::Stable,
        ReleaseChannel::Beta => PackChannel::Beta,
        ReleaseChannel::Alpha => PackChannel::Alpha,
        ReleaseChannel::Development | ReleaseChannel::Custom(_) => PackChannel::Dev,
    }
}

fn db_mode(mode: PackMode) -> PackInstallMode {
    match mode {
        PackMode::Snapshot => PackInstallMode::Snapshot,
        PackMode::Track => PackInstallMode::Track,
        PackMode::AutoUpdate => PackInstallMode::AutoUpdate,
    }
}

fn db_policy(policy: FilePolicy) -> DbFilePolicy {
    match policy {
        FilePolicy::Managed => DbFilePolicy::Managed,
        FilePolicy::UserData => DbFilePolicy::UserData,
        FilePolicy::Mergeable => DbFilePolicy::Mergeable,
        FilePolicy::Preserve => DbFilePolicy::Preserve,
        FilePolicy::Generated => DbFilePolicy::Generated,
    }
}

/// Remote used when a rollback has no provider access and every old override is
/// already in the CAS. Any byte request is a typed missing-content error.
struct NoRemote;

#[async_trait]
impl PackRemote for NoRemote {
    async fn resolve(&self, _selector: &RemoteSelector) -> Result<ResolvedRemote, WorkflowError> {
        Err(WorkflowError::MissingContent {
            path: "pack.lock.json".to_owned(),
            detail: "no remote is attached to this rollback".to_owned(),
        })
    }

    async fn read_pack_file(
        &self,
        _release: &ResolvedRemote,
        path: &str,
    ) -> Result<Vec<u8>, WorkflowError> {
        Err(WorkflowError::MissingContent {
            path: path.to_owned(),
            detail: "no remote is attached to this rollback".to_owned(),
        })
    }

    async fn read_override(
        &self,
        _release: &ResolvedRemote,
        _scope: SyncOverrideScope,
        path: &str,
    ) -> Result<Vec<u8>, WorkflowError> {
        Err(WorkflowError::MissingContent {
            path: path.to_owned(),
            detail: "no remote is attached to this rollback".to_owned(),
        })
    }
}
