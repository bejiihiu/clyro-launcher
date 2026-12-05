//! The three-way plan.
//!
//! `base` is the release the instance was installed from, `local` is the disk
//! as it is now, `remote` is the release the user wants to move to. For every
//! path the plan says exactly one thing: download, replace, delete, keep, merge,
//! ask the user, or skip.
//!
//! The classification is the nine-cell [`FileChangeKind`] table from
//! `pack-diff`; this module owns the decision that follows it. The decision is a
//! pure function of the cell and the resolved policy, so the same inputs always
//! produce the same plan. Content is only consulted for a text merge, and only
//! when a [`MergeSource`] is supplied.
//!
//! Safety rules that are not negotiable:
//!
//! - `user_data` and `preserve` files are never written automatically unless the
//!   user explicitly configured a strategy for that path;
//! - a remote deletion only removes files the pack owns, and always with a
//!   backup;
//! - a binary or oversized merge is a conflict, never a best-effort splice.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use launcher_utils::{HashAlgorithm, hash_reader};
use pack_core::{ArtifactSource, FilePolicy};
use pack_diff::{FileChangeKind, FileFingerprint};
use serde::{Deserialize, Serialize};

use crate::error::SyncError;
use crate::merge::{self, MergeBlocker, MergeLimits, MergeOutcome};
use crate::policy::{CompiledPolicy, MergeStrategy, ResolvedPolicy, SyncPolicy};
use crate::snapshot::{InstanceSnapshot, OverrideScope, SnapshotFile, SnapshotFileKind};

/// Which side of the merge a byte slice comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ContentSide {
    /// Last installed release.
    Base,
    /// Current instance.
    Local,
    /// Target release.
    Remote,
}

impl ContentSide {
    /// Short label used in errors and logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Base => "base",
            Self::Local => "local",
            Self::Remote => "remote",
        }
    }
}

/// Supplies bytes when a plan wants to resolve a text conflict.
///
/// The base release is not stored in the instance, so a real implementation
/// usually pulls it from the content-addressed store; the remote side comes from
/// the release archive or a download. Both are injected, which keeps this crate
/// free of storage and network dependencies.
pub trait MergeSource {
    /// Read one side of one path, bounded by `limits`. `None` means the bytes are
    /// not available.
    fn read(
        &self,
        side: ContentSide,
        path: &str,
        limits: &MergeLimits,
    ) -> Result<Option<Vec<u8>>, SyncError>;
}

/// A [`MergeSource`] backed by three directories.
#[derive(Clone, Debug, Default)]
pub struct DirectoryMergeSource {
    /// Directory holding the base release content.
    pub base: Option<PathBuf>,
    /// Directory holding the current instance content.
    pub local: Option<PathBuf>,
    /// Directory holding the target release content.
    pub remote: Option<PathBuf>,
}

impl DirectoryMergeSource {
    /// Use three roots. Any side may be absent.
    pub fn new(base: Option<PathBuf>, local: Option<PathBuf>, remote: Option<PathBuf>) -> Self {
        Self {
            base,
            local,
            remote,
        }
    }
}

impl MergeSource for DirectoryMergeSource {
    fn read(
        &self,
        side: ContentSide,
        path: &str,
        limits: &MergeLimits,
    ) -> Result<Option<Vec<u8>>, SyncError> {
        let root = match side {
            ContentSide::Base => self.base.as_ref(),
            ContentSide::Local => self.local.as_ref(),
            ContentSide::Remote => self.remote.as_ref(),
        };
        let Some(root) = root else {
            return Ok(None);
        };
        let full = launcher_utils::safe_join(root, path)?;
        if !full.is_file() {
            return Ok(None);
        }
        Ok(Some(merge::read_merge_file(&full, limits)?))
    }
}

/// Where the bytes for one action come from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ContentSource {
    /// A resolved artifact with a provider source.
    Artifact {
        /// Original source record from the lock.
        source: ArtifactSource,
    },
    /// A file from an override layer inside the pack archive.
    Override {
        /// Layer the file lives in.
        scope: OverrideScope,
        /// Instance-relative path, also used inside the layer.
        path: String,
    },
}

/// What the executor has to fetch for one action.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadSpec {
    /// Resolvable content location.
    pub source: ContentSource,
    /// Expected size.
    pub size: u64,
    /// Expected SHA-256, when the lock recorded one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// The three fingerprints a text merge needs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergePlan {
    /// State in the last installed release.
    pub base: FileFingerprint,
    /// State on disk now.
    pub local: FileFingerprint,
    /// State in the target release.
    pub remote: FileFingerprint,
}

/// Why a path needs a human decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictReason {
    /// Both sides changed the same file differently.
    BothChanged,
    /// The file is user-owned and no explicit strategy allows a write.
    PolicyProtected,
    /// The strategy for this path is `ask`.
    StrategyAsk,
    /// A merge was requested but the content is binary or not UTF-8.
    BinaryContent,
    /// A merge was requested but the file is above the merge cap.
    TooLarge,
    /// A merge needs three sides and one side has no available bytes.
    ContentUnavailable,
}

impl ConflictReason {
    /// Short explanation for the update-review list.
    pub const fn summary(self) -> &'static str {
        match self {
            Self::BothChanged => "both sides changed the file",
            Self::PolicyProtected => "the file belongs to the user",
            Self::StrategyAsk => "the policy asks before writing",
            Self::BinaryContent => "binary content cannot be merged",
            Self::TooLarge => "the file is too large to merge",
            Self::ContentUnavailable => "the base or remote content is unavailable",
        }
    }
}

/// Details attached to a [`SyncActionKind::Conflict`] action.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConflictInfo {
    /// Why the decision is needed.
    pub reason: ConflictReason,
    /// Identity of the marked-up merge text, when a merge ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged: Option<FileFingerprint>,
    /// Number of conflict regions in the marked-up text.
    #[serde(default)]
    pub hunks: usize,
    /// Extra detail when a merge could not run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker: Option<MergeBlocker>,
}

