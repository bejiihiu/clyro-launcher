//! Building a `pack.lock.json` from a manifest and a resolved artifact set.
//!
//! The builder is deliberately dumb about resolution: it takes the exact files the
//! resolver already picked, sorts them into the canonical order, and hands the
//! result to `pack-core` for validation. It never invents a version, never fills a
//! hash and never fetches anything.

use std::collections::{BTreeMap, BTreeSet};

use pack_core::PackError;
use pack_core::model::artifact::Artifact;
use pack_core::model::lock::{LockedPack, OverrideEntry, OverrideSet, PackLock, ReleaseMetadata};
use pack_core::model::manifest::PackManifest;
use pack_core::model::runtime::LockedRuntime;
use pack_core::model::stage::LockStage;
use pack_core::schema::LOCK_SCHEMA_VERSION;
use thiserror::Error;

/// Why a lock could not be built.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum BuildError {
    /// The manifest itself is invalid, so there is nothing reliable to lock.
    #[error("pack manifest is invalid: {0}")]
    Manifest(#[source] PackError),

    /// No runtime was supplied. A lock without a runtime cannot be reproduced.
    #[error("the lock builder needs a resolved runtime before it can build")]
    MissingRuntime,

    /// The release block points at a different pack version.
    #[error("release version {release} does not match manifest version {manifest}")]
    ReleaseVersionMismatch {
        /// Version declared by the manifest.
        manifest: String,
        /// Version declared by the release metadata.
        release: String,
    },

    /// Two resolved entries claim the same stable id.
    #[error("artifact id `{id}` appears more than once in the resolved set")]
    DuplicateArtifactId {
        /// The duplicated id.
        id: String,
    },

    /// Two artifacts install to the same case-insensitive destination.
    #[error("artifact target `{target}` is used by both `{first}` and `{second}`")]
    DuplicateTarget {
        /// Destination path as written on the second occurrence.
        target: String,
        /// First artifact using it.
        first: String,
        /// Second artifact using it.
        second: String,
    },

    /// Two override entries inside one environment claim the same path.
    #[error("override path `{path}` appears more than once in `{set}`")]
    DuplicateOverridePath {
        /// Override set (`common`, `client`, `server`).
        set: &'static str,
        /// The duplicated path.
        path: String,
    },

    /// An artifact and an override would write the same instance file.
    #[error(
        "override `{path}` in `{set}` collides with artifact `{artifact}` at target `{target}`"
    )]
    TargetCollision {
        /// Colliding instance-relative path.
        target: String,
        /// Artifact id occupying the path.
        artifact: String,
        /// Override set the entry came from.
        set: &'static str,
        /// Override path as written.
        path: String,
    },

    /// The assembled document failed `pack-core` validation.
    #[error("built lock is invalid: {0}")]
    InvalidLock(#[source] PackError),
}

/// Assembles a [`PackLock`] from already-resolved inputs.
///
/// Inputs are sorted on the way out, so callers can pass whatever order the
/// resolver happened to produce. Validation happens after assembly and refuses to
/// emit a lock that `pack-core` would reject.
#[derive(Debug)]
pub struct LockBuilder {
    manifest: PackManifest,
    runtime: Option<LockedRuntime>,
    artifacts: Vec<Artifact>,
    overrides: OverrideSet,
    release: Option<ReleaseMetadata>,
    stage: LockStage,
}

impl LockBuilder {
    /// Starts a builder for `manifest`.
    ///
    /// The manifest is validated in [`build`](Self::build), not here, so a caller
    /// can keep filling the builder even if it was constructed from a draft.
    pub fn new(manifest: PackManifest) -> Self {
        Self {
            manifest,
            runtime: None,
            artifacts: Vec::new(),
            overrides: OverrideSet::default(),
            release: None,
            stage: LockStage::Final,
        }
    }

    /// Sets the lock stage. Defaults to [`LockStage::Final`]; importers that do
    /// not have SHA-256 yet build a draft with [`LockStage::Draft`].
    pub fn stage(mut self, stage: LockStage) -> Self {
        self.stage = stage;
        self
    }

    /// Sets the resolved runtime. Exactly one runtime is expected; the last call
    /// wins.
    pub fn runtime(mut self, runtime: LockedRuntime) -> Self {
        self.runtime = Some(runtime);
        self
    }

    /// Appends one resolved artifact.
    pub fn artifact(mut self, artifact: Artifact) -> Self {
        self.artifacts.push(artifact);
        self
    }

    /// Appends every artifact from `artifacts`.
    pub fn artifacts(mut self, artifacts: impl IntoIterator<Item = Artifact>) -> Self {
        self.artifacts.extend(artifacts);
        self
    }

    /// Sets the override files copied from the pack repository.
    pub fn overrides(mut self, overrides: OverrideSet) -> Self {
        self.overrides = overrides;
        self
    }

