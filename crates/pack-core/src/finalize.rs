//! Turning a draft lock into a final one.
//!
//! Importing a `.mrpack` gives us an exact artifact list with SHA-1/SHA-512 but
//! no SHA-256, because that digest only exists once the file has been downloaded.
//! A CurseForge import has even less: file ids only, no name, size or hash. The
//! provider resolves those before this helper runs. The import therefore produces
//! a [`LockStage::Draft`] lock. After the download engine has verified the external
//! hash and computed SHA-256, this helper fills the digests in and produces a
//! [`LockStage::Final`] lock that can be installed and published.
//!
//! The draft must already have its final target and size: this helper only adds
//! SHA-256, it does not perform provider resolution. If an artifact already
//! carries a SHA-256, the computed digest must equal it; a mismatch is a typed
//! error instead of a silent identity swap.
//!
//! The input is never mutated: the draft stays valid, and a caller can inspect
//! both documents if it needs to.

use std::collections::BTreeMap;

use crate::digest;
use crate::error::PackError;
use crate::model::hashes::validate_hash;
use crate::model::lock::PackLock;
use crate::model::stage::LockStage;
use crate::validation;

/// Fills computed SHA-256 digests into `draft` and returns the final lock.
///
/// `sha256_by_artifact` maps artifact id to the lowercase hex digest computed
/// from the downloaded bytes. Every artifact in the draft must have an entry;
/// extra entries are ignored so a caller can feed the same map for several locks.
///
/// The result is re-validated as a final lock. If the draft carried release
/// metadata, its digest is cleared before validation and recomputed afterwards,
/// because adding SHA-256 changes the content the digest covers.
pub fn finalize_lock(
    draft: &PackLock,
    sha256_by_artifact: &BTreeMap<String, String>,
) -> Result<PackLock, PackError> {
    if !draft.stage.is_draft() {
        return Err(PackError::InvalidLock {
            detail: "only a draft lock can be finalized".to_owned(),
        });
    }

    let mut lock = draft.clone();
    lock.stage = LockStage::Final;

    for artifact in &mut lock.artifacts {
        let id = artifact.id.as_str().to_owned();
        let Some(sha256) = sha256_by_artifact.get(&id) else {
            return Err(PackError::MissingHash {
                item: artifact.label(),
                algorithm: "sha256",
            });
        };
        validate_hash(&artifact.label(), "sha256", sha256)?;
        // a draft may already carry an identity digest; computed bytes that
        // disagree mean the draft and the download are different files, so never
        // silently overwrite one identity with the other
        if let Some(existing) = artifact.hashes.sha256.as_deref()
            && existing != sha256
        {
            return Err(PackError::HashMismatch {
                item: artifact.label(),
                expected: existing.to_owned(),
                actual: sha256.clone(),
            });
        }
        artifact.hashes.sha256 = Some(sha256.clone());
    }

    // a digest stamped on a draft is stale the moment SHA-256 is added
    if let Some(release) = lock.release.as_mut() {
        release.lock_digest = None;
    }

    validation::validate_lock(&lock)?;

    if lock.release.is_some() {
        let digest = digest::compute(&lock)?;
        if let Some(release) = lock.release.as_mut() {
            release.lock_digest = Some(digest);
        }
    }

    Ok(lock)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::artifact::{Artifact, ArtifactKind};
    use crate::model::hashes::ArtifactHashes;
    use crate::model::ids::ArtifactId;
    use crate::model::lock::{LockedPack, OverrideSet, ReleaseMetadata};
    use crate::model::runtime::{GameRef, LockedRuntime};
    use crate::model::side::Side;
    use crate::model::source::ArtifactSource;
    use semver::Version;

    fn sha256(seed: u8) -> String {
        format!("{seed:02x}").repeat(32)
    }

    fn draft_artifact(id: &str) -> Artifact {
        Artifact {
            id: ArtifactId::new(id).expect("id"),
            kind: ArtifactKind::Mod,
            target: format!("mods/{id}.jar"),
            side: Side::Both,
            required: true,
            size: 10,
            hashes: ArtifactHashes {
                sha1: Some("a".repeat(40)),
                sha512: Some("b".repeat(128)),
                ..ArtifactHashes::default()
            },
            source: ArtifactSource::Direct {
                url: format!("https://cdn.example.org/{id}.jar"),
            },
            metadata: None,
        }
    }

    fn draft() -> PackLock {
        PackLock {
            schema_version: 1,
            stage: LockStage::Draft,
            pack: LockedPack {
                id: "com.example.pack".parse().expect("id"),
                version: Version::new(1, 0, 0),
            },
            runtime: LockedRuntime {
                game: GameRef::minecraft("1.21.1"),
                loader: None,
                java: None,
            },
            artifacts: vec![draft_artifact("alpha")],
            overrides: OverrideSet::default(),
            release: None,
        }
    }

    #[test]
    fn fills_hashes_and_validates_the_final_lock() {
        let finalized = finalize_lock(&draft(), &BTreeMap::from([("alpha".into(), sha256(1))]))
            .expect("finalize");
        assert_eq!(finalized.stage, LockStage::Final);
        assert_eq!(
            finalized.artifacts[0].hashes.sha256.as_deref(),
            Some(sha256(1).as_str())
        );
        validation::validate_lock(&finalized).expect("valid final");
        // the draft is untouched
        assert!(draft().artifacts[0].hashes.sha256.is_none());
    }

    #[test]
    fn non_draft_input_is_rejected() {
        let mut final_lock = draft();
        final_lock.stage = LockStage::Final;
        let error = finalize_lock(&final_lock, &BTreeMap::new()).expect_err("not a draft");
        assert_eq!(error.code(), "invalid_lock");
    }

    #[test]
    fn missing_or_invalid_digests_are_typed() {
        let error = finalize_lock(&draft(), &BTreeMap::new()).expect_err("missing digest");
        assert_eq!(error.code(), "missing_hash");

        let error = finalize_lock(&draft(), &BTreeMap::from([("alpha".into(), "abc".into())]))
            .expect_err("bad digest");
        assert_eq!(error.code(), "invalid_hash");
    }

    #[test]
    fn existing_identity_digest_must_match_the_computed_one() {
        let mut draft = draft();
        draft.artifacts[0].hashes.sha256 = Some(sha256(9));

        let same = finalize_lock(&draft, &BTreeMap::from([("alpha".into(), sha256(9))]))
            .expect("same digest finalizes");
        assert_eq!(
            same.artifacts[0].hashes.sha256.as_deref(),
            Some(sha256(9).as_str())
        );

        let error = finalize_lock(&draft, &BTreeMap::from([("alpha".into(), sha256(10))]))
            .expect_err("different bytes must not be accepted");
        assert_eq!(error.code(), "hash_mismatch");
    }

    #[test]
    fn release_digest_is_recomputed() {
        let mut draft = draft();
        draft.release = Some(ReleaseMetadata::draft(
            Version::new(1, 0, 0),
            crate::model::channel::ReleaseChannel::Stable,
        ));
        let finalized = finalize_lock(&draft, &BTreeMap::from([("alpha".into(), sha256(2))]))
            .expect("finalize");
        let release = finalized.release.as_ref().expect("release");
        assert!(release.lock_digest.is_some());
        digest::verify(&finalized).expect("digest matches");
    }

    #[test]
    fn extra_map_entries_are_ignored() {
        let finalized = finalize_lock(
            &draft(),
            &BTreeMap::from([("alpha".into(), sha256(3)), ("unused".into(), sha256(4))]),
        )
        .expect("finalize");
        assert_eq!(finalized.artifacts.len(), 1);
    }
}