/// What the executor should do with one path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncActionKind {
    /// Fetch a file that does not exist locally.
    Download,
    /// Overwrite a local file with release content.
    Replace,
    /// Remove a pack-owned file after backing it up.
    Delete,
    /// Leave the local content alone.
    Keep,
    /// Write the result of a clean text merge.
    Merge,
    /// Stop and ask the user.
    Conflict,
    /// Nothing to do.
    Skip,
}

impl SyncActionKind {
    /// Wire token.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Download => "download",
            Self::Replace => "replace",
            Self::Delete => "delete",
            Self::Keep => "keep",
            Self::Merge => "merge",
            Self::Conflict => "conflict",
            Self::Skip => "skip",
        }
    }

    /// True when the executor changes the filesystem.
    pub const fn writes(self) -> bool {
        matches!(
            self,
            Self::Download | Self::Replace | Self::Delete | Self::Merge
        )
    }

    /// True when the action is a real change to the instance or to the plan.
    pub const fn is_change(self) -> bool {
        !matches!(self, Self::Skip | Self::Keep)
    }
}

/// Why the planner chose an action. Stable enough to show in the UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncReason {
    /// All three sides agree.
    AlreadySynced,
    /// The release changed the file and the instance did not.
    RemoteUpdated,
    /// The release added a file.
    RemoteAdded,
    /// The instance changed the file and the release did not.
    LocalChangeKept,
    /// The instance added a file the release does not know.
    LocalAdditionKept,
    /// The instance deleted a file; the policy accepts the deletion.
    LocalDeletionKept,
    /// A generated file is recreated from release metadata.
    GeneratedRestored,
    /// The release removed a file and the instance did not touch it.
    RemoteDeleted,
    /// User data is not managed by the pack.
    UserDataNotManaged,
    /// The policy protects a user-owned file.
    PolicyProtected,
    /// Both sides differ and the user has to choose.
    ConflictNeedsDecision,
    /// A text merge completed and is ready to write.
    MergeClean,
    /// A text merge was requested but has to run at apply time.
    MergePending,
    /// A text merge produced markers.
    MergeConflict,
    /// Explicit strategy: put the release default back.
    ResetToDefault,
    /// The path is on the ignore list.
    Excluded,
}

impl SyncReason {
    /// Wire token.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AlreadySynced => "already_synced",
            Self::RemoteUpdated => "remote_updated",
            Self::RemoteAdded => "remote_added",
            Self::LocalChangeKept => "local_change_kept",
            Self::LocalAdditionKept => "local_addition_kept",
            Self::LocalDeletionKept => "local_deletion_kept",
            Self::GeneratedRestored => "generated_restored",
            Self::RemoteDeleted => "remote_deleted",
            Self::UserDataNotManaged => "user_data_not_managed",
            Self::PolicyProtected => "policy_protected",
            Self::ConflictNeedsDecision => "conflict_needs_decision",
            Self::MergeClean => "merge_clean",
            Self::MergePending => "merge_pending",
            Self::MergeConflict => "merge_conflict",
            Self::ResetToDefault => "reset_to_default",
            Self::Excluded => "excluded",
        }
    }
}

/// One decision for one path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncAction {
    /// Instance-relative path.
    pub path: String,
    /// Operation to perform.
    pub kind: SyncActionKind,
    /// Why it was chosen.
    pub reason: SyncReason,
    /// Ownership that applied.
    pub policy: FilePolicy,
    /// Conflict strategy that applied.
    pub strategy: MergeStrategy,
    /// True when the strategy came from a user rule, not from the ownership
    /// default. The executor uses this to refuse automatic writes to
    /// `user_data`/`preserve` files.
    pub explicit_strategy: bool,
    /// Local state at plan time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<FileFingerprint>,
    /// Remote state at plan time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<FileFingerprint>,
    /// Expected content after the action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<FileFingerprint>,
    /// What to fetch for downloads, replacements and merges.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download: Option<DownloadSpec>,
    /// The three fingerprints of a merge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge: Option<MergePlan>,
    /// Why a decision is needed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict: Option<ConflictInfo>,
    /// True when the original file must be copied to the rollback area first.
    pub backup: bool,
}

impl SyncAction {
    /// True when the executor has to fetch something for this action.
    pub const fn needs_fetch(&self) -> bool {
        matches!(
            self.kind,
            SyncActionKind::Download | SyncActionKind::Replace | SyncActionKind::Merge
        )
    }
}

/// A complete, deterministic sync plan.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncPlan {
    /// One action per path, sorted by path.
    pub actions: Vec<SyncAction>,
    /// Digest of the base lock, when the base came from one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_lock_digest: Option<String>,
    /// Digest of the target lock, when the remote came from one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_lock_digest: Option<String>,
    /// Merge bounds used while planning; the executor uses the same values.
    pub merge_limits: MergeLimits,
}

impl SyncPlan {
    /// True when no path appears at all.
    pub fn is_empty(&self) -> bool {
        self.actions.is_empty()
    }

    /// Actions that touch the instance.
    pub fn changes(&self) -> impl Iterator<Item = &SyncAction> {
        self.actions.iter().filter(|action| action.kind.is_change())
    }

    /// Actions that need a decision.
    pub fn conflicts(&self) -> impl Iterator<Item = &SyncAction> {
        self.actions
            .iter()
            .filter(|action| action.kind == SyncActionKind::Conflict)
    }

    /// Look one path up.
    pub fn action(&self, path: &str) -> Option<&SyncAction> {
        self.actions
            .binary_search_by(|action| action.path.as_str().cmp(path))
            .ok()
            .map(|index| &self.actions[index])
    }

    /// True when every conflict was resolved without a decision.
    pub fn is_clean(&self) -> bool {
        self.conflicts().next().is_none()
    }
}

/// Build a plan without content. Text conflicts become pending merges; the
/// executor downgrades them to conflicts if the bytes do not fit together.
pub fn plan(
    base: &InstanceSnapshot,
    local: &InstanceSnapshot,
    remote: &InstanceSnapshot,
    policy: &SyncPolicy,
) -> Result<SyncPlan, SyncError> {
    let compiled = policy.compile()?;
    plan_with_compiled(base, local, remote, &compiled, None)
}