    /// Attaches release metadata.
    ///
    /// The digest is not computed here; use [`crate::digest::stamp_release`] once
    /// the caller knows which channel the release belongs to.
    pub fn release(mut self, release: ReleaseMetadata) -> Self {
        self.release = Some(release);
        self
    }

    /// Sorts, checks and validates the lock.
    pub fn build(self) -> Result<PackLock, BuildError> {
        let Self {
            manifest,
            runtime,
            mut artifacts,
            mut overrides,
            release,
            stage,
        } = self;

        pack_core::validation::validate_manifest(&manifest).map_err(BuildError::Manifest)?;
        let runtime = runtime.ok_or(BuildError::MissingRuntime)?;

        if let Some(release) = &release
            && release.version != manifest.version
        {
            return Err(BuildError::ReleaseVersionMismatch {
                manifest: manifest.version.to_string(),
                release: release.version.to_string(),
            });
        }

        let mut ids = BTreeSet::new();
        for artifact in &artifacts {
            if !ids.insert(artifact.id.as_str().to_owned()) {
                return Err(BuildError::DuplicateArtifactId {
                    id: artifact.id.to_string(),
                });
            }
        }

        let mut targets: BTreeMap<String, String> = BTreeMap::new();
        for artifact in &artifacts {
            let key = artifact.target.to_ascii_lowercase();
            if let Some(first) = targets.insert(key, artifact.id.to_string()) {
                return Err(BuildError::DuplicateTarget {
                    target: artifact.target.clone(),
                    first,
                    second: artifact.id.to_string(),
                });
            }
        }

        sort_override_set(&mut overrides.common, "common")?;
        sort_override_set(&mut overrides.client, "client")?;
        sort_override_set(&mut overrides.server, "server")?;

        for (set, entries) in [
            ("common", overrides.common.as_slice()),
            ("client", overrides.client.as_slice()),
            ("server", overrides.server.as_slice()),
        ] {
            for entry in entries {
                if let Some(artifact) = targets.get(&entry.path.to_ascii_lowercase()) {
                    return Err(BuildError::TargetCollision {
                        target: entry.path.clone(),
                        artifact: artifact.clone(),
                        set,
                        path: entry.path.clone(),
                    });
                }
            }
        }

        artifacts.sort_by(|left, right| left.id.cmp(&right.id));

        let lock = PackLock {
            schema_version: LOCK_SCHEMA_VERSION,
            stage,
            pack: LockedPack {
                id: manifest.id.clone(),
                version: manifest.version.clone(),
            },
            runtime,
            artifacts,
            overrides,
            release,
        };

        pack_core::validation::validate_lock(&lock).map_err(BuildError::InvalidLock)?;
        pack_core::validation::validate_pair(&manifest, &lock).map_err(BuildError::InvalidLock)?;
        Ok(lock)
    }
}

