//! Three-way file classification for instance sync.
//!
//! The inputs are the last installed release (base), the instance as it looks now
//! (local) and the release the user wants to move to (remote). The output says, per
//! path, which side changed and whether the two changes agree. It is a pure
//! function: no filesystem, no clock, no map iteration order.

use std::collections::{BTreeMap, BTreeSet};

use pack_core::{PackLock, Side};
use serde::{Deserialize, Serialize};

use crate::error::DiffError;

/// Size and optional SHA-256 of one file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileFingerprint {
    /// Size in bytes.
    pub size: u64,
    /// SHA-256 when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

impl FileFingerprint {
    /// Builds a fingerprint.
    pub fn new(size: u64, sha256: Option<String>) -> Self {
        Self { size, sha256 }
    }

    /// True when the two fingerprints describe the same bytes.
    ///
    /// Both hashes are used when present; an unknown hash degrades to a size
    /// comparison, which is the best a snapshot without hashes can offer.
    pub fn matches(&self, other: &Self) -> bool {
        match (self.sha256.as_deref(), other.sha256.as_deref()) {
            (Some(left), Some(right)) => self.size == other.size && left == right,
            _ => self.size == other.size,
        }
    }
}

/// One file in the current instance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceFile {
    /// Instance-relative path.
    pub path: String,
    /// Size in bytes.
    pub size: u64,
    /// SHA-256 when the snapshot recorded one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

impl InstanceFile {
    /// Fingerprint of this file.
    pub fn fingerprint(&self) -> FileFingerprint {
        FileFingerprint::new(self.size, self.sha256.clone())
    }
}

/// Everything the launcher currently sees on disk.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceSnapshot {
    /// Files in the instance.
    #[serde(default)]
    pub files: Vec<InstanceFile>,
}

/// Nine-way classification used by the sync matrix.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChangeKind {
    /// All three sides agree.
    Unchanged,
    /// Only the instance changed; keep it.
    LocalOnly,
    /// Only the remote changed; apply it.
    RemoteOnly,
    /// Both sides made the same change; nothing to do.
    SameChange,
    /// Both sides changed differently; ask the user.
    Conflict,
    /// Deleted locally, remote still matches base.
    LocallyDeleted,
    /// Deleted remotely, local still matches base.
    RemotelyDeleted,
    /// New file that exists only in the instance.
    AddedLocally,
    /// New file that exists only in the remote release.
    AddedRemotely,
}

impl FileChangeKind {
    /// Token used in summaries and tests.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unchanged => "unchanged",
            Self::LocalOnly => "local_only",
            Self::RemoteOnly => "remote_only",
            Self::SameChange => "same_change",
            Self::Conflict => "conflict",
            Self::LocallyDeleted => "locally_deleted",
            Self::RemotelyDeleted => "remotely_deleted",
            Self::AddedLocally => "added_locally",
            Self::AddedRemotely => "added_remotely",
        }
    }

    /// True when sync has to do something with this file.
    pub const fn is_actionable(self) -> bool {
        !matches!(self, Self::Unchanged | Self::SameChange)
    }
}

/// One path and its three states.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileClassification {
    /// Instance-relative path.
    pub path: String,
    /// Classification for the sync matrix.
    pub kind: FileChangeKind,
    /// State in the last installed release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<FileFingerprint>,
    /// State on disk now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<FileFingerprint>,
    /// State in the target release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<FileFingerprint>,
    /// The local side differs from base (a deletion counts).
    pub local_changed: bool,
    /// The remote side differs from base (a deletion counts).
    pub remote_changed: bool,
}

/// Counts per classification, in enum order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceCounts {
    /// Paths present on at least one side.
    pub total: usize,
    /// All sides agree.
    pub unchanged: usize,
    /// Only local changed.
    pub local_only: usize,
    /// Only remote changed.
    pub remote_only: usize,
    /// Both sides made the same change.
    pub same_change: usize,
    /// Both sides changed differently.
    pub conflict: usize,
    /// Deleted locally.
    pub locally_deleted: usize,
    /// Deleted remotely.
    pub remotely_deleted: usize,
    /// Added locally.
    pub added_locally: usize,
    /// Added remotely.
    pub added_remotely: usize,
}