/// Build a byte-accurate plan using a merge source.
///
/// This is the variant an update review should use: text conflicts are resolved
/// now, so the review can show exactly which files still need a decision.
pub fn plan_with_merge(
    base: &InstanceSnapshot,
    local: &InstanceSnapshot,
    remote: &InstanceSnapshot,
    policy: &SyncPolicy,
    merge_source: &dyn MergeSource,
) -> Result<SyncPlan, SyncError> {
    let compiled = policy.compile()?;
    plan_with_compiled(base, local, remote, &compiled, Some(merge_source))
}

/// Build a plan from an already compiled policy.
///
/// Callers that plan the same policy repeatedly - the update review and then the
/// apply, or several instances under one policy - compile once and hand the
/// result here, so the glob sets are never rebuilt per plan.
pub fn plan_with_compiled(
    base: &InstanceSnapshot,
    local: &InstanceSnapshot,
    remote: &InstanceSnapshot,
    compiled: &CompiledPolicy,
    merge_source: Option<&dyn MergeSource>,
) -> Result<SyncPlan, SyncError> {
    let base_files = index(base)?;
    let local_files = index(local)?;
    let remote_files = index(remote)?;

    let mut paths: BTreeSet<&str> = BTreeSet::new();
    paths.extend(base_files.keys().copied());
    paths.extend(local_files.keys().copied());
    paths.extend(remote_files.keys().copied());

    let mut actions = Vec::with_capacity(paths.len());
    for path in paths {
        let (resolved, excluded) = compiled.classify(path);
        let base_file = base_files.get(path).copied();
        let local_file = local_files.get(path).copied();
        let remote_file = remote_files.get(path).copied();
        if excluded {
            actions.push(untouched(
                path,
                SyncActionKind::Skip,
                SyncReason::Excluded,
                resolved,
                local_file,
                remote_file,
            ));
            continue;
        }
        let kind = classify(base_file, local_file, remote_file).0;
        actions.push(decide(DecideInput {
            path,
            kind,
            base: base_file,
            local: local_file,
            remote: remote_file,
            resolved,
            merge_source,
            merge_limits: compiled.merge_limits(),
        })?);
    }

    Ok(SyncPlan {
        actions,
        base_lock_digest: base.base_lock_digest.clone(),
        remote_lock_digest: remote.base_lock_digest.clone(),
        merge_limits: compiled.merge_limits(),
    })
}

type FileIndex<'a> = BTreeMap<&'a str, &'a SnapshotFile>;

fn index(snapshot: &InstanceSnapshot) -> Result<FileIndex<'_>, SyncError> {
    let mut files = BTreeMap::new();
    for file in &snapshot.files {
        launcher_utils::validate_relative_path(std::path::Path::new(&file.path)).map_err(
            |error| SyncError::InvalidPath {
                path: file.path.clone(),
                reason: error.to_string(),
            },
        )?;
        if files.insert(file.path.as_str(), file).is_some() {
            return Err(SyncError::DuplicatePath {
                path: file.path.clone(),
            });
        }
    }
    Ok(files)
}

/// Same nine-cell table as `pack-diff`; kept here because the planner works on
/// snapshots rather than locks. The cells and the `matches` fallback are
/// identical on purpose.
fn classify(
    base: Option<&SnapshotFile>,
    local: Option<&SnapshotFile>,
    remote: Option<&SnapshotFile>,
) -> (FileChangeKind, bool, bool) {
    let base = base.map(SnapshotFile::fingerprint);
    let local = local.map(SnapshotFile::fingerprint);
    let remote = remote.map(SnapshotFile::fingerprint);

    match (base, local, remote) {
        (None, None, None) => (FileChangeKind::Unchanged, false, false),
        (None, Some(_), None) => (FileChangeKind::AddedLocally, true, false),
        (None, None, Some(_)) => (FileChangeKind::AddedRemotely, false, true),
        (None, Some(local), Some(remote)) => {
            if local.matches(&remote) {
                (FileChangeKind::SameChange, true, true)
            } else {
                (FileChangeKind::Conflict, true, true)
            }
        }
        (Some(base), Some(local), None) => {
            if local.matches(&base) {
                (FileChangeKind::RemotelyDeleted, false, true)
            } else {
                (FileChangeKind::Conflict, true, true)
            }
        }
        (Some(base), None, Some(remote)) => {
            if remote.matches(&base) {
                (FileChangeKind::LocallyDeleted, true, false)
            } else {
                (FileChangeKind::Conflict, true, true)
            }
        }
        (Some(_), None, None) => (FileChangeKind::Unchanged, true, true),
        (Some(base), Some(local), Some(remote)) => {
            let local_changed = !local.matches(&base);
            let remote_changed = !remote.matches(&base);
            match (local_changed, remote_changed) {
                (false, false) => (FileChangeKind::Unchanged, false, false),
                (true, false) => (FileChangeKind::LocalOnly, true, false),
                (false, true) => (FileChangeKind::RemoteOnly, false, true),
                (true, true) => {
                    if local.matches(&remote) {
                        (FileChangeKind::SameChange, true, true)
                    } else {
                        (FileChangeKind::Conflict, true, true)
                    }
                }
            }
        }
    }
}

/// Inputs for one path's decision.
struct DecideInput<'a> {
    path: &'a str,
    kind: FileChangeKind,
    base: Option<&'a SnapshotFile>,
    local: Option<&'a SnapshotFile>,
    remote: Option<&'a SnapshotFile>,
    resolved: ResolvedPolicy,
    merge_source: Option<&'a dyn MergeSource>,
    merge_limits: MergeLimits,
}

