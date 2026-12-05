//! Checking a lock against the manifest that produced it.
//!
//! Verification is a report, not a boolean. Some disagreements are fatal (the lock
//! cannot install what the manifest promised), others are worth surfacing but do
//! not stop an install (a release published to a non-default channel, an opaque
//! provider range that cannot be checked locally). Callers decide what to do with
//! warnings.

use std::collections::BTreeMap;

use pack_core::PackError;
use pack_core::digest::LockDigest;
use pack_core::model::artifact::Artifact;
use pack_core::model::lock::PackLock;
use pack_core::model::manifest::PackManifest;
use pack_core::model::side::Environment;
use semver::Version;

/// How serious one verification finding is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LockSeverity {
    /// The lock must not be installed as-is.
    Error,
    /// The lock is installable but something is worth telling the user about.
    Warning,
}

/// Machine-readable reason for a verification finding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum LockIssueCode {
    /// The lock is not a valid lock document on its own.
    InvalidLock,
    /// Manifest and lock name different packs.
    PackIdMismatch,
    /// Manifest and lock carry different pack versions.
    PackVersionMismatch,
    /// Game id or version differ.
    RuntimeGameMismatch,
    /// Loader family or build differ.
    RuntimeLoaderMismatch,
    /// The locked Java major does not satisfy the manifest floor.
    JavaRequirementMismatch,
    /// The manifest requires Java but the lock does not pin any.
    JavaRequirementMissing,
    /// The lock pins Java while the manifest declares no requirement.
    JavaPinnedWithoutRequirement,
    /// A required manifest dependency has no artifact.
    MissingDependency,
    /// An optional manifest dependency has no artifact.
    OptionalDependencyMissing,
    /// An artifact exists for a dependency the manifest declares incompatible.
    IncompatibleDependencyPresent,
    /// The artifact kind does not match the dependency kind.
    DependencyKindMismatch,
    /// The artifact installs somewhere other than the declared target.
    DependencyTargetMismatch,
    /// The artifact covers fewer environments than the dependency.
    DependencySideMismatch,
    /// The artifact covers more environments than the dependency.
    DependencySideBroader,
    /// A required dependency resolved to a non-required artifact.
    DependencyRequiredMismatch,
    /// An optional dependency resolved to a required artifact.
    DependencyRequiredTooStrict,
    /// A semver constraint is not satisfied by the recorded provider version.
    DependencyConstraintUnsatisfied,
    /// The constraint uses provider syntax, so it cannot be checked locally.
    DependencyConstraintUnverifiable,
    /// Two entries write the same instance path.
    DuplicateTarget,
    /// An artifact or override has no SHA-256.
    MissingHash,
    /// The lock is a draft; SHA-256 digests will be filled in after download.
    DraftLock,
    /// The lock carries no release block (a draft).
    ReleaseMetadataMissing,
    /// The release block version differs from the lock version.
    ReleaseVersionMismatch,
    /// The release channel is not the manifest default channel.
    ReleaseChannelMismatch,
    /// The release block has no digest.
    ReleaseDigestMissing,
    /// The stored and computed digests differ.
    DigestMismatch,
    /// The git tag is neither `v<version>` nor `<version>`.
    ReleaseGitTagUnusual,
}