fn sort_override_set(entries: &mut [OverrideEntry], set: &'static str) -> Result<(), BuildError> {
    let mut seen = BTreeSet::new();
    for entry in entries.iter() {
        if !seen.insert(entry.path.to_ascii_lowercase()) {
            return Err(BuildError::DuplicateOverridePath {
                set,
                path: entry.path.clone(),
            });
        }
    }
    entries.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{artifact, manifest, manifest_with_dependency, runtime, sha};
    use pack_core::ReleaseChannel;
    use pack_core::model::lock::ReleaseMetadata;
    use semver::Version;

    fn base_builder() -> LockBuilder {
        LockBuilder::new(manifest()).runtime(runtime())
    }

    #[test]
    fn ordering_and_digest_are_stable_across_shuffles() {
        let first = base_builder()
            .artifacts([
                artifact("zeta", "mods/zeta.jar", &sha(3)),
                artifact("alpha", "mods/alpha.jar", &sha(1)),
                artifact("beta", "mods/beta.jar", &sha(2)),
            ])
            .build()
            .expect("build");

        let second = base_builder()
            .artifacts([
                artifact("beta", "mods/beta.jar", &sha(2)),
                artifact("alpha", "mods/alpha.jar", &sha(1)),
                artifact("zeta", "mods/zeta.jar", &sha(3)),
            ])
            .build()
            .expect("build");

        let ids: Vec<_> = first.artifacts.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["alpha", "beta", "zeta"]);
        assert_eq!(
            pack_core::digest::compute(&first).expect("digest"),
            pack_core::digest::compute(&second).expect("digest")
        );
        assert_eq!(
            pack_core::io::serialize_lock(&first).expect("serialize"),
            pack_core::io::serialize_lock(&second).expect("serialize")
        );
    }

    #[test]
    fn overrides_are_sorted_and_duplicates_inside_a_set_are_rejected() {
        let overrides = OverrideSet {
            common: vec![
                pack_core::OverrideEntry {
                    path: "config/z.json".into(),
                    size: 10,
                    hashes: pack_core::ArtifactHashes::from_sha256(sha(4)),
                },
                pack_core::OverrideEntry {
                    path: "config/a.json".into(),
                    size: 10,
                    hashes: pack_core::ArtifactHashes::from_sha256(sha(5)),
                },
            ],
            ..OverrideSet::default()
        };
        let lock = base_builder().overrides(overrides).build().expect("build");
        let paths: Vec<_> = lock
            .overrides
            .common
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        assert_eq!(paths, ["config/a.json", "config/z.json"]);

        let duplicate = OverrideSet {
            common: vec![
                pack_core::OverrideEntry {
                    path: "config/a.json".into(),
                    size: 10,
                    hashes: pack_core::ArtifactHashes::from_sha256(sha(4)),
                },
                pack_core::OverrideEntry {
                    path: "config/a.json".into(),
                    size: 11,
                    hashes: pack_core::ArtifactHashes::from_sha256(sha(5)),
                },
            ],
            ..OverrideSet::default()
        };
        let error = base_builder()
            .overrides(duplicate)
            .build()
            .expect_err("duplicate");
        assert!(matches!(
            error,
            BuildError::DuplicateOverridePath { set: "common", .. }
        ));
    }

    #[test]
    fn floating_loader_is_rejected() {
        let mut runtime = runtime();
        runtime.loader = Some(pack_core::LoaderRef::new(
            pack_core::LoaderType::Fabric,
            "latest",
        ));
        let error = LockBuilder::new(manifest())
            .runtime(runtime)
            .build()
            .expect_err("floating");
        match error {
            BuildError::InvalidLock(error) => {
                assert_eq!(error.code(), "floating_version");
                assert!(error.to_string().contains("must be pinned"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn duplicate_id_and_target_are_actionable() {
        let error = base_builder()
            .artifact(artifact("sodium", "mods/sodium.jar", &sha(1)))
            .artifact(artifact("sodium", "mods/other.jar", &sha(2)))
            .build()
            .expect_err("duplicate id");
        assert!(matches!(
            error,
            BuildError::DuplicateArtifactId { id } if id == "sodium"
        ));

        let error = base_builder()
            .artifact(artifact("alpha", "mods/Sodium.jar", &sha(1)))
            .artifact(artifact("beta", "mods/sodium.jar", &sha(2)))
            .build()
            .expect_err("duplicate target");
        assert!(matches!(
            error,
            BuildError::DuplicateTarget { target, first, second }
                if target == "mods/sodium.jar" && first == "alpha" && second == "beta"
        ));
    }

    #[test]
    fn an_override_cannot_collide_with_an_artifact() {
        let mut overrides = OverrideSet::default();
        overrides.client.push(pack_core::OverrideEntry {
            path: "mods/sodium.jar".into(),
            size: 10,
            hashes: pack_core::ArtifactHashes::from_sha256(sha(9)),
        });
        let error = base_builder()
            .artifact(artifact("sodium", "mods/sodium.jar", &sha(1)))
            .overrides(overrides)
            .build()
            .expect_err("collision");
        assert!(matches!(error, BuildError::TargetCollision { .. }));
    }

    #[test]
    fn missing_required_dependency_is_rejected_by_pack_core() {
        let error = LockBuilder::new(manifest_with_dependency("sodium", "mods/sodium.jar"))
            .runtime(runtime())
            .build()
            .expect_err("missing dependency");
        match error {
            BuildError::InvalidLock(error) => {
                assert_eq!(error.code(), "inconsistent_pack");
                assert!(error.to_string().contains("sodium"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn release_version_must_match_the_manifest() {
        let release = ReleaseMetadata::draft(Version::new(2, 0, 0), ReleaseChannel::Stable);
        let error = base_builder()
            .release(release)
            .build()
            .expect_err("version mismatch");
        assert!(matches!(
            error,
            BuildError::ReleaseVersionMismatch { manifest, release }
                if manifest == "1.0.0" && release == "2.0.0"
        ));
    }

    #[test]
    fn missing_runtime_is_reported() {
        let error = LockBuilder::new(manifest())
            .build()
            .expect_err("missing runtime");
        assert!(matches!(error, BuildError::MissingRuntime));
    }

    #[test]
    fn draft_stage_allows_external_hashes_only() {
        let mut external_only = artifact("sodium", "mods/sodium.jar", &sha(1));
        external_only.hashes = pack_core::ArtifactHashes {
            sha1: Some("a".repeat(40)),
            sha512: Some("b".repeat(128)),
            ..pack_core::ArtifactHashes::default()
        };

        let draft = base_builder()
            .stage(LockStage::Draft)
            .artifact(external_only.clone())
            .build()
            .expect("draft builds");
        assert_eq!(draft.stage, LockStage::Draft);
        assert!(draft.artifacts[0].hashes.sha256.is_none());

        let error = base_builder()
            .artifact(external_only)
            .build()
            .expect_err("final needs sha256");
        match error {
            BuildError::InvalidLock(error) => assert_eq!(error.code(), "missing_hash"),
            other => panic!("unexpected error: {other:?}"),
        }
    }
}
