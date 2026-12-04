//! Canonical lock digest helpers.
//!
//! The digest itself lives in `pack-core`, because the writer, the validator and
//! publication all have to agree on one canonical form. This module is the thin
//! locking-specific layer on top of it: compute, check, stamp and compare.
//!
//! The release block is deliberately outside the digest. That is what makes
//! stamping idempotent: adding or changing the digest does not change the content
//! being digested.

use std::collections::BTreeMap;

use pack_core::PackError;
use pack_core::ReleaseChannel;
use pack_core::model::artifact::Artifact;
use pack_core::model::ids::ArtifactId;
use pack_core::model::lock::{PackLock, ReleaseMetadata};
use pack_core::model::runtime::LockedRuntime;

pub use pack_core::digest::LockDigest;

/// Computes the canonical digest of a lock's content.
pub fn compute(lock: &PackLock) -> Result<LockDigest, PackError> {
    pack_core::digest::compute(lock)
}

/// Checks a lock against a digest obtained elsewhere (a release manifest, a
/// channel pointer, a signature payload).
pub fn verify(lock: &PackLock, expected: &LockDigest) -> Result<(), PackError> {
    pack_core::digest::verify_against(lock, expected)
}

/// Writes release metadata and its digest in one step.
///
/// If the lock already has a release block, its optional fields (`git_tag`,
/// `min_launcher_version`) are kept; version and channel are set from the
/// arguments. Calling this twice with the same channel is idempotent: the digest
/// does not depend on the release block.
pub fn stamp_release(
    lock: &mut PackLock,
    channel: ReleaseChannel,
) -> Result<LockDigest, PackError> {
    let digest = compute(lock)?;
    match lock.release.as_mut() {
        Some(release) => {
            release.version = lock.pack.version.clone();
            release.channel = channel;
            release.lock_digest = Some(digest.clone());
        }
        None => {
            let mut release = ReleaseMetadata::draft(lock.pack.version.clone(), channel);
            release.lock_digest = Some(digest.clone());
            lock.release = Some(release);
        }
    }
    Ok(digest)
}

/// The stable identity of one artifact inside a changed lock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArtifactRef {
    /// Artifact id.
    pub id: ArtifactId,
    /// Instance-relative destination.
    pub target: String,
    /// Expected size.
    pub size: u64,
    /// Primary hash, when present.
    pub sha256: Option<String>,
}

impl ArtifactRef {
    fn from_artifact(artifact: &Artifact) -> Self {
        Self {
            id: artifact.id.clone(),
            target: artifact.target.clone(),
            size: artifact.size,
            sha256: artifact.hashes.sha256.clone(),
        }
    }
}

/// An artifact whose content changed between two locks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArtifactChange {
    /// State in the older lock.
    pub before: ArtifactRef,
    /// State in the newer lock.
    pub after: ArtifactRef,
}

/// Runtime changed between two locks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeDelta {
    /// Runtime in the older lock.
    pub before: LockedRuntime,
    /// Runtime in the newer lock.
    pub after: LockedRuntime,
}

/// Content-level summary of the difference between two locks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LockChangeSummary {
    /// Schema version difference.
    pub schema_changed: bool,
    /// Pack id or version difference.
    pub pack_changed: bool,
    /// Runtime difference, when any.
    pub runtime: Option<RuntimeDelta>,
    /// Artifacts present only in the newer lock, sorted by id.
    pub added: Vec<ArtifactRef>,
    /// Artifacts present only in the older lock, sorted by id.
    pub removed: Vec<ArtifactRef>,
    /// Artifacts present in both with different content, sorted by id.
    pub changed: Vec<ArtifactChange>,
    /// Whether any override file differs.
    pub overrides_changed: bool,
}

impl LockChangeSummary {
    /// True when the two locks have the same content.
    pub fn is_empty(&self) -> bool {
        !self.schema_changed
            && !self.pack_changed
            && self.runtime.is_none()
            && self.added.is_empty()
            && self.removed.is_empty()
            && self.changed.is_empty()
            && !self.overrides_changed
    }
}