impl LockIssueCode {
    /// Stable token suitable for logs, tests and UI switching.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidLock => "invalid_lock",
            Self::PackIdMismatch => "pack_id_mismatch",
            Self::PackVersionMismatch => "pack_version_mismatch",
            Self::RuntimeGameMismatch => "runtime_game_mismatch",
            Self::RuntimeLoaderMismatch => "runtime_loader_mismatch",
            Self::JavaRequirementMismatch => "java_requirement_mismatch",
            Self::JavaRequirementMissing => "java_requirement_missing",
            Self::JavaPinnedWithoutRequirement => "java_pinned_without_requirement",
            Self::MissingDependency => "missing_dependency",
            Self::OptionalDependencyMissing => "optional_dependency_missing",
            Self::IncompatibleDependencyPresent => "incompatible_dependency_present",
            Self::DependencyKindMismatch => "dependency_kind_mismatch",
            Self::DependencyTargetMismatch => "dependency_target_mismatch",
            Self::DependencySideMismatch => "dependency_side_mismatch",
            Self::DependencySideBroader => "dependency_side_broader",
            Self::DependencyRequiredMismatch => "dependency_required_mismatch",
            Self::DependencyRequiredTooStrict => "dependency_required_too_strict",
            Self::DependencyConstraintUnsatisfied => "dependency_constraint_unsatisfied",
            Self::DependencyConstraintUnverifiable => "dependency_constraint_unverifiable",
            Self::DuplicateTarget => "duplicate_target",
            Self::MissingHash => "missing_hash",
            Self::DraftLock => "draft_lock",
            Self::ReleaseMetadataMissing => "release_metadata_missing",
            Self::ReleaseVersionMismatch => "release_version_mismatch",
            Self::ReleaseChannelMismatch => "release_channel_mismatch",
            Self::ReleaseDigestMissing => "release_digest_missing",
            Self::DigestMismatch => "digest_mismatch",
            Self::ReleaseGitTagUnusual => "release_git_tag_unusual",
        }
    }
}

/// One finding from [`verify_lock`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockIssue {
    /// Error or warning.
    pub severity: LockSeverity,
    /// Machine-readable reason.
    pub code: LockIssueCode,
    /// Artifact id, dependency id, path or field this is about.
    pub subject: Option<String>,
    /// Human-readable explanation.
    pub message: String,
}

/// Structured verification result.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LockVerification {
    /// Digest computed from the lock content, even when the release block is
    /// missing.
    pub digest: Option<LockDigest>,
    /// Everything that was noticed, in check order.
    pub issues: Vec<LockIssue>,
}

impl LockVerification {
    /// True when no error was reported. Warnings are allowed.
    pub fn is_valid(&self) -> bool {
        !self
            .issues
            .iter()
            .any(|issue| issue.severity == LockSeverity::Error)
    }

    /// True when at least one warning was reported.
    pub fn has_warnings(&self) -> bool {
        self.issues
            .iter()
            .any(|issue| issue.severity == LockSeverity::Warning)
    }

    /// Only the fatal findings.
    pub fn errors(&self) -> impl Iterator<Item = &LockIssue> {
        self.issues
            .iter()
            .filter(|issue| issue.severity == LockSeverity::Error)
    }

    /// Only the advisory findings.
    pub fn warnings(&self) -> impl Iterator<Item = &LockIssue> {
        self.issues
            .iter()
            .filter(|issue| issue.severity == LockSeverity::Warning)
    }

    fn push(
        &mut self,
        severity: LockSeverity,
        code: LockIssueCode,
        subject: Option<String>,
        message: String,
    ) {
        // pack-core validation and the checks below overlap on digest/hash/target
        // problems; only report the first finding for a given code+subject
        if self
            .issues
            .iter()
            .any(|issue| issue.code == code && issue.subject == subject)
        {
            return;
        }
        self.issues.push(LockIssue {
            severity,
            code,
            subject,
            message,
        });
    }

    fn error(
        &mut self,
        code: LockIssueCode,
        subject: impl Into<Option<String>>,
        message: impl Into<String>,
    ) {
        self.push(LockSeverity::Error, code, subject.into(), message.into());
    }

    fn warning(
        &mut self,
        code: LockIssueCode,
        subject: impl Into<Option<String>>,
        message: impl Into<String>,
    ) {
        self.push(LockSeverity::Warning, code, subject.into(), message.into());
    }

    fn push_pack_error(&mut self, error: &PackError) {
        let (code, subject) = match error {
            PackError::MissingHash { item, .. } => (LockIssueCode::MissingHash, Some(item.clone())),
            PackError::UnverifiableDraftHash { item } => {
                (LockIssueCode::MissingHash, Some(item.clone()))
            }
            PackError::DuplicateTarget { target, .. } => {
                (LockIssueCode::DuplicateTarget, Some(target.clone()))
            }
            PackError::DigestMismatch { .. } => (
                LockIssueCode::DigestMismatch,
                Some("release.lockDigest".to_owned()),
            ),
            PackError::FloatingVersion { field, .. } => {
                (LockIssueCode::InvalidLock, Some(field.clone()))
            }
            PackError::NonDeterministicOrdering { list, .. } => {
                (LockIssueCode::InvalidLock, Some((*list).to_owned()))
            }
            _ => (LockIssueCode::InvalidLock, None),
        };
        self.error(code, subject, error.to_string());
    }
}