fn decide(input: DecideInput<'_>) -> Result<SyncAction, SyncError> {
    let DecideInput {
        path,
        kind,
        base,
        local,
        remote,
        resolved,
        merge_source,
        merge_limits,
    } = input;
    let remote_fp = remote.map(SnapshotFile::fingerprint);
    let download = remote.and_then(download_spec);
    let merge_plan = match (base, local, remote) {
        (Some(base), Some(local), Some(remote)) => Some(MergePlan {
            base: base.fingerprint(),
            local: local.fingerprint(),
            remote: remote.fingerprint(),
        }),
        _ => None,
    };

    let mut action = untouched(
        path,
        SyncActionKind::Skip,
        SyncReason::AlreadySynced,
        resolved,
        local,
        remote,
    );
    action.download = download;

    match kind {
        FileChangeKind::Unchanged | FileChangeKind::SameChange => {}
        FileChangeKind::LocalOnly => {
            action.kind = SyncActionKind::Keep;
            action.reason = SyncReason::LocalChangeKept;
        }
        FileChangeKind::AddedLocally => {
            action.kind = SyncActionKind::Keep;
            action.reason = SyncReason::LocalAdditionKept;
        }
        FileChangeKind::LocallyDeleted => {
            if resolved.explicit_strategy && resolved.strategy.takes_remote() {
                action.kind = SyncActionKind::Download;
                action.reason = SyncReason::ResetToDefault;
                action.expected = remote_fp;
            } else if resolved.policy == FilePolicy::Generated && remote.is_some() {
                action.kind = SyncActionKind::Download;
                action.reason = SyncReason::GeneratedRestored;
                action.expected = remote_fp;
            } else {
                action.kind = SyncActionKind::Keep;
                action.reason = SyncReason::LocalDeletionKept;
            }
        }
        FileChangeKind::RemotelyDeleted => {
            if resolved.policy.is_user_owned() {
                action.kind = SyncActionKind::Skip;
                action.reason = SyncReason::PolicyProtected;
            } else if resolved.explicit_strategy && resolved.strategy == MergeStrategy::KeepLocal {
                action.kind = SyncActionKind::Keep;
                action.reason = SyncReason::LocalChangeKept;
            } else if resolved.explicit_strategy && resolved.strategy == MergeStrategy::Ask {
                conflict(&mut action, ConflictReason::StrategyAsk, None, None);
            } else {
                action.kind = SyncActionKind::Delete;
                action.reason = SyncReason::RemoteDeleted;
                action.backup = local.is_some();
            }
        }
        FileChangeKind::AddedRemotely => {
            if resolved.policy == FilePolicy::UserData {
                action.kind = SyncActionKind::Skip;
                action.reason = SyncReason::UserDataNotManaged;
            } else {
                match resolved.strategy {
                    MergeStrategy::Ask => {
                        conflict(&mut action, ConflictReason::StrategyAsk, None, None);
                    }
                    MergeStrategy::KeepLocal => {
                        action.kind = SyncActionKind::Skip;
                        action.reason = SyncReason::UserDataNotManaged;
                    }
                    MergeStrategy::Replace
                    | MergeStrategy::ThreeWayMerge
                    | MergeStrategy::ResetToDefault => {
                        action.kind = SyncActionKind::Download;
                        action.reason = SyncReason::RemoteAdded;
                        action.expected = remote_fp;
                    }
                }
            }
        }
        FileChangeKind::RemoteOnly => {
            match resolved.strategy {
                MergeStrategy::Ask => {
                    conflict(&mut action, ConflictReason::StrategyAsk, None, None);
                }
                MergeStrategy::KeepLocal => {
                    action.kind = SyncActionKind::Keep;
                    action.reason = if resolved.policy.is_user_owned() {
                        SyncReason::PolicyProtected
                    } else {
                        SyncReason::LocalChangeKept
                    };
                }
                MergeStrategy::ThreeWayMerge => {
                    // local still matches base, so there is nothing to merge
                    replace_from_remote(&mut action, &resolved, remote_fp, local.is_some());
                }
                MergeStrategy::Replace | MergeStrategy::ResetToDefault => {
                    if resolved.policy.is_user_owned() && !resolved.explicit_strategy {
                        action.kind = SyncActionKind::Keep;
                        action.reason = SyncReason::PolicyProtected;
                    } else {
                        replace_from_remote(&mut action, &resolved, remote_fp, local.is_some());
                    }
                }
            }
        }
        FileChangeKind::Conflict => {
            resolve_conflict(
                &mut action,
                &resolved,
                merge_plan,
                merge_source,
                &merge_limits,
                local,
                remote_fp,
            )?;
        }
    }

    if !matches!(
        action.kind,
        SyncActionKind::Download | SyncActionKind::Replace | SyncActionKind::Merge
    ) {
        action.download = None;
    }
    if !matches!(
        action.kind,
        SyncActionKind::Download | SyncActionKind::Replace | SyncActionKind::Merge
    ) {
        action.expected = None;
    }
    Ok(action)
}

fn replace_from_remote(
    action: &mut SyncAction,
    resolved: &ResolvedPolicy,
    remote: Option<FileFingerprint>,
    local_exists: bool,
) {
    action.kind = if local_exists {
        SyncActionKind::Replace
    } else {
        SyncActionKind::Download
    };
    action.reason = if resolved.strategy == MergeStrategy::ResetToDefault {
        SyncReason::ResetToDefault
    } else {
        SyncReason::RemoteUpdated
    };
    action.expected = remote;
    action.backup = local_exists;
}