/// Result of [`diff_instance`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceDiff {
    /// One entry per path, sorted by path.
    #[serde(default)]
    pub files: Vec<FileClassification>,
}

impl InstanceDiff {
    /// True when neither lock nor snapshot contains a single path.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// True when at least one path needs a decision or an action.
    pub fn has_changes(&self) -> bool {
        self.files.iter().any(|file| file.kind.is_actionable())
    }

    /// Files that need a decision or an action.
    pub fn actionable(&self) -> impl Iterator<Item = &FileClassification> {
        self.files.iter().filter(|file| file.kind.is_actionable())
    }

    /// Conflicts that the user has to resolve.
    pub fn conflicts(&self) -> impl Iterator<Item = &FileClassification> {
        self.files
            .iter()
            .filter(|file| file.kind == FileChangeKind::Conflict)
    }

    /// Counts per classification.
    pub fn counts(&self) -> InstanceCounts {
        let mut counts = InstanceCounts {
            total: self.files.len(),
            ..InstanceCounts::default()
        };
        for file in &self.files {
            match file.kind {
                FileChangeKind::Unchanged => counts.unchanged += 1,
                FileChangeKind::LocalOnly => counts.local_only += 1,
                FileChangeKind::RemoteOnly => counts.remote_only += 1,
                FileChangeKind::SameChange => counts.same_change += 1,
                FileChangeKind::Conflict => counts.conflict += 1,
                FileChangeKind::LocallyDeleted => counts.locally_deleted += 1,
                FileChangeKind::RemotelyDeleted => counts.remotely_deleted += 1,
                FileChangeKind::AddedLocally => counts.added_locally += 1,
                FileChangeKind::AddedRemotely => counts.added_remotely += 1,
            }
        }
        counts
    }
}

/// Classifies every file across base, local and remote.
///
/// Overrides are folded in store order (`common`, then `client`, then `server`),
/// with the later layer winning when the same path appears twice. Override entries
/// also replace an artifact target with the same path. Callers that classify a
/// single environment should pre-filter the locks; this function stays
/// environment-neutral and deterministic.
pub fn diff_instance(
    base_lock: &PackLock,
    local_snapshot: &InstanceSnapshot,
    remote_lock: &PackLock,
) -> Result<InstanceDiff, DiffError> {
    let base = lock_files(base_lock);
    let local = local_files(local_snapshot)?;
    let remote = lock_files(remote_lock);

    let paths: BTreeSet<&str> = base
        .keys()
        .chain(local.keys())
        .chain(remote.keys())
        .map(String::as_str)
        .collect();

    let files = paths
        .into_iter()
        .map(|path| {
            let base = base.get(path);
            let local = local.get(path);
            let remote = remote.get(path);
            classify(path, base, local, remote)
        })
        .collect();

    Ok(InstanceDiff { files })
}

fn classify(
    path: &str,
    base: Option<&FileFingerprint>,
    local: Option<&FileFingerprint>,
    remote: Option<&FileFingerprint>,
) -> FileClassification {
    let (kind, local_changed, remote_changed) = match (base, local, remote) {
        (None, None, None) => (FileChangeKind::Unchanged, false, false),
        (None, Some(_), None) => (FileChangeKind::AddedLocally, true, false),
        (None, None, Some(_)) => (FileChangeKind::AddedRemotely, false, true),
        (None, Some(local), Some(remote)) => {
            if local.matches(remote) {
                (FileChangeKind::SameChange, true, true)
            } else {
                (FileChangeKind::Conflict, true, true)
            }
        }
        (Some(base), Some(local), None) => {
            if local.matches(base) {
                (FileChangeKind::RemotelyDeleted, false, true)
            } else {
                (FileChangeKind::Conflict, true, true)
            }
        }
        (Some(base), None, Some(remote)) => {
            if remote.matches(base) {
                (FileChangeKind::LocallyDeleted, true, false)
            } else {
                (FileChangeKind::Conflict, true, true)
            }
        }
        (Some(_), None, None) => (FileChangeKind::Unchanged, true, true),
        (Some(base), Some(local), Some(remote)) => {
            let local_changed = !local.matches(base);
            let remote_changed = !remote.matches(base);
            let kind = match (local_changed, remote_changed) {
                (false, false) => FileChangeKind::Unchanged,
                (true, false) => FileChangeKind::LocalOnly,
                (false, true) => FileChangeKind::RemoteOnly,
                (true, true) => {
                    if local.matches(remote) {
                        FileChangeKind::SameChange
                    } else {
                        FileChangeKind::Conflict
                    }
                }
            };
            (kind, local_changed, remote_changed)
        }
    };

    FileClassification {
        path: path.to_owned(),
        kind,
        base: base.cloned(),
        local: local.cloned(),
        remote: remote.cloned(),
        local_changed,
        remote_changed,
    }
}