/// Verifies that `lock` is the exact content `manifest` promises.
///
/// The lock is first validated on its own with `pack-core`, then compared with the
/// manifest. The returned report always contains the computed digest, so a caller
/// can publish it next to the lock.
pub fn verify_lock(manifest: &PackManifest, lock: &PackLock) -> LockVerification {
    let mut verification = LockVerification::default();

    if lock.stage.is_draft() {
        verification.warning(
            LockIssueCode::DraftLock,
            Some("stage".to_owned()),
            "lock is a draft; SHA-256 digests must be added after download before publishing"
                .to_owned(),
        );
    }

    if manifest.id != lock.pack.id {
        verification.error(
            LockIssueCode::PackIdMismatch,
            Some("pack.id".to_owned()),
            format!(
                "manifest id `{}` does not match lock id `{}`",
                manifest.id, lock.pack.id
            ),
        );
    }
    if manifest.version != lock.pack.version {
        verification.error(
            LockIssueCode::PackVersionMismatch,
            Some("pack.version".to_owned()),
            format!(
                "manifest version {} does not match lock version {}",
                manifest.version, lock.pack.version
            ),
        );
    }

    if let Err(error) = pack_core::validation::validate_lock(lock) {
        verification.push_pack_error(&error);
    }

    check_runtime(manifest, lock, &mut verification);
    check_dependencies(manifest, lock, &mut verification);
    check_cross_targets(lock, &mut verification);

    let computed = match crate::digest::compute(lock) {
        Ok(digest) => Some(digest),
        Err(error) => {
            verification.push_pack_error(&error);
            None
        }
    };
    check_release(manifest, lock, computed.as_ref(), &mut verification);
    verification.digest = computed;
    verification
}

fn check_runtime(manifest: &PackManifest, lock: &PackLock, verification: &mut LockVerification) {
    if manifest.game.id != lock.runtime.game.id
        || manifest.game.version != lock.runtime.game.version
    {
        verification.error(
            LockIssueCode::RuntimeGameMismatch,
            Some("runtime.game".to_owned()),
            format!(
                "manifest targets {} {} but the lock targets {} {}",
                manifest.game.id,
                manifest.game.version,
                lock.runtime.game.id,
                lock.runtime.game.version
            ),
        );
    }

    match (&manifest.loader, &lock.runtime.loader) {
        (None, None) => {}
        (Some(manifest_loader), Some(lock_loader))
            if manifest_loader.loader_type == lock_loader.loader_type
                && manifest_loader.version == lock_loader.version => {}
        _ => verification.error(
            LockIssueCode::RuntimeLoaderMismatch,
            Some("runtime.loader".to_owned()),
            format!(
                "manifest loader {} does not match lock loader {}",
                loader_label(manifest.loader.as_ref()),
                loader_label(lock.runtime.loader.as_ref())
            ),
        ),
    }

    match (manifest.java, lock.runtime.java) {
        (Some(required), Some(locked)) if !required.is_satisfied_by(locked.major) => {
            verification.error(
                LockIssueCode::JavaRequirementMismatch,
                Some("runtime.java".to_owned()),
                format!(
                    "manifest needs Java {} or newer but the lock pins Java {}",
                    required.floor(),
                    locked.major
                ),
            );
        }
        (Some(required), None) => {
            verification.error(
                LockIssueCode::JavaRequirementMissing,
                Some("runtime.java".to_owned()),
                format!(
                    "manifest needs Java {} or newer but the lock does not pin one",
                    required.floor()
                ),
            );
        }
        (None, Some(locked)) => {
            verification.warning(
                LockIssueCode::JavaPinnedWithoutRequirement,
                Some("runtime.java".to_owned()),
                format!(
                    "lock pins Java {} but the manifest declares no Java requirement",
                    locked.major
                ),
            );
        }
        _ => {}
    }
}