fn resolve_conflict(
    action: &mut SyncAction,
    resolved: &ResolvedPolicy,
    merge_plan: Option<MergePlan>,
    merge_source: Option<&dyn MergeSource>,
    merge_limits: &MergeLimits,
    local: Option<&SnapshotFile>,
    remote: Option<FileFingerprint>,
) -> Result<(), SyncError> {
    match resolved.strategy {
        MergeStrategy::KeepLocal => {
            action.kind = SyncActionKind::Keep;
            action.reason = if resolved.policy.is_user_owned() && !resolved.explicit_strategy {
                SyncReason::PolicyProtected
            } else {
                SyncReason::LocalChangeKept
            };
        }
        MergeStrategy::Ask => {
            conflict(action, ConflictReason::StrategyAsk, None, None);
        }
        MergeStrategy::Replace | MergeStrategy::ResetToDefault => {
            if resolved.policy.is_user_owned() && !resolved.explicit_strategy {
                action.kind = SyncActionKind::Keep;
                action.reason = SyncReason::PolicyProtected;
            } else {
                replace_from_remote(action, resolved, remote, local.is_some());
            }
        }
        MergeStrategy::ThreeWayMerge => {
            let Some(plan) = merge_plan else {
                conflict(action, ConflictReason::ContentUnavailable, None, None);
                return Ok(());
            };
            action.merge = Some(plan.clone());
            let Some(source) = merge_source else {
                action.kind = SyncActionKind::Merge;
                action.reason = SyncReason::MergePending;
                action.backup = local.is_some();
                return Ok(());
            };
            let base_bytes = source.read(ContentSide::Base, &action.path, merge_limits)?;
            let local_bytes = source.read(ContentSide::Local, &action.path, merge_limits)?;
            let remote_bytes = source.read(ContentSide::Remote, &action.path, merge_limits)?;
            let (Some(base_bytes), Some(local_bytes), Some(remote_bytes)) =
                (base_bytes, local_bytes, remote_bytes)
            else {
                conflict(action, ConflictReason::ContentUnavailable, None, None);
                return Ok(());
            };
            verify_side(&base_bytes, &plan.base, &action.path)?;
            verify_side(&local_bytes, &plan.local, &action.path)?;
            verify_side(&remote_bytes, &plan.remote, &action.path)?;
            match merge::three_way(&base_bytes, &local_bytes, &remote_bytes, merge_limits)? {
                MergeOutcome::Clean(output) => {
                    action.kind = SyncActionKind::Merge;
                    action.reason = SyncReason::MergeClean;
                    action.expected = Some(FileFingerprint::new(output.size, Some(output.sha256)));
                    action.backup = local.is_some();
                }
                MergeOutcome::Conflict(output) => {
                    conflict(
                        action,
                        ConflictReason::BothChanged,
                        Some(FileFingerprint::new(output.size, Some(output.sha256))),
                        Some(output.hunks),
                    );
                    action.reason = SyncReason::MergeConflict;
                }
                MergeOutcome::NeedsDecision(blocker) => {
                    let reason = match blocker {
                        MergeBlocker::NonUtf8 => ConflictReason::BinaryContent,
                        MergeBlocker::TooLarge { .. } => ConflictReason::TooLarge,
                    };
                    conflict(action, reason, None, None);
                    if let Some(info) = action.conflict.as_mut() {
                        info.blocker = Some(blocker);
                    }
                }
            }
        }
    }
    Ok(())
}

fn conflict(
    action: &mut SyncAction,
    reason: ConflictReason,
    merged: Option<FileFingerprint>,
    hunks: Option<usize>,
) {
    action.kind = SyncActionKind::Conflict;
    action.reason = match reason {
        ConflictReason::PolicyProtected => SyncReason::PolicyProtected,
        _ => SyncReason::ConflictNeedsDecision,
    };
    action.conflict = Some(ConflictInfo {
        reason,
        merged,
        hunks: hunks.unwrap_or(0),
        blocker: None,
    });
}

fn untouched(
    path: &str,
    kind: SyncActionKind,
    reason: SyncReason,
    resolved: ResolvedPolicy,
    local: Option<&SnapshotFile>,
    remote: Option<&SnapshotFile>,
) -> SyncAction {
    SyncAction {
        path: path.to_owned(),
        kind,
        reason,
        policy: resolved.policy,
        strategy: resolved.strategy,
        explicit_strategy: resolved.explicit_strategy,
        local: local.map(SnapshotFile::fingerprint),
        remote: remote.map(SnapshotFile::fingerprint),
        expected: None,
        download: None,
        merge: None,
        conflict: None,
        backup: false,
    }
}

fn download_spec(file: &SnapshotFile) -> Option<DownloadSpec> {
    let source = match file.kind {
        SnapshotFileKind::Artifact => ContentSource::Artifact {
            source: file.source.clone()?,
        },
        SnapshotFileKind::Override => ContentSource::Override {
            scope: file.override_scope.unwrap_or(OverrideScope::Common),
            path: file.path.clone(),
        },
        SnapshotFileKind::Local => return None,
    };
    Some(DownloadSpec {
        source,
        size: file.size,
        sha256: file.sha256.clone(),
    })
}