/// Result of comparing two locks semantically.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockComparison {
    /// True when canonical content matches, ignoring formatting and array order.
    pub equivalent: bool,
    /// Digest of the older lock.
    pub before: LockDigest,
    /// Digest of the newer lock.
    pub after: LockDigest,
    /// What changed, in deterministic order.
    pub summary: LockChangeSummary,
}

/// Compares two locks by content, ignoring formatting and array order.
///
/// The release block is ignored on purpose: it is publication metadata, not pack
/// content. Two locks that differ only by channel or digest are equivalent.
pub fn compare(left: &PackLock, right: &PackLock) -> Result<LockComparison, PackError> {
    let before = compute(left)?;
    let after = compute(right)?;
    let equivalent = before == after;

    let mut before_artifacts: BTreeMap<&str, &Artifact> = BTreeMap::new();
    for artifact in &left.artifacts {
        before_artifacts.insert(artifact.id.as_str(), artifact);
    }
    let mut after_artifacts: BTreeMap<&str, &Artifact> = BTreeMap::new();
    for artifact in &right.artifacts {
        after_artifacts.insert(artifact.id.as_str(), artifact);
    }

    let mut added = Vec::new();
    let mut changed = Vec::new();
    for (id, artifact) in &after_artifacts {
        match before_artifacts.get(id) {
            Some(previous) if *previous != *artifact => changed.push(ArtifactChange {
                before: ArtifactRef::from_artifact(previous),
                after: ArtifactRef::from_artifact(artifact),
            }),
            Some(_) => {}
            None => added.push(ArtifactRef::from_artifact(artifact)),
        }
    }

    let mut removed = Vec::new();
    for (id, artifact) in &before_artifacts {
        if !after_artifacts.contains_key(id) {
            removed.push(ArtifactRef::from_artifact(artifact));
        }
    }

    let summary = LockChangeSummary {
        schema_changed: left.schema_version != right.schema_version,
        pack_changed: left.pack != right.pack,
        runtime: (left.runtime != right.runtime).then(|| RuntimeDelta {
            before: left.runtime.clone(),
            after: right.runtime.clone(),
        }),
        added,
        removed,
        changed,
        overrides_changed: left.overrides != right.overrides,
    };

    Ok(LockComparison {
        equivalent,
        before,
        after,
        summary,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{artifact, lock_with, manifest, runtime, sha};
    use pack_core::model::artifact::ArtifactKind;
    use pack_core::model::side::Side;
    use semver::Version;

    fn stamped_lock() -> PackLock {
        let mut lock = lock_with(vec![
            artifact("alpha", "mods/alpha.jar", &sha(1)),
            artifact("beta", "mods/beta.jar", &sha(2)),
        ]);
        stamp_release(&mut lock, ReleaseChannel::Stable).expect("stamp");
        lock
    }

    #[test]
    fn digest_is_stable_across_array_order() {
        let mut first = lock_with(vec![
            artifact("alpha", "mods/alpha.jar", &sha(1)),
            artifact("beta", "mods/beta.jar", &sha(2)),
        ]);
        let digest = compute(&first).expect("digest");
        first.artifacts.reverse();
        assert_eq!(compute(&first).expect("digest"), digest);
    }

    #[test]
    fn stamping_is_idempotent() {
        let mut lock = lock_with(vec![artifact("alpha", "mods/alpha.jar", &sha(1))]);
        let first = stamp_release(&mut lock, ReleaseChannel::Beta).expect("stamp");
        let release = lock.release.as_ref().expect("release");
        assert_eq!(release.version, Version::new(1, 0, 0));
        assert_eq!(release.channel, ReleaseChannel::Beta);
        assert_eq!(release.lock_digest.as_ref(), Some(&first));

        let second = stamp_release(&mut lock, ReleaseChannel::Beta).expect("stamp again");
        assert_eq!(first, second);
        assert_eq!(compute(&lock).expect("digest"), first);
        verify(&lock, &first).expect("verified");
    }

    #[test]
    fn stamping_keeps_optional_release_fields() {
        let mut lock = lock_with(Vec::new());
        let mut release = ReleaseMetadata::draft(Version::new(1, 0, 0), ReleaseChannel::Stable);
        release.git_tag = Some("v1.0.0".to_owned());
        release.min_launcher_version = Some(Version::new(0, 1, 0));
        lock.release = Some(release);

        stamp_release(&mut lock, ReleaseChannel::Beta).expect("stamp");
        let release = lock.release.as_ref().expect("release");
        assert_eq!(release.git_tag.as_deref(), Some("v1.0.0"));
        assert_eq!(release.min_launcher_version, Some(Version::new(0, 1, 0)));
        assert_eq!(release.channel, ReleaseChannel::Beta);
    }

    #[test]
    fn verify_detects_tampering() {
        let mut lock = stamped_lock();
        let digest = lock
            .release
            .as_ref()
            .and_then(|release| release.lock_digest.clone())
            .expect("digest");
        lock.artifacts[0].size += 1;
        let error = verify(&lock, &digest).expect_err("tampered");
        assert_eq!(error.code(), "digest_mismatch");
    }

    #[test]
    fn compare_reports_added_removed_and_changed_artifacts() {
        let mut left = lock_with(vec![
            artifact("alpha", "mods/alpha.jar", &sha(1)),
            artifact("beta", "mods/beta.jar", &sha(2)),
        ]);
        left.overrides.common.push(pack_core::OverrideEntry {
            path: "config/a.json".to_owned(),
            size: 3,
            hashes: pack_core::ArtifactHashes::from_sha256(sha(8)),
        });

        let mut updated = artifact("beta", "mods/beta.jar", &sha(9));
        updated.kind = ArtifactKind::File;
        updated.side = Side::Client;
        let mut right = lock_with(vec![updated, artifact("gamma", "mods/gamma.jar", &sha(3))]);
        right.runtime.loader = Some(pack_core::LoaderRef::new(
            pack_core::LoaderType::Quilt,
            "0.24.0",
        ));

        let comparison = compare(&left, &right).expect("compare");
        assert!(!comparison.equivalent);
        assert!(!comparison.summary.schema_changed);
        assert!(!comparison.summary.pack_changed);
        assert!(comparison.summary.runtime.is_some());
        assert_eq!(comparison.summary.added.len(), 1);
        assert_eq!(comparison.summary.added[0].id.as_str(), "gamma");
        assert_eq!(comparison.summary.removed.len(), 1);
        assert_eq!(comparison.summary.removed[0].id.as_str(), "alpha");
        assert_eq!(comparison.summary.changed.len(), 1);
        assert_eq!(comparison.summary.changed[0].before.id.as_str(), "beta");
        assert!(comparison.summary.overrides_changed);

        let reverse = compare(&right, &left).expect("reverse");
        assert_eq!(reverse.summary.added[0].id.as_str(), "alpha");
        assert_eq!(reverse.summary.removed[0].id.as_str(), "gamma");
    }

    #[test]
    fn compare_ignores_order_and_release_block() {
        let mut left = lock_with(vec![
            artifact("alpha", "mods/alpha.jar", &sha(1)),
            artifact("beta", "mods/beta.jar", &sha(2)),
        ]);
        let mut right = left.clone();
        right.artifacts.reverse();
        stamp_release(&mut right, ReleaseChannel::Beta).expect("stamp");

        let comparison = compare(&left, &right).expect("compare");
        assert!(comparison.equivalent);
        assert!(comparison.summary.is_empty());

        left.artifacts[0].size += 1;
        let comparison = compare(&left, &right).expect("compare");
        assert!(!comparison.equivalent);
        assert_eq!(comparison.summary.changed.len(), 1);
    }

    #[test]
    fn compare_detects_pack_and_schema_changes() {
        let left = lock_with(Vec::new());
        let mut right = left.clone();
        right.schema_version += 1;
        right.pack.version = Version::new(2, 0, 0);
        let comparison = compare(&left, &right).expect("compare");
        assert!(comparison.summary.schema_changed);
        assert!(comparison.summary.pack_changed);
        assert!(!comparison.equivalent);
    }

    #[test]
    fn summary_of_identical_locks_is_empty() {
        let manifest = manifest();
        let lock = crate::LockBuilder::new(manifest)
            .runtime(runtime())
            .build()
            .expect("build");
        let comparison = compare(&lock, &lock).expect("compare");
        assert!(comparison.equivalent);
        assert!(comparison.summary.is_empty());
        assert_eq!(comparison.before, comparison.after);
    }
}