fn loader_label(loader: Option<&pack_core::LoaderRef>) -> String {
    match loader {
        Some(loader) => format!("{} {}", loader.loader_type, loader.version),
        None => "vanilla".to_owned(),
    }
}

fn check_dependencies(
    manifest: &PackManifest,
    lock: &PackLock,
    verification: &mut LockVerification,
) {
    for dependency in &manifest.dependencies {
        if dependency.is_incompatible() {
            if lock.artifact(dependency.id.as_str()).is_some() {
                verification.error(
                    LockIssueCode::IncompatibleDependencyPresent,
                    Some(dependency.id.to_string()),
                    format!(
                        "dependency `{}` is declared incompatible but is present in the lock",
                        dependency.id
                    ),
                );
            }
            continue;
        }

        let Some(artifact) = lock.artifact(dependency.id.as_str()) else {
            if dependency.is_required() {
                verification.error(
                    LockIssueCode::MissingDependency,
                    Some(dependency.id.to_string()),
                    format!(
                        "required dependency `{}` is missing from the lock (target `{}`)",
                        dependency.id, dependency.target
                    ),
                );
            } else {
                verification.warning(
                    LockIssueCode::OptionalDependencyMissing,
                    Some(dependency.id.to_string()),
                    format!("optional dependency `{}` has no artifact", dependency.id),
                );
            }
            continue;
        };

        let expected_kind = dependency.kind.as_artifact_kind();
        if artifact.kind != expected_kind {
            verification.error(
                LockIssueCode::DependencyKindMismatch,
                Some(dependency.id.to_string()),
                format!(
                    "dependency `{}` is a {} but the lock has a {}",
                    dependency.id, expected_kind, artifact.kind
                ),
            );
        }

        if !dependency.target.is_empty() && artifact.target != dependency.target {
            verification.error(
                LockIssueCode::DependencyTargetMismatch,
                Some(dependency.id.to_string()),
                format!(
                    "dependency `{}` declares target `{}` but the lock installs `{}`",
                    dependency.id, dependency.target, artifact.target
                ),
            );
        }

        check_side(dependency, artifact, verification);
        check_required(dependency, artifact, verification);
        if let Some(constraint) = &dependency.version {
            check_constraint(dependency, artifact, constraint, verification);
        }
    }
}

fn check_side(
    dependency: &pack_core::Dependency,
    artifact: &Artifact,
    verification: &mut LockVerification,
) {
    let mut narrower = false;
    let mut broader = false;
    for environment in [Environment::Client, Environment::Server] {
        let needed = dependency.side.applies_to(environment);
        let provided = artifact.side.applies_to(environment);
        if needed && !provided {
            narrower = true;
        }
        if !needed && provided {
            broader = true;
        }
    }

    if narrower {
        verification.error(
            LockIssueCode::DependencySideMismatch,
            Some(dependency.id.to_string()),
            format!(
                "dependency `{}` has side {:?} but the artifact only covers {:?}",
                dependency.id, dependency.side, artifact.side
            ),
        );
    } else if broader {
        verification.warning(
            LockIssueCode::DependencySideBroader,
            Some(dependency.id.to_string()),
            format!(
                "dependency `{}` has side {:?} but the artifact is installed for {:?}",
                dependency.id, dependency.side, artifact.side
            ),
        );
    }
}

fn check_required(
    dependency: &pack_core::Dependency,
    artifact: &Artifact,
    verification: &mut LockVerification,
) {
    if dependency.is_required() && !artifact.required {
        verification.error(
            LockIssueCode::DependencyRequiredMismatch,
            Some(dependency.id.to_string()),
            format!(
                "dependency `{}` is required but the lock marks the artifact optional",
                dependency.id
            ),
        );
    } else if !dependency.is_required() && artifact.required {
        verification.warning(
            LockIssueCode::DependencyRequiredTooStrict,
            Some(dependency.id.to_string()),
            format!(
                "dependency `{}` is optional but the lock marks the artifact required",
                dependency.id
            ),
        );
    }
}