/// Check that a merge source returned the bytes the snapshot described.
fn verify_side(bytes: &[u8], expected: &FileFingerprint, path: &str) -> Result<(), SyncError> {
    if bytes.len() as u64 != expected.size {
        return Err(SyncError::SizeMismatch {
            path: path.to_owned(),
            expected: expected.size,
            actual: bytes.len() as u64,
        });
    }
    if let Some(hash) = &expected.sha256 {
        let actual = hash_reader(HashAlgorithm::Sha256, bytes)
            .map_err(|source| SyncError::Hash { source })?;
        if actual != *hash {
            return Err(SyncError::HashMismatch {
                path: path.to_owned(),
                expected: hash.clone(),
                actual,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{PolicyRule, StrategyRule};
    use pack_core::{
        Artifact, ArtifactHashes, ArtifactId, ArtifactKind, Environment, GameRef, LockStage,
        LockedPack, LockedRuntime, OverrideSet, PackId, Side,
    };
    use semver::Version;

    fn sample_lock(entries: &[(&str, u64, &str)]) -> pack_core::PackLock {
        pack_core::PackLock {
            schema_version: 1,
            stage: LockStage::Final,
            pack: LockedPack {
                id: PackId::new("com.example.parity").expect("id"),
                version: Version::new(1, 0, 0),
            },
            runtime: LockedRuntime {
                game: GameRef::minecraft("1.21.1"),
                loader: None,
                java: None,
            },
            artifacts: entries
                .iter()
                .enumerate()
                .map(|(index, (path, size, hash))| Artifact {
                    id: ArtifactId::new(format!("a{index}")).expect("id"),
                    kind: ArtifactKind::Mod,
                    target: (*path).to_owned(),
                    side: Side::Both,
                    required: true,
                    size: *size,
                    hashes: ArtifactHashes::from_sha256(*hash),
                    source: ArtifactSource::Direct {
                        url: "https://example.org/a.jar".to_owned(),
                    },
                    metadata: None,
                })
                .collect(),
            overrides: OverrideSet::default(),
            release: None,
        }
    }

    #[test]
    fn classifier_matches_pack_diff() {
        let base_lock = sample_lock(&[
            ("mods/a.jar", 1, &hash(1)),
            ("mods/b.jar", 1, &hash(2)),
            ("mods/c.jar", 1, &hash(3)),
            ("mods/d.jar", 1, &hash(4)),
        ]);
        let remote_lock = sample_lock(&[
            ("mods/a.jar", 2, &hash(5)),
            ("mods/b.jar", 1, &hash(2)),
            ("mods/c.jar", 2, &hash(6)),
            ("mods/e.jar", 1, &hash(7)),
        ]);
        let base = InstanceSnapshot::from_lock(&base_lock, Environment::Client).expect("base");
        let remote =
            InstanceSnapshot::from_lock(&remote_lock, Environment::Client).expect("remote");
        let mut local = base.clone();
        local.files.retain(|file| file.path != "mods/d.jar");
        for file in &mut local.files {
            match file.path.as_str() {
                "mods/b.jar" => {
                    file.size = 2;
                    file.sha256 = Some(hash(8));
                }
                "mods/c.jar" => {
                    file.size = 2;
                    file.sha256 = Some(hash(6));
                }
                _ => {}
            }
        }
        local.files.push(SnapshotFile {
            path: "mods/f.jar".to_owned(),
            size: 3,
            sha256: Some(hash(9)),
            kind: SnapshotFileKind::Local,
            source: None,
            override_scope: None,
        });

        let expected =
            pack_diff::diff_instance(&base_lock, &local.as_diff_snapshot(), &remote_lock)
                .expect("pack diff");
        assert!(!expected.files.is_empty());
        for file in &expected.files {
            let ours = classify(
                base.file(&file.path),
                local.file(&file.path),
                remote.file(&file.path),
            )
            .0;
            assert_eq!(ours, file.kind, "{}", file.path);
        }
        // the unfiltered side needs the matrix type too, otherwise this test
        // would compile even if Side stopped applying to Client
        assert!(Side::Both.applies_to(Environment::Client));
    }

    fn file(path: &str, size: u64, hash: &str) -> SnapshotFile {
        SnapshotFile {
            path: path.to_owned(),
            size,
            sha256: Some(hash.to_owned()),
            kind: SnapshotFileKind::Artifact,
            source: Some(ArtifactSource::Direct {
                url: format!("https://example.org/{path}"),
            }),
            override_scope: None,
        }
    }

    fn snapshot(files: &[(&str, u64, &str)]) -> InstanceSnapshot {
        InstanceSnapshot {
            files: files
                .iter()
                .map(|(path, size, hash)| file(path, *size, hash))
                .collect(),
            overrides: Vec::new(),
            base_lock_digest: Some("sha256:".to_owned() + &"a".repeat(64)),
        }
    }

    fn hash_bytes(bytes: &[u8]) -> String {
        hash_reader(HashAlgorithm::Sha256, bytes).expect("hash")
    }

    fn snapshot_bytes(files: &[(&str, &[u8])]) -> InstanceSnapshot {
        InstanceSnapshot {
            files: files
                .iter()
                .map(|(path, bytes)| SnapshotFile {
                    path: (*path).to_owned(),
                    size: bytes.len() as u64,
                    sha256: Some(hash_bytes(bytes)),
                    kind: SnapshotFileKind::Artifact,
                    source: Some(ArtifactSource::Direct {
                        url: format!("https://example.org/{path}"),
                    }),
                    override_scope: None,
                })
                .collect(),
            overrides: Vec::new(),
            base_lock_digest: Some("sha256:".to_owned() + &"a".repeat(64)),
        }
    }

    fn hash(value: u8) -> String {
        format!("{value:02x}").repeat(32)
    }

    fn matrix() -> (InstanceSnapshot, InstanceSnapshot, InstanceSnapshot) {
        let base = snapshot(&[
            ("mods/unchanged.jar", 1, &hash(1)),
            ("mods/local-only.jar", 1, &hash(2)),
            ("mods/remote-only.jar", 1, &hash(3)),
            ("mods/same-change.jar", 1, &hash(4)),
            ("mods/conflict.jar", 1, &hash(5)),
            ("mods/locally-deleted.jar", 1, &hash(6)),
            ("mods/remotely-deleted.jar", 1, &hash(7)),
            ("mods/both-deleted.jar", 1, &hash(8)),
        ]);
        let local = snapshot(&[
            ("mods/unchanged.jar", 1, &hash(1)),
            ("mods/local-only.jar", 2, &hash(12)),
            ("mods/remote-only.jar", 1, &hash(3)),
            ("mods/same-change.jar", 2, &hash(14)),
            ("mods/conflict.jar", 2, &hash(18)),
            ("mods/remotely-deleted.jar", 1, &hash(7)),
            ("mods/added-locally.jar", 4, &hash(19)),
        ]);
        let remote = snapshot(&[
            ("mods/unchanged.jar", 1, &hash(1)),
            ("mods/local-only.jar", 1, &hash(2)),
            ("mods/remote-only.jar", 2, &hash(13)),
            ("mods/same-change.jar", 2, &hash(14)),
            ("mods/conflict.jar", 2, &hash(15)),
            ("mods/locally-deleted.jar", 1, &hash(6)),
            ("mods/added-remotely.jar", 3, &hash(16)),
        ]);
        (base, local, remote)
    }

    fn kinds(plan: &SyncPlan) -> BTreeMap<String, SyncActionKind> {
        plan.actions
            .iter()
            .map(|action| (action.path.clone(), action.kind))
            .collect()
    }

    #[test]
    fn every_matrix_cell_gets_the_expected_action() {
        let (base, local, remote) = matrix();
        let plan = plan(&base, &local, &remote, &SyncPolicy::default()).expect("plan");
        let kinds = kinds(&plan);
        assert_eq!(kinds["mods/unchanged.jar"], SyncActionKind::Skip);
        assert_eq!(kinds["mods/local-only.jar"], SyncActionKind::Keep);
        assert_eq!(kinds["mods/remote-only.jar"], SyncActionKind::Replace);
        assert_eq!(kinds["mods/same-change.jar"], SyncActionKind::Skip);
        // managed files default to replace on conflict
        assert_eq!(kinds["mods/conflict.jar"], SyncActionKind::Replace);
        assert_eq!(kinds["mods/locally-deleted.jar"], SyncActionKind::Keep);
        assert_eq!(kinds["mods/remotely-deleted.jar"], SyncActionKind::Delete);
        assert_eq!(kinds["mods/added-remotely.jar"], SyncActionKind::Download);
        assert_eq!(kinds["mods/added-locally.jar"], SyncActionKind::Keep);
        assert_eq!(kinds["mods/both-deleted.jar"], SyncActionKind::Skip);
        assert!(
            plan.action("mods/remotely-deleted.jar")
                .expect("action")
                .backup
        );
    }

    #[test]
    fn remote_deletion_of_generated_content_is_a_delete() {
        let base = snapshot(&[("assets/objects/ab", 1, &hash(1))]);
        let local = snapshot(&[("assets/objects/ab", 1, &hash(1))]);
        let remote = snapshot(&[]);
        let plan = plan(&base, &local, &remote, &SyncPolicy::default()).expect("plan");
        let action = plan.action("assets/objects/ab").expect("action");
        assert_eq!(action.kind, SyncActionKind::Delete);
        assert_eq!(action.policy, FilePolicy::Generated);
    }

    #[test]
    fn user_data_is_never_written_automatically() {
        let base = snapshot(&[("saves/World/level.dat", 1, &hash(1))]);
        let local = snapshot(&[("saves/World/level.dat", 2, &hash(2))]);
        let remote = snapshot(&[("saves/World/level.dat", 3, &hash(3))]);
        let first = plan(&base, &local, &remote, &SyncPolicy::default()).expect("plan");
        let action = first.action("saves/World/level.dat").expect("action");
        assert_eq!(action.kind, SyncActionKind::Keep);
        assert_eq!(action.policy, FilePolicy::UserData);
        assert_eq!(action.reason, SyncReason::PolicyProtected);

        // a new user-data file from the pack is not installed either
        let added = snapshot(&[]);
        let only_remote = snapshot(&[("saves/New/level.dat", 1, &hash(1))]);
        let plan = plan(&added, &added, &only_remote, &SyncPolicy::default()).expect("plan");
        assert_eq!(
            plan.action("saves/New/level.dat").expect("action").kind,
            SyncActionKind::Skip
        );
    }

    #[test]
    fn preserve_is_kept_and_can_be_overridden_explicitly() {
        let base = snapshot(&[("options.txt", 1, &hash(1))]);
        let local = snapshot(&[("options.txt", 2, &hash(2))]);
        let remote = snapshot(&[("options.txt", 3, &hash(3))]);

        let first = plan(&base, &local, &remote, &SyncPolicy::default()).expect("plan");
        assert_eq!(
            first.action("options.txt").expect("action").kind,
            SyncActionKind::Keep
        );

        let policy = SyncPolicy {
            strategies: vec![StrategyRule {
                pattern: "options.txt".to_owned(),
                strategy: MergeStrategy::Replace,
            }],
            ..SyncPolicy::default()
        };
        let plan = plan(&base, &local, &remote, &policy).expect("plan");
        let action = plan.action("options.txt").expect("action");
        assert_eq!(action.kind, SyncActionKind::Replace);
        assert!(action.backup);
    }

    #[test]
    fn generated_files_are_restored_after_a_local_delete() {
        let base = snapshot(&[("libraries/x.jar", 1, &hash(1))]);
        let local = snapshot(&[]);
        let remote = snapshot(&[("libraries/x.jar", 1, &hash(1))]);
        let plan = plan(&base, &local, &remote, &SyncPolicy::default()).expect("plan");
        let action = plan.action("libraries/x.jar").expect("action");
        assert_eq!(action.kind, SyncActionKind::Download);
        assert_eq!(action.reason, SyncReason::GeneratedRestored);
    }

    #[test]
    fn mergeable_text_uses_a_three_way_merge() {
        let base_bytes = b"a = 1\nb = 2\nc = 3\n";
        let local_bytes = b"a = 10\nb = 2\nc = 3\n";
        let remote_bytes = b"a = 1\nb = 2\nc = 30\n";
        let base = snapshot_bytes(&[("config/example.toml", base_bytes)]);
        let local = snapshot_bytes(&[("config/example.toml", local_bytes)]);
        let remote = snapshot_bytes(&[("config/example.toml", remote_bytes)]);

        // without content the merge is pending
        let plan = plan(&base, &local, &remote, &SyncPolicy::default()).expect("plan");
        let action = plan.action("config/example.toml").expect("action");
        assert_eq!(action.kind, SyncActionKind::Merge);
        assert_eq!(action.reason, SyncReason::MergePending);
        assert!(action.merge.is_some());

        let source = MemorySource {
            base: Some(base_bytes.to_vec()),
            local: Some(local_bytes.to_vec()),
            remote: Some(remote_bytes.to_vec()),
        };
        let plan =
            plan_with_merge(&base, &local, &remote, &SyncPolicy::default(), &source).expect("plan");
        let action = plan.action("config/example.toml").expect("action");
        assert_eq!(action.kind, SyncActionKind::Merge);
        assert_eq!(action.reason, SyncReason::MergeClean);
        assert!(action.expected.is_some());
    }

    #[test]
    fn mergeable_text_conflict_becomes_a_decision() {
        let base_bytes = b"value = 1\n";
        let local_bytes = b"value = 2\n";
        let remote_bytes = b"value = 3\n";
        let base = snapshot_bytes(&[("config/example.toml", base_bytes)]);
        let local = snapshot_bytes(&[("config/example.toml", local_bytes)]);
        let remote = snapshot_bytes(&[("config/example.toml", remote_bytes)]);
        let source = MemorySource {
            base: Some(base_bytes.to_vec()),
            local: Some(local_bytes.to_vec()),
            remote: Some(remote_bytes.to_vec()),
        };
        let plan =
            plan_with_merge(&base, &local, &remote, &SyncPolicy::default(), &source).expect("plan");
        let action = plan.action("config/example.toml").expect("action");
        assert_eq!(action.kind, SyncActionKind::Conflict);
        assert_eq!(action.reason, SyncReason::MergeConflict);
        assert_eq!(
            action.conflict.as_ref().expect("conflict").reason,
            ConflictReason::BothChanged
        );
        assert!(action.conflict.as_ref().expect("conflict").hunks > 0);
    }

    #[test]
    fn binary_merge_is_a_decision() {
        let base_bytes = [0u8, 1, 2];
        let local_bytes = [0u8, 1, 3];
        let remote_bytes = [0u8, 1, 4];
        let base = snapshot_bytes(&[("config/blob.bin", &base_bytes)]);
        let local = snapshot_bytes(&[("config/blob.bin", &local_bytes)]);
        let remote = snapshot_bytes(&[("config/blob.bin", &remote_bytes)]);
        let source = MemorySource {
            base: Some(base_bytes.to_vec()),
            local: Some(local_bytes.to_vec()),
            remote: Some(remote_bytes.to_vec()),
        };
        let plan =
            plan_with_merge(&base, &local, &remote, &SyncPolicy::default(), &source).expect("plan");
        let action = plan.action("config/blob.bin").expect("action");
        assert_eq!(action.kind, SyncActionKind::Conflict);
        assert_eq!(
            action.conflict.as_ref().expect("conflict").reason,
            ConflictReason::BinaryContent
        );
    }

    #[test]
    fn ask_strategy_produces_a_conflict_for_managed_files() {
        let base = snapshot(&[("mods/a.jar", 1, &hash(1))]);
        let local = snapshot(&[("mods/a.jar", 2, &hash(2))]);
        let remote = snapshot(&[("mods/a.jar", 3, &hash(3))]);
        let policy = SyncPolicy {
            strategies: vec![StrategyRule {
                pattern: "mods/a.jar".to_owned(),
                strategy: MergeStrategy::Ask,
            }],
            ..SyncPolicy::default()
        };
        let plan = plan(&base, &local, &remote, &policy).expect("plan");
        let action = plan.action("mods/a.jar").expect("action");
        assert_eq!(action.kind, SyncActionKind::Conflict);
        assert_eq!(
            action.conflict.as_ref().expect("conflict").reason,
            ConflictReason::StrategyAsk
        );
    }

    #[test]
    fn policy_overrides_change_ownership_per_path() {
        let base = snapshot(&[("mods/server-mod.jar", 1, &hash(1))]);
        let local = snapshot(&[("mods/server-mod.jar", 2, &hash(2))]);
        let remote = snapshot(&[("mods/server-mod.jar", 3, &hash(3))]);
        let policy = SyncPolicy {
            rules: vec![PolicyRule {
                pattern: "mods/*.jar".to_owned(),
                policy: FilePolicy::UserData,
            }],
            ..SyncPolicy::default()
        };
        let plan = plan(&base, &local, &remote, &policy).expect("plan");
        let action = plan.action("mods/server-mod.jar").expect("action");
        assert_eq!(action.policy, FilePolicy::UserData);
        assert_eq!(action.kind, SyncActionKind::Keep);
    }

    #[test]
    fn logs_are_excluded_even_when_a_lock_mentions_them() {
        let base = snapshot(&[]);
        let local = snapshot(&[]);
        let remote = snapshot(&[("logs/latest.log", 1, &hash(1))]);
        let plan = plan(&base, &local, &remote, &SyncPolicy::default()).expect("plan");
        let action = plan.action("logs/latest.log").expect("action");
        assert_eq!(action.kind, SyncActionKind::Skip);
        assert_eq!(action.reason, SyncReason::Excluded);
    }

    #[test]
    fn plan_is_sorted_and_deterministic() {
        let (base, local, remote) = matrix();
        let first = plan(&base, &local, &remote, &SyncPolicy::default()).expect("plan");

        // hand the planner the same content in reverse order
        let mut reversed_base = base.clone();
        reversed_base.files.reverse();
        let mut reversed_local = local.clone();
        reversed_local.files.reverse();
        let mut reversed_remote = remote.clone();
        reversed_remote.files.reverse();
        let second = plan(
            &reversed_base,
            &reversed_local,
            &reversed_remote,
            &SyncPolicy::default(),
        )
        .expect("plan");

        assert_eq!(first, second);
        let paths: Vec<&str> = first
            .actions
            .iter()
            .map(|action| action.path.as_str())
            .collect();
        let mut sorted = paths.clone();
        sorted.sort_unstable();
        assert_eq!(paths, sorted);
    }

    #[test]
    fn duplicate_paths_in_a_snapshot_are_rejected() {
        let mut local = snapshot(&[("mods/a.jar", 1, &hash(1))]);
        local.files.push(file("mods/a.jar", 2, &hash(2)));
        let empty = snapshot(&[]);
        let error = plan(&empty, &local, &empty, &SyncPolicy::default()).expect_err("duplicate");
        assert!(matches!(error, SyncError::DuplicatePath { .. }));
    }

    #[test]
    fn one_plan_compiles_the_policy_once_and_a_precompiled_plan_none() {
        let (base, local, remote) = matrix();

        crate::policy::compile_calls::reset();
        let by_policy = plan(&base, &local, &remote, &SyncPolicy::default()).expect("plan");
        assert_eq!(crate::policy::compile_calls::count(), 1);

        let compiled = SyncPolicy::default().compile().expect("policy compiles");
        crate::policy::compile_calls::reset();
        let by_compiled =
            plan_with_compiled(&base, &local, &remote, &compiled, None).expect("plan");
        assert_eq!(crate::policy::compile_calls::count(), 0);
        assert_eq!(by_policy, by_compiled);
    }

    struct MemorySource {
        base: Option<Vec<u8>>,
        local: Option<Vec<u8>>,
        remote: Option<Vec<u8>>,
    }

    impl MergeSource for MemorySource {
        fn read(
            &self,
            side: ContentSide,
            _path: &str,
            _limits: &MergeLimits,
        ) -> Result<Option<Vec<u8>>, SyncError> {
            Ok(match side {
                ContentSide::Base => self.base.clone(),
                ContentSide::Local => self.local.clone(),
                ContentSide::Remote => self.remote.clone(),
            })
        }
    }
}