fn lock_files(lock: &PackLock) -> BTreeMap<String, FileFingerprint> {
    let mut files = BTreeMap::new();
    for artifact in &lock.artifacts {
        files.insert(
            artifact.target.clone(),
            FileFingerprint::new(artifact.size, artifact.hashes.sha256.clone()),
        );
    }
    for entry in lock
        .overrides
        .common
        .iter()
        .chain(lock.overrides.client.iter())
        .chain(lock.overrides.server.iter())
    {
        files.insert(
            entry.path.clone(),
            FileFingerprint::new(entry.size, entry.hashes.sha256.clone()),
        );
    }
    files
}

fn local_files(
    snapshot: &InstanceSnapshot,
) -> Result<BTreeMap<String, FileFingerprint>, DiffError> {
    let mut files = BTreeMap::new();
    for file in &snapshot.files {
        if files
            .insert(file.path.clone(), file.fingerprint())
            .is_some()
        {
            return Err(DiffError::DuplicatePath {
                path: file.path.clone(),
            });
        }
    }
    Ok(files)
}

/// True when `after` drops support for at least one environment `before` covered.
pub fn side_narrows(before: Side, after: Side) -> bool {
    [
        pack_core::Environment::Client,
        pack_core::Environment::Server,
    ]
    .into_iter()
    .any(|environment| before.applies_to(environment) && !after.applies_to(environment))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pack_core::{Artifact, ArtifactHashes, ArtifactId, ArtifactKind, ArtifactSource, PackId};
    use semver::Version;

    fn base_artifact(id: &str, path: &str, size: u64, hash: &str) -> Artifact {
        Artifact {
            id: ArtifactId::new(id).expect("id"),
            kind: ArtifactKind::Mod,
            target: path.to_owned(),
            side: Side::Both,
            required: true,
            size,
            hashes: ArtifactHashes::from_sha256(hash.to_owned()),
            source: ArtifactSource::Embedded {
                path: format!("objects/{hash}"),
            },
            metadata: None,
        }
    }

    fn lock_with(artifacts: Vec<Artifact>) -> PackLock {
        PackLock {
            schema_version: 1,
            stage: pack_core::LockStage::Final,
            pack: pack_core::LockedPack {
                id: PackId::new("com.example.pack").expect("id"),
                version: Version::new(1, 0, 0),
            },
            runtime: pack_core::LockedRuntime {
                game: pack_core::GameRef::minecraft("1.21.1"),
                loader: None,
                java: None,
            },
            artifacts,
            overrides: pack_core::OverrideSet::default(),
            release: None,
        }
    }

    fn local(files: &[(&str, u64, &str)]) -> InstanceSnapshot {
        InstanceSnapshot {
            files: files
                .iter()
                .map(|(path, size, hash)| InstanceFile {
                    path: (*path).to_owned(),
                    size: *size,
                    sha256: Some((*hash).to_owned()),
                })
                .collect(),
        }
    }

    fn kind_for(diff: &InstanceDiff, path: &str) -> FileChangeKind {
        diff.files
            .iter()
            .find(|file| file.path == path)
            .expect("path in diff")
            .kind
    }

    #[test]
    fn every_three_way_cell_is_classified() {
        let hash = |value: u8| format!("{value:02x}");
        let base = lock_with(vec![
            base_artifact("unchanged", "mods/unchanged.jar", 1, &hash(1)),
            base_artifact("local-only", "mods/local-only.jar", 1, &hash(2)),
            base_artifact("remote-only", "mods/remote-only.jar", 1, &hash(3)),
            base_artifact("same-change", "mods/same-change.jar", 1, &hash(4)),
            base_artifact("conflict", "mods/conflict.jar", 1, &hash(5)),
            base_artifact("locally-deleted", "mods/locally-deleted.jar", 1, &hash(6)),
            base_artifact("remotely-deleted", "mods/remotely-deleted.jar", 1, &hash(7)),
            base_artifact("both-deleted", "mods/both-deleted.jar", 1, &hash(8)),
        ]);
        let remote = lock_with(vec![
            base_artifact("unchanged", "mods/unchanged.jar", 1, &hash(1)),
            base_artifact("local-only", "mods/local-only.jar", 1, &hash(2)),
            base_artifact("remote-only", "mods/remote-only.jar", 2, &hash(12)),
            base_artifact("same-change", "mods/same-change.jar", 2, &hash(13)),
            base_artifact("conflict", "mods/conflict.jar", 2, &hash(14)),
            base_artifact("locally-deleted", "mods/locally-deleted.jar", 1, &hash(6)),
            // remotely deleted: absent from remote
            // both deleted: absent from remote
            base_artifact("added-remotely", "mods/added-remotely.jar", 3, &hash(15)),
            base_artifact("added-both-same", "mods/added-both-same.jar", 3, &hash(16)),
            base_artifact(
                "added-both-conflict",
                "mods/added-both-conflict.jar",
                3,
                &hash(17),
            ),
        ]);
        let snapshot = local(&[
            ("mods/unchanged.jar", 1, &hash(1)),
            ("mods/local-only.jar", 2, &hash(11)),
            ("mods/remote-only.jar", 1, &hash(3)),
            ("mods/same-change.jar", 2, &hash(13)),
            ("mods/conflict.jar", 2, &hash(18)),
            // locally deleted: absent from local
            ("mods/remotely-deleted.jar", 1, &hash(7)),
            // both deleted: absent from local
            ("mods/added-locally.jar", 4, &hash(19)),
            ("mods/added-both-same.jar", 3, &hash(16)),
            ("mods/added-both-conflict.jar", 3, &hash(20)),
        ]);

        let diff = diff_instance(&base, &snapshot, &remote).expect("diff");
        assert_eq!(
            kind_for(&diff, "mods/unchanged.jar"),
            FileChangeKind::Unchanged
        );
        assert_eq!(
            kind_for(&diff, "mods/local-only.jar"),
            FileChangeKind::LocalOnly
        );
        assert_eq!(
            kind_for(&diff, "mods/remote-only.jar"),
            FileChangeKind::RemoteOnly
        );
        assert_eq!(
            kind_for(&diff, "mods/same-change.jar"),
            FileChangeKind::SameChange
        );
        assert_eq!(
            kind_for(&diff, "mods/conflict.jar"),
            FileChangeKind::Conflict
        );
        assert_eq!(
            kind_for(&diff, "mods/locally-deleted.jar"),
            FileChangeKind::LocallyDeleted
        );
        assert_eq!(
            kind_for(&diff, "mods/remotely-deleted.jar"),
            FileChangeKind::RemotelyDeleted
        );
        assert_eq!(
            kind_for(&diff, "mods/added-locally.jar"),
            FileChangeKind::AddedLocally
        );
        assert_eq!(
            kind_for(&diff, "mods/added-remotely.jar"),
            FileChangeKind::AddedRemotely
        );
        assert_eq!(
            kind_for(&diff, "mods/both-deleted.jar"),
            FileChangeKind::Unchanged
        );
        assert_eq!(
            kind_for(&diff, "mods/added-both-same.jar"),
            FileChangeKind::SameChange
        );
        assert_eq!(
            kind_for(&diff, "mods/added-both-conflict.jar"),
            FileChangeKind::Conflict
        );
    }

    #[test]
    fn delete_versus_modify_is_a_conflict() {
        let base = lock_with(vec![base_artifact(
            "mod",
            "mods/mod.jar",
            1,
            &"aa".repeat(32),
        )]);
        let remote = lock_with(vec![base_artifact(
            "mod",
            "mods/mod.jar",
            2,
            &"bb".repeat(32),
        )]);
        let snapshot = local(&[]);
        let diff = diff_instance(&base, &snapshot, &remote).expect("diff");
        assert_eq!(kind_for(&diff, "mods/mod.jar"), FileChangeKind::Conflict);
    }

    #[test]
    fn output_is_sorted_and_deterministic() {
        let mut artifacts = vec![
            base_artifact("b", "mods/b.jar", 1, &"aa".repeat(32)),
            base_artifact("a", "mods/a.jar", 1, &"bb".repeat(32)),
        ];
        let base = lock_with(artifacts.clone());
        artifacts.reverse();
        let remote = lock_with(artifacts);
        let snapshot = local(&[
            ("mods/c.jar", 1, &"cc".repeat(32)),
            ("mods/b.jar", 1, &"aa".repeat(32)),
        ]);
        let first = diff_instance(&base, &snapshot, &remote).expect("diff");
        let second = diff_instance(&base, &snapshot, &remote).expect("diff");
        assert_eq!(first, second);
        let paths: Vec<&str> = first.files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(paths, ["mods/a.jar", "mods/b.jar", "mods/c.jar"]);
    }

    #[test]
    fn duplicate_local_paths_are_rejected() {
        let base = lock_with(Vec::new());
        let remote = lock_with(Vec::new());
        let snapshot = local(&[
            ("config/a.toml", 1, &"aa".repeat(32)),
            ("config/a.toml", 2, &"bb".repeat(32)),
        ]);
        let error = diff_instance(&base, &snapshot, &remote).expect_err("duplicate");
        assert!(error.to_string().contains("config/a.toml"));
    }

    #[test]
    fn unknown_hashes_fall_back_to_size() {
        let base = lock_with(vec![base_artifact(
            "mod",
            "mods/mod.jar",
            10,
            &"aa".repeat(32),
        )]);
        let remote = lock_with(Vec::new());
        let snapshot = InstanceSnapshot {
            files: vec![InstanceFile {
                path: "mods/mod.jar".to_owned(),
                size: 10,
                sha256: None,
            }],
        };
        let diff = diff_instance(&base, &snapshot, &remote).expect("diff");
        assert_eq!(
            kind_for(&diff, "mods/mod.jar"),
            FileChangeKind::RemotelyDeleted
        );
        assert!(!diff.files[0].local_changed);
    }

    #[test]
    fn counts_and_actionable_are_consistent() {
        let base = lock_with(vec![
            base_artifact("a", "mods/a.jar", 1, &"aa".repeat(32)),
            base_artifact("b", "mods/b.jar", 1, &"bb".repeat(32)),
        ]);
        let remote = lock_with(vec![base_artifact("a", "mods/a.jar", 2, &"cc".repeat(32))]);
        let snapshot = local(&[
            ("mods/a.jar", 2, &"dd".repeat(32)),
            ("mods/b.jar", 1, &"bb".repeat(32)),
        ]);
        let diff = diff_instance(&base, &snapshot, &remote).expect("diff");
        let counts = diff.counts();
        assert_eq!(counts.total, 2);
        assert_eq!(counts.conflict, 1);
        assert_eq!(counts.remotely_deleted, 1);
        assert_eq!(diff.actionable().count(), 2);
        assert_eq!(diff.conflicts().count(), 1);
        assert!(diff.has_changes());
    }

    #[test]
    fn side_narrowing_detects_lost_environments() {
        use pack_core::{EnvironmentMatrix, EnvironmentSupport};
        assert!(side_narrows(Side::Both, Side::Client));
        assert!(side_narrows(
            Side::Both,
            Side::Optional(EnvironmentMatrix::new(
                EnvironmentSupport::Required,
                EnvironmentSupport::Unsupported
            ))
        ));
        assert!(!side_narrows(Side::Client, Side::Both));
        assert!(side_narrows(Side::Client, Side::Server));
    }
}