fn check_constraint(
    dependency: &pack_core::Dependency,
    artifact: &Artifact,
    constraint: &pack_core::VersionConstraint,
    verification: &mut LockVerification,
) {
    let recorded = artifact
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.provider_version.as_deref());

    if constraint.is_provider_range() {
        match recorded {
            Some(version) if version == constraint.as_str() => {}
            Some(version) => verification.warning(
                LockIssueCode::DependencyConstraintUnverifiable,
                Some(dependency.id.to_string()),
                format!(
                    "dependency `{}` uses provider version range `{}`; recorded version `{version}` cannot be checked locally",
                    dependency.id,
                    constraint.as_str()
                ),
            ),
            None => verification.warning(
                LockIssueCode::DependencyConstraintUnverifiable,
                Some(dependency.id.to_string()),
                format!(
                    "dependency `{}` uses provider version range `{}` and records no provider version",
                    dependency.id,
                    constraint.as_str()
                ),
            ),
        }
        return;
    }

    let Some(recorded) = recorded else {
        verification.warning(
            LockIssueCode::DependencyConstraintUnverifiable,
            Some(dependency.id.to_string()),
            format!(
                "dependency `{}` constrains `{}` but records no provider version",
                dependency.id,
                constraint.as_str()
            ),
        );
        return;
    };
    let Ok(version) = Version::parse(recorded) else {
        verification.warning(
            LockIssueCode::DependencyConstraintUnverifiable,
            Some(dependency.id.to_string()),
            format!(
                "dependency `{}` records provider version `{recorded}`, which is not semver",
                dependency.id
            ),
        );
        return;
    };
    if !constraint.matches(&version) {
        verification.error(
            LockIssueCode::DependencyConstraintUnsatisfied,
            Some(dependency.id.to_string()),
            format!(
                "dependency `{}` requires `{}` but the lock records `{recorded}`",
                dependency.id,
                constraint.as_str()
            ),
        );
    }
}

fn check_cross_targets(lock: &PackLock, verification: &mut LockVerification) {
    let mut artifact_targets: BTreeMap<String, &str> = BTreeMap::new();
    for artifact in &lock.artifacts {
        artifact_targets.insert(artifact.target.to_ascii_lowercase(), artifact.id.as_str());
    }

    for (set, entries) in [
        ("common", lock.overrides.common.as_slice()),
        ("client", lock.overrides.client.as_slice()),
        ("server", lock.overrides.server.as_slice()),
    ] {
        for entry in entries {
            if let Some(artifact) = artifact_targets.get(&entry.path.to_ascii_lowercase()) {
                verification.error(
                    LockIssueCode::DuplicateTarget,
                    Some(entry.path.clone()),
                    format!(
                        "override `{}` in `{set}` collides with artifact `{artifact}`",
                        entry.path
                    ),
                );
            }
        }
    }
}

fn check_release(
    manifest: &PackManifest,
    lock: &PackLock,
    computed: Option<&LockDigest>,
    verification: &mut LockVerification,
) {
    let Some(release) = &lock.release else {
        verification.warning(
            LockIssueCode::ReleaseMetadataMissing,
            Some("release".to_owned()),
            "lock has no release block; treat it as a draft until it is stamped".to_owned(),
        );
        return;
    };

    if release.version != lock.pack.version {
        verification.error(
            LockIssueCode::ReleaseVersionMismatch,
            Some("release.version".to_owned()),
            format!(
                "release version {} does not match lock version {}",
                release.version, lock.pack.version
            ),
        );
    }

    if release.channel != manifest.distribution.default_channel {
        verification.warning(
            LockIssueCode::ReleaseChannelMismatch,
            Some("release.channel".to_owned()),
            format!(
                "release is on channel `{}` but the manifest default channel is `{}`",
                release.channel, manifest.distribution.default_channel
            ),
        );
    }

    match &release.lock_digest {
        // a draft is expected to be unstamped; the DraftLock warning already says so
        None if lock.stage.is_draft() => {}
        None => verification.error(
            LockIssueCode::ReleaseDigestMissing,
            Some("release.lockDigest".to_owned()),
            "release block has no lock digest; a published lock needs one".to_owned(),
        ),
        Some(expected) if computed != Some(expected) => verification.error(
            LockIssueCode::DigestMismatch,
            Some("release.lockDigest".to_owned()),
            format!(
                "stored digest {expected} does not match computed digest {}",
                computed.map_or_else(|| "<unavailable>".to_owned(), |digest| digest.to_string())
            ),
        ),
        Some(_) => {}
    }

    if let Some(tag) = release.git_tag.as_deref() {
        let version = lock.pack.version.to_string();
        let prefixed = format!("v{version}");
        if tag != prefixed.as_str() && tag != version.as_str() {
            verification.warning(
                LockIssueCode::ReleaseGitTagUnusual,
                Some("release.gitTag".to_owned()),
                format!("git tag `{tag}` does not follow `v{version}` or `{version}`"),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LockBuilder;
    use crate::digest::stamp_release;
    use crate::test_support::{artifact, manifest, manifest_with_dependency, runtime, sha};
    use pack_core::model::artifact::{ArtifactKind, ArtifactMetadata};
    use pack_core::model::dependency::{
        ContentProvider, Dependency, DependencyKind, DependencyOrigin, DependencyRelation,
    };
    use pack_core::model::side::Side;
    use pack_core::{ReleaseChannel, VersionConstraint};
    use semver::Version;

    fn build(manifest: pack_core::PackManifest) -> PackLock {
        LockBuilder::new(manifest)
            .runtime(runtime())
            .artifact(artifact("sodium", "mods/sodium.jar", &sha(1)))
            .build()
            .expect("build")
    }

    #[test]
    fn built_lock_verifies_without_errors() {
        let manifest = manifest_with_dependency("sodium", "mods/sodium.jar");
        let lock = build(manifest.clone());
        let report = verify_lock(&manifest, &lock);
        assert!(report.is_valid(), "{:?}", report.issues);
        assert!(report.digest.is_some());
        assert!(
            report
                .warnings()
                .any(|issue| issue.code == LockIssueCode::ReleaseMetadataMissing)
        );
    }

    #[test]
    fn tampered_content_breaks_the_digest() {
        let manifest = manifest_with_dependency("sodium", "mods/sodium.jar");
        let mut lock = build(manifest.clone());
        stamp_release(&mut lock, ReleaseChannel::Stable).expect("stamp");

        let mut tampered = lock.clone();
        tampered.artifacts[0].hashes.sha256 = Some(sha(7));
        let report = verify_lock(&manifest, &tampered);
        assert!(!report.is_valid());
        assert!(
            report
                .errors()
                .any(|issue| issue.code == LockIssueCode::DigestMismatch)
        );
    }

    #[test]
    fn missing_manifest_dependency_is_reported() {
        let manifest = manifest_with_dependency("sodium", "mods/sodium.jar");
        let lock = crate::test_support::lock_with(Vec::new());
        let report = verify_lock(&manifest, &lock);
        assert!(!report.is_valid());
        assert!(report.errors().any(|issue| {
            issue.code == LockIssueCode::MissingDependency
                && issue.subject.as_deref() == Some("sodium")
        }));
    }

    #[test]
    fn release_channel_mismatch_is_surfaced() {
        let manifest = manifest_with_dependency("sodium", "mods/sodium.jar");
        let mut lock = build(manifest.clone());
        let digest = stamp_release(&mut lock, ReleaseChannel::Beta).expect("stamp");
        assert!(lock.release.as_ref().expect("release").lock_digest == Some(digest));

        let report = verify_lock(&manifest, &lock);
        assert!(
            report.is_valid(),
            "{:?}",
            report.errors().collect::<Vec<_>>()
        );
        assert!(report.warnings().any(|issue| {
            issue.code == LockIssueCode::ReleaseChannelMismatch
                && issue.subject.as_deref() == Some("release.channel")
        }));
    }

    #[test]
    fn runtime_and_java_disagreements_are_errors() {
        let manifest = manifest_with_dependency("sodium", "mods/sodium.jar");
        let mut lock = build(manifest.clone());
        lock.runtime.loader = Some(pack_core::LoaderRef::new(
            pack_core::LoaderType::Forge,
            "47.2.0",
        ));
        lock.runtime.java = None;
        let report = verify_lock(&manifest, &lock);
        assert!(
            report
                .errors()
                .any(|issue| issue.code == LockIssueCode::RuntimeLoaderMismatch)
        );
        assert!(
            report
                .errors()
                .any(|issue| issue.code == LockIssueCode::JavaRequirementMissing)
        );
    }

    #[test]
    fn dependency_kind_target_side_and_required_flags_are_checked() {
        let mut manifest = manifest();
        manifest.dependencies.push(Dependency {
            id: "sodium".parse().expect("id"),
            kind: DependencyKind::Mod,
            origin: DependencyOrigin::Provider {
                provider: ContentProvider::Modrinth,
                project_id: "AANobbMI".to_owned(),
            },
            version: None,
            target: "mods/sodium.jar".to_owned(),
            side: Side::Client,
            relation: DependencyRelation::Required,
            size: None,
            hashes: pack_core::ArtifactHashes::default(),
        });
        let mut artifact = artifact("sodium", "mods/wrong.jar", &sha(1));
        artifact.kind = ArtifactKind::File;
        artifact.side = Side::Server;
        artifact.required = false;
        let mut lock = build(manifest.clone());
        lock.artifacts[0] = artifact;
        // the lock is now internally valid but disagrees with the manifest
        pack_core::validation::validate_lock(&lock).expect("self-consistent");

        let report = verify_lock(&manifest, &lock);
        for code in [
            LockIssueCode::DependencyKindMismatch,
            LockIssueCode::DependencyTargetMismatch,
            LockIssueCode::DependencySideMismatch,
            LockIssueCode::DependencyRequiredMismatch,
        ] {
            assert!(
                report.errors().any(|issue| issue.code == code),
                "missing {code:?}"
            );
        }
    }

    #[test]
    fn semver_constraint_is_checked_against_the_recorded_version() {
        let mut manifest = manifest();
        manifest.dependencies.push(Dependency {
            id: "sodium".parse().expect("id"),
            kind: DependencyKind::Mod,
            origin: DependencyOrigin::Provider {
                provider: ContentProvider::Modrinth,
                project_id: "AANobbMI".to_owned(),
            },
            version: Some(VersionConstraint::parse("^2.0.0").expect("constraint")),
            target: "mods/sodium.jar".to_owned(),
            side: Side::Both,
            relation: DependencyRelation::Required,
            size: None,
            hashes: pack_core::ArtifactHashes::default(),
        });
        let mut artifact = artifact("sodium", "mods/sodium.jar", &sha(1));
        artifact.metadata = Some(ArtifactMetadata {
            provider_version: Some("1.0.0".to_owned()),
            ..ArtifactMetadata::default()
        });
        let lock = LockBuilder::new(manifest.clone())
            .runtime(runtime())
            .artifact(artifact)
            .build()
            .expect("build");

        let report = verify_lock(&manifest, &lock);
        assert!(report.errors().any(|issue| {
            issue.code == LockIssueCode::DependencyConstraintUnsatisfied
                && issue.subject.as_deref() == Some("sodium")
        }));
    }

    #[test]
    fn opaque_provider_range_is_a_warning_not_a_guess() {
        let mut manifest = manifest();
        manifest.dependencies.push(Dependency {
            id: "sodium".parse().expect("id"),
            kind: DependencyKind::Mod,
            origin: DependencyOrigin::Provider {
                provider: ContentProvider::Modrinth,
                project_id: "AANobbMI".to_owned(),
            },
            version: Some(VersionConstraint::parse("mc1.21-0.5.11").expect("constraint")),
            target: "mods/sodium.jar".to_owned(),
            side: Side::Both,
            relation: DependencyRelation::Required,
            size: None,
            hashes: pack_core::ArtifactHashes::default(),
        });
        let lock = LockBuilder::new(manifest.clone())
            .runtime(runtime())
            .artifact(artifact("sodium", "mods/sodium.jar", &sha(1)))
            .build()
            .expect("build");

        let report = verify_lock(&manifest, &lock);
        assert!(report.is_valid());
        assert!(report.warnings().any(|issue| {
            issue.code == LockIssueCode::DependencyConstraintUnverifiable
                && issue.subject.as_deref() == Some("sodium")
        }));
    }

    #[test]
    fn incompatible_dependency_must_not_be_locked() {
        let mut manifest = manifest();
        manifest.dependencies.push(Dependency {
            id: "old".parse().expect("id"),
            kind: DependencyKind::Mod,
            origin: DependencyOrigin::Provider {
                provider: ContentProvider::Modrinth,
                project_id: "old".to_owned(),
            },
            version: None,
            target: String::new(),
            side: Side::Both,
            relation: DependencyRelation::Incompatible,
            size: None,
            hashes: pack_core::ArtifactHashes::default(),
        });
        let lock = LockBuilder::new(manifest.clone())
            .runtime(runtime())
            .artifact(artifact("old", "mods/old.jar", &sha(1)))
            .build()
            .expect("build");

        let report = verify_lock(&manifest, &lock);
        assert!(report.errors().any(|issue| {
            issue.code == LockIssueCode::IncompatibleDependencyPresent
                && issue.subject.as_deref() == Some("old")
        }));
    }

    #[test]
    fn release_without_a_digest_is_rejected_and_draft_is_a_warning() {
        let manifest = manifest_with_dependency("sodium", "mods/sodium.jar");
        let mut lock = build(manifest.clone());
        lock.release = Some(pack_core::ReleaseMetadata::draft(
            Version::new(1, 0, 0),
            ReleaseChannel::Stable,
        ));
        let report = verify_lock(&manifest, &lock);
        assert!(
            report
                .errors()
                .any(|issue| issue.code == LockIssueCode::ReleaseDigestMissing)
        );

        lock.release = None;
        let report = verify_lock(&manifest, &lock);
        assert!(report.is_valid());
        assert!(
            report
                .warnings()
                .any(|issue| issue.code == LockIssueCode::ReleaseMetadataMissing)
        );
    }

    #[test]
    fn draft_lock_is_valid_with_a_warning() {
        let manifest = manifest_with_dependency("sodium", "mods/sodium.jar");
        let mut external_only = artifact("sodium", "mods/sodium.jar", &sha(1));
        external_only.hashes = pack_core::ArtifactHashes {
            sha1: Some("a".repeat(40)),
            sha512: Some("b".repeat(128)),
            ..pack_core::ArtifactHashes::default()
        };
        let lock = LockBuilder::new(manifest.clone())
            .runtime(runtime())
            .stage(pack_core::LockStage::Draft)
            .artifact(external_only)
            .build()
            .expect("draft builds");

        let report = verify_lock(&manifest, &lock);
        assert!(
            report.is_valid(),
            "{:?}",
            report.errors().collect::<Vec<_>>()
        );
        assert!(
            report
                .warnings()
                .any(|issue| issue.code == LockIssueCode::DraftLock)
        );
        assert!(
            !report
                .errors()
                .any(|issue| issue.code == LockIssueCode::MissingHash)
        );
    }

    #[test]
    fn pack_identity_mismatch_is_reported() {
        let manifest = manifest_with_dependency("sodium", "mods/sodium.jar");
        let lock = build(manifest.clone());
        let mut other = manifest.clone();
        other.id = "com.example.other".parse().expect("id");
        other.version = Version::new(2, 0, 0);
        let report = verify_lock(&other, &lock);
        assert!(
            report
                .errors()
                .any(|issue| issue.code == LockIssueCode::PackIdMismatch)
        );
        assert!(
            report
                .errors()
                .any(|issue| issue.code == LockIssueCode::PackVersionMismatch)
        );
    }
}
