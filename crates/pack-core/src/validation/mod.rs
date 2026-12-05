//! Semantic validation of pack documents.
//!
//! Parsing checks the shape; this module checks the meaning: safe paths, required
//! hashes, plausible sizes, non-floating versions, consistent sides, unique ids and
//! targets, deterministic ordering and agreement between a manifest and its lock.
//! It never touches the filesystem and never fetches anything.

pub mod paths;

use std::collections::BTreeSet;

use crate::digest;
use crate::error::{FormatKind, PackError};
use crate::model::artifact::Artifact;
use crate::model::dependency::{Dependency, DependencyOrigin};
use crate::model::hashes::{
    MAX_ARTIFACT_SIZE, validate_hashes, validate_hashes_for_source, validate_optional_hashes,
};
use crate::model::ids::validate_channel_name;
use crate::model::lock::{OverrideEntry, PackLock};
use crate::model::manifest::PackManifest;
use crate::model::runtime::{GameRef, JavaRequirement, LoaderRef};
use crate::model::side::Side;
use crate::model::source::ArtifactSource;
use crate::model::stage::LockStage;
use crate::schema::{
    LOCK_SCHEMA_VERSION, MANIFEST_SCHEMA_VERSION, SUPPORTED_LOCK_VERSIONS,
    SUPPORTED_MANIFEST_VERSIONS,
};

use paths::{
    validate_commit, validate_direct_url, validate_git_repository, validate_relative_path,
    validate_url,
};

/// Tokens that mean "whatever is current" and therefore must never appear in a
/// lock.
const FLOATING_TOKENS: &[&str] = &[
    "latest",
    "latest-release",
    "latest-snapshot",
    "nightly",
    "head",
    "main",
    "master",
    "any",
    "*",
    "x",
];

fn validate_label(field: &'static str, value: &str, max_len: usize) -> Result<(), PackError> {
    if value.is_empty()
        || value.len() > max_len
        || value
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(PackError::InvalidId {
            field,
            value: value.to_owned(),
        });
    }
    Ok(())
}

fn has_control_characters(value: &str) -> bool {
    value
        .chars()
        .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
}

fn validate_optional_text(value: Option<&str>, max_len: usize) -> Result<(), PackError> {
    if let Some(value) = value
        && (value.len() > max_len || has_control_characters(value))
    {
        return Err(PackError::InvalidManifest {
            detail: "text field is too long or contains control characters".to_owned(),
        });
    }
    Ok(())
}

fn validate_exact_version(field: &'static str, value: &str) -> Result<(), PackError> {
    if value.is_empty()
        || value.len() > 64
        || value
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(PackError::InvalidId {
            field,
            value: value.to_owned(),
        });
    }
    if FLOATING_TOKENS
        .iter()
        .any(|token| value.eq_ignore_ascii_case(token))
    {
        return Err(PackError::FloatingVersion {
            field: field.to_owned(),
            value: value.to_owned(),
        });
    }
    Ok(())
}

fn validate_game(game: &GameRef) -> Result<(), PackError> {
    validate_label("game.id", &game.id, 64)?;
    validate_exact_version("game.version", &game.version)
}

fn validate_loader(loader: &LoaderRef) -> Result<(), PackError> {
    validate_exact_version("loader.version", &loader.version)
}

fn validate_java(java: JavaRequirement) -> Result<(), PackError> {
    let in_range = |major: u32| (8..=64).contains(&major);
    if !in_range(java.major) {
        return Err(PackError::InvalidManifest {
            detail: format!("java.major {} is outside 8..=64", java.major),
        });
    }
    if let Some(minimum) = java.minimum_major
        && !in_range(minimum)
    {
        return Err(PackError::InvalidManifest {
            detail: format!("java.minimum_major {minimum} is outside 8..=64"),
        });
    }
    Ok(())
}

fn validate_side(side: Side, item: &str) -> Result<(), PackError> {
    if let Side::Optional(matrix) = side
        && matrix.is_empty()
    {
        return Err(PackError::SideInconsistent {
            item: item.to_owned(),
            detail: "the environment matrix disables both client and server".to_owned(),
        });
    }
    Ok(())
}

fn validate_size(item: &str, size: u64, allow_zero: bool) -> Result<(), PackError> {
    let minimum_ok = if allow_zero { true } else { size > 0 };
    if !minimum_ok || size > MAX_ARTIFACT_SIZE {
        return Err(PackError::SizeOutOfRange {
            item: item.to_owned(),
            size,
            max: MAX_ARTIFACT_SIZE,
        });
    }
    Ok(())
}

/// Validates one artifact as part of a final lock.
pub fn validate_artifact(artifact: &Artifact) -> Result<(), PackError> {
    validate_artifact_with_stage(artifact, LockStage::Final)
}

/// Validates one artifact, applying the hash rule of `stage`.
///
/// A draft artifact may omit SHA-256 but must still carry a hash that can verify
/// the bytes (a present SHA-256 counts, and a mixed draft can already have identity
/// digests on some entries). The one exception is a provider-resolvable source
/// (Modrinth, CurseForge, Git, ArtifactStore): such an artifact may have no hash
/// and a zero size, because the provider resolves the file name, size and digests
/// later. A final lock still always requires SHA-256 and a real size.
pub fn validate_artifact_with_stage(
    artifact: &Artifact,
    stage: LockStage,
) -> Result<(), PackError> {
    let label = artifact.label();
    validate_relative_path(&artifact.target)?;
    validate_side(artifact.side, &label)?;
    let unresolved = stage.is_draft() && artifact.source.is_provider_resolvable();
    if !(unresolved && artifact.size == 0) {
        validate_size(&label, artifact.size, false)?;
    }
    validate_hashes_for_source(
        &label,
        &artifact.hashes,
        stage,
        artifact.source.is_provider_resolvable(),
    )?;

    match &artifact.source {
        ArtifactSource::Modrinth {
            project_id,
            version_id,
            file_id,
        } => {
            validate_label("artifact.source.project_id", project_id, 128)?;
            validate_label("artifact.source.version_id", version_id, 128)?;
            validate_label("artifact.source.file_id", file_id, 128)?;
        }
        ArtifactSource::CurseForge {
            project_id,
            file_id,
        } => {
            if *project_id == 0 || *file_id == 0 {
                return Err(PackError::InvalidId {
                    field: "artifact.source.file_id",
                    value: format!("{project_id}/{file_id}"),
                });
            }
        }
        ArtifactSource::Direct { url } => validate_direct_url("artifact.source.url", url)?,
        ArtifactSource::Git {
            repository,
            commit,
            path,
        } => {
            validate_git_repository(repository)?;
            validate_commit(commit)?;
            validate_relative_path(path)?;
        }
        ArtifactSource::ArtifactStore { store, object } => {
            validate_label("artifact.source.store", store, 64)?;
            validate_relative_path(object)?;
        }
        ArtifactSource::Embedded { path } => validate_relative_path(path)?,
    }

    if let Some(metadata) = &artifact.metadata {
        if let Some(url) = metadata.project_url.as_deref() {
            validate_url("artifact.metadata.project_url", url)?;
        }
        if let Some(version) = metadata.provider_version.as_deref()
            && FLOATING_TOKENS
                .iter()
                .any(|token| version.eq_ignore_ascii_case(token))
        {
            return Err(PackError::FloatingVersion {
                field: format!("artifact `{label}` provider version"),
                value: version.to_owned(),
            });
        }
    }
    Ok(())
}

/// Validates one dependency declaration.
pub fn validate_dependency(dependency: &Dependency) -> Result<(), PackError> {
    let label = format!("dependency `{}`", dependency.id);
    validate_side(dependency.side, &label)?;

    if dependency.target.is_empty() {
        if !dependency.is_incompatible() {
            return Err(PackError::InvalidManifest {
                detail: format!("{label} has an empty target"),
            });
        }
    } else {
        validate_relative_path(&dependency.target)?;
    }

    match &dependency.origin {
        DependencyOrigin::Provider { project_id, .. } => {
            validate_label("dependency.project_id", project_id, 128)?;
        }
        DependencyOrigin::Repository { path } => validate_relative_path(path)?,
        DependencyOrigin::Direct { url } => validate_url("dependency.url", url)?,
        DependencyOrigin::Git {
            repository,
            commit,
            path,
        } => {
            validate_git_repository(repository)?;
            if let Some(commit) = commit {
                validate_commit(commit)?;
            }
            validate_relative_path(path)?;
        }
        DependencyOrigin::ArtifactStore { store, object } => {
            validate_label("dependency.store", store, 64)?;
            validate_relative_path(object)?;
        }
        DependencyOrigin::Embedded { path } => validate_relative_path(path)?,
    }

    // an author-supplied size/hash pair is a promise about the eventual file; a
    // zero size is the "unknown" sentinel and is not a usable promise
    if let Some(size) = dependency.size {
        validate_size(&label, size, false)?;
    }
    validate_optional_hashes(&label, &dependency.hashes)?;
    Ok(())
}

/// Validates one override entry inside the named set.
pub fn validate_override_entry(entry: &OverrideEntry, set: &str) -> Result<(), PackError> {
    let label = format!("{set} {}", entry.label());
    validate_relative_path(&entry.path)?;
    validate_size(&label, entry.size, true)?;
    validate_hashes(&label, &entry.hashes)
}

fn check_unique_ids<'a>(
    ids: impl Iterator<Item = &'a str>,
    list: &'static str,
) -> Result<(), PackError> {
    let mut seen = BTreeSet::new();
    for id in ids {
        if !seen.insert(id) {
            return Err(PackError::DuplicateId {
                list,
                id: id.to_owned(),
            });
        }
    }
    Ok(())
}

fn check_unique_targets<'a>(
    targets: impl Iterator<Item = &'a str>,
    list: &'static str,
) -> Result<(), PackError> {
    let mut seen = BTreeSet::new();
    for target in targets {
        // windows and linux disagree about case, so `Mods/A.jar` and `mods/a.jar`
        // are a collision on one platform and a silent duplicate on the other
        if !seen.insert(target.to_ascii_lowercase()) {
            return Err(PackError::DuplicateTarget {
                list,
                target: target.to_owned(),
            });
        }
    }
    Ok(())
}

fn check_order<'a>(
    values: impl Iterator<Item = &'a str>,
    list: &'static str,
) -> Result<(), PackError> {
    let actual: Vec<_> = values.collect();
    let mut expected: Vec<_> = actual.clone();
    expected.sort_unstable();
    if actual != expected {
        return Err(PackError::NonDeterministicOrdering {
            list,
            expected: expected.into_iter().map(str::to_owned).collect(),
        });
    }
    Ok(())
}

fn validate_override_set(entries: &[OverrideEntry], set: &'static str) -> Result<(), PackError> {
    for entry in entries {
        validate_override_entry(entry, set)?;
    }
    check_unique_targets(entries.iter().map(|entry| entry.path.as_str()), set)?;
    check_order(entries.iter().map(|entry| entry.path.as_str()), set)
}

/// Validates a manifest on its own.
pub fn validate_manifest(manifest: &PackManifest) -> Result<(), PackError> {
    if manifest.schema_version != MANIFEST_SCHEMA_VERSION {
        return Err(PackError::UnsupportedFormatVersion {
            format: FormatKind::Manifest,
            found: manifest.schema_version,
            supported: SUPPORTED_MANIFEST_VERSIONS.to_vec(),
        });
    }

    if manifest.name.is_empty()
        || manifest.name.len() > 128
        || manifest.name.chars().any(char::is_control)
    {
        return Err(PackError::InvalidId {
            field: "pack.name",
            value: manifest.name.clone(),
        });
    }
    validate_optional_text(manifest.summary.as_deref(), 512)?;
    validate_optional_text(manifest.description.as_deref(), 64 * 1024)?;
    validate_optional_text(manifest.license.as_deref(), 128)?;
    for author in &manifest.authors {
        if author.is_empty() || author.len() > 256 || author.chars().any(char::is_control) {
            return Err(PackError::InvalidManifest {
                detail: "an author entry is empty, too long or contains control characters"
                    .to_owned(),
            });
        }
    }

    if let Some(url) = manifest.links.homepage.as_deref() {
        validate_url("links.homepage", url)?;
    }
    if let Some(url) = manifest.links.source.as_deref() {
        validate_url("links.source", url)?;
    }
    if let Some(url) = manifest.links.issues.as_deref() {
        validate_url("links.issues", url)?;
    }

    validate_game(&manifest.game)?;
    if let Some(loader) = &manifest.loader {
        validate_loader(loader)?;
    }
    if let Some(java) = manifest.java {
        validate_java(java)?;
    }

    for feature in &manifest.requires {
        validate_channel_name(feature).map_err(|_| PackError::InvalidId {
            field: "requires",
            value: feature.clone(),
        })?;
    }
    check_unique_ids(
        manifest.requires.iter().map(String::as_str),
        "manifest requires",
    )?;

    for (_section, root) in manifest.overrides.roots() {
        validate_relative_path(root)?;
    }
    check_unique_targets(
        manifest.overrides.roots().iter().map(|(_, root)| *root),
        "override layout",
    )?;

    if let Some(icon) = manifest.icon.as_deref() {
        validate_relative_path(icon)?;
    }
    for screenshot in &manifest.screenshots {
        validate_relative_path(screenshot)?;
    }

    for dependency in &manifest.dependencies {
        validate_dependency(dependency)?;
    }
    check_unique_ids(
        manifest
            .dependencies
            .iter()
            .map(|dependency| dependency.id.as_str()),
        "manifest dependencies",
    )?;
    check_unique_targets(
        manifest
            .dependencies
            .iter()
            .filter(|dependency| !dependency.target.is_empty())
            .map(|dependency| dependency.target.as_str()),
        "manifest dependencies",
    )?;
    Ok(())
}

fn validate_release(lock: &PackLock) -> Result<(), PackError> {
    let Some(release) = &lock.release else {
        return Ok(());
    };
    if release.version != lock.pack.version {
        return Err(PackError::InconsistentPack {
            detail: format!(
                "release version {} does not match lock version {}",
                release.version, lock.pack.version
            ),
        });
    }
    if let Some(tag) = release.git_tag.as_deref() {
        validate_label("release.git_tag", tag.trim_start_matches('v'), 128)?;
    }
    if let Some(digest) = release.lock_digest.as_ref() {
        digest::verify_against(lock, digest)?;
    }
    Ok(())
}

/// Validates a lock on its own, including its digest when present.
pub fn validate_lock(lock: &PackLock) -> Result<(), PackError> {
    if lock.schema_version != LOCK_SCHEMA_VERSION {
        return Err(PackError::UnsupportedFormatVersion {
            format: FormatKind::Lock,
            found: lock.schema_version,
            supported: SUPPORTED_LOCK_VERSIONS.to_vec(),
        });
    }

    validate_game(&lock.runtime.game)?;
    if let Some(loader) = &lock.runtime.loader {
        validate_loader(loader)?;
    }
    if let Some(java) = lock.runtime.java {
        validate_java(java)?;
    }

    for artifact in &lock.artifacts {
        validate_artifact_with_stage(artifact, lock.stage)?;
    }
    check_unique_ids(
        lock.artifacts.iter().map(|artifact| artifact.id.as_str()),
        "lock artifacts",
    )?;
    check_unique_targets(
        lock.artifacts
            .iter()
            .map(|artifact| artifact.target.as_str()),
        "lock artifacts",
    )?;
    check_order(
        lock.artifacts.iter().map(|artifact| artifact.id.as_str()),
        "lock artifacts",
    )?;

    validate_override_set(&lock.overrides.common, "overrides.common")?;
    validate_override_set(&lock.overrides.client, "overrides.client")?;
    validate_override_set(&lock.overrides.server, "overrides.server")?;

    validate_release(lock)
}

/// Validates that a manifest and its lock describe the same pack and runtime.
pub fn validate_pair(manifest: &PackManifest, lock: &PackLock) -> Result<(), PackError> {
    if manifest.id != lock.pack.id {
        return Err(PackError::InconsistentPack {
            detail: format!(
                "manifest id {} does not match lock id {}",
                manifest.id, lock.pack.id
            ),
        });
    }
    if manifest.version != lock.pack.version {
        return Err(PackError::InconsistentPack {
            detail: format!(
                "manifest version {} does not match lock version {}",
                manifest.version, lock.pack.version
            ),
        });
    }
    if manifest.game.id != lock.runtime.game.id
        || manifest.game.version != lock.runtime.game.version
    {
        return Err(PackError::InconsistentPack {
            detail: format!(
                "manifest targets {} {} but lock targets {} {}",
                manifest.game.id,
                manifest.game.version,
                lock.runtime.game.id,
                lock.runtime.game.version
            ),
        });
    }
    match (manifest.loader.as_ref(), lock.runtime.loader.as_ref()) {
        (None, None) => {}
        (Some(manifest_loader), Some(lock_loader)) => {
            if manifest_loader.loader_type != lock_loader.loader_type
                || manifest_loader.version != lock_loader.version
            {
                return Err(PackError::InconsistentPack {
                    detail: format!(
                        "manifest loader {} {} does not match lock loader {} {}",
                        manifest_loader.loader_type,
                        manifest_loader.version,
                        lock_loader.loader_type,
                        lock_loader.version
                    ),
                });
            }
        }
        _ => {
            return Err(PackError::InconsistentPack {
                detail: "one side declares a loader and the other does not".to_owned(),
            });
        }
    }
    if let (Some(required), Some(locked)) = (manifest.java, lock.runtime.java)
        && locked.major < required.floor()
    {
        return Err(PackError::InconsistentPack {
            detail: format!(
                "lock pins Java {} but the manifest needs at least {}",
                locked.major,
                required.floor()
            ),
        });
    }

    for dependency in manifest.required_dependencies() {
        if dependency.is_incompatible() {
            continue;
        }
        let Some(artifact) = lock.artifact(dependency.id.as_str()) else {
            return Err(PackError::InconsistentPack {
                detail: format!(
                    "required dependency `{}` is missing from the lock",
                    dependency.id
                ),
            });
        };
        let expected = dependency.kind.as_artifact_kind();
        if artifact.kind != expected {
            return Err(PackError::InconsistentPack {
                detail: format!(
                    "dependency `{}` is a {expected} but the lock has a {}",
                    dependency.id, artifact.kind
                ),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::artifact::{Artifact, ArtifactKind};
    use crate::model::hashes::ArtifactHashes;
    use crate::model::ids::ArtifactId;
    use crate::model::lock::{LockedPack, OverrideSet, ReleaseMetadata};
    use crate::model::manifest::{Distribution, Links, OverrideLayout};
    use crate::model::runtime::{LoaderType, LockedRuntime};
    use crate::model::source::ArtifactSource;
    use semver::Version;

    fn manifest() -> PackManifest {
        PackManifest {
            schema_version: 1,
            id: "com.example.pack".parse().expect("id"),
            name: "Example".to_owned(),
            version: Version::new(1, 0, 0),
            summary: Some("summary".to_owned()),
            description: None,
            authors: vec!["Author".to_owned()],
            license: Some("MIT".to_owned()),
            links: Links {
                homepage: Some("https://example.org".to_owned()),
                ..Links::default()
            },
            game: GameRef::minecraft("1.21.1"),
            loader: Some(LoaderRef::new(LoaderType::Fabric, "0.16.9")),
            java: Some(JavaRequirement::exact(21)),
            distribution: Distribution::default(),
            requires: Vec::new(),
            dependencies: Vec::new(),
            overrides: OverrideLayout::default(),
            icon: Some("icon.png".to_owned()),
            screenshots: vec!["screenshots/01.png".to_owned()],
        }
    }

    fn artifact(id: &str, target: &str) -> Artifact {
        Artifact {
            id: ArtifactId::new(id).expect("id"),
            kind: ArtifactKind::Mod,
            target: target.to_owned(),
            side: Side::Client,
            required: true,
            size: 1024,
            hashes: ArtifactHashes::from_sha256("a".repeat(64)),
            source: ArtifactSource::Embedded {
                path: "objects/a.jar".to_owned(),
            },
            metadata: None,
        }
    }

    fn lock(artifacts: Vec<Artifact>) -> PackLock {
        PackLock {
            schema_version: 1,
            stage: LockStage::Final,
            pack: LockedPack {
                id: "com.example.pack".parse().expect("id"),
                version: Version::new(1, 0, 0),
            },
            runtime: LockedRuntime {
                game: GameRef::minecraft("1.21.1"),
                loader: Some(LoaderRef::new(LoaderType::Fabric, "0.16.9")),
                java: Some(JavaRequirement::exact(21)),
            },
            artifacts,
            overrides: OverrideSet::default(),
            release: None,
        }
    }

    #[test]
    fn minimal_manifest_and_lock_pass() {
        validate_manifest(&manifest()).expect("manifest");
        validate_lock(&lock(vec![artifact("alpha", "mods/alpha.jar")])).expect("lock");
    }

    #[test]
    fn floating_runtime_versions_are_rejected() {
        let mut manifest = manifest();
        manifest.game.version = "latest".to_owned();
        let error = validate_manifest(&manifest).expect_err("floating");
        assert_eq!(error.code(), "floating_version");

        let mut locked = lock(Vec::new());
        locked.runtime.loader = Some(LoaderRef::new(LoaderType::Forge, "nightly"));
        assert_eq!(
            validate_lock(&locked).expect_err("floating").code(),
            "floating_version"
        );
    }

    #[test]
    fn unsafe_override_layout_is_rejected() {
        let mut manifest = manifest();
        manifest.overrides.client = "../escape".to_owned();
        assert_eq!(
            validate_manifest(&manifest).expect_err("path").code(),
            "unsafe_path"
        );
    }

    #[test]
    fn duplicate_targets_are_case_insensitive() {
        let locked = lock(vec![
            artifact("alpha", "mods/A.jar"),
            artifact("beta", "mods/a.jar"),
        ]);
        assert_eq!(
            validate_lock(&locked).expect_err("duplicate").code(),
            "duplicate_target"
        );
    }

    #[test]
    fn ordering_is_checked() {
        let locked = lock(vec![
            artifact("zeta", "mods/zeta.jar"),
            artifact("alpha", "mods/alpha.jar"),
        ]);
        let error = validate_lock(&locked).expect_err("order");
        assert_eq!(error.code(), "non_deterministic_ordering");
        assert!(
            error.to_string().contains("alpha"),
            "expected list should name the canonical order"
        );
    }

    #[test]
    fn missing_hash_is_reported_per_artifact() {
        let mut broken = artifact("alpha", "mods/alpha.jar");
        broken.hashes = ArtifactHashes::default();
        assert_eq!(
            validate_artifact(&broken).expect_err("hash").code(),
            "missing_hash"
        );
    }

    #[test]
    fn dependency_size_and_hashes_are_validated() {
        let mut manifest = manifest();
        manifest.dependencies.push(Dependency {
            id: "remote".parse().expect("id"),
            kind: crate::model::dependency::DependencyKind::Mod,
            origin: crate::model::dependency::DependencyOrigin::ArtifactStore {
                store: "cdn".to_owned(),
                object: "mods/remote.jar".to_owned(),
            },
            version: None,
            target: "mods/remote.jar".to_owned(),
            side: Side::Client,
            relation: crate::model::dependency::DependencyRelation::Required,
            size: Some(1024),
            hashes: ArtifactHashes {
                sha1: Some("a".repeat(40)),
                ..ArtifactHashes::default()
            },
        });
        validate_manifest(&manifest).expect("partial hashes are allowed on a dependency");

        manifest.dependencies[0].size = Some(0);
        assert_eq!(
            validate_manifest(&manifest)
                .expect_err("zero size is not a promise")
                .code(),
            "size_out_of_range"
        );

        manifest.dependencies[0].size = Some(1024);
        manifest.dependencies[0].hashes.sha1 = Some("not-hex".to_owned());
        assert_eq!(
            validate_manifest(&manifest).expect_err("bad sha1").code(),
            "invalid_hash"
        );
    }

    #[test]
    fn draft_lock_may_omit_sha256_but_final_may_not() {
        let mut draft = lock(vec![artifact("alpha", "mods/alpha.jar")]);
        draft.stage = LockStage::Draft;
        draft.artifacts[0].hashes = ArtifactHashes {
            sha1: Some("a".repeat(40)),
            sha512: Some("b".repeat(128)),
            ..ArtifactHashes::default()
        };
        validate_lock(&draft).expect("draft is valid");

        let mut final_lock = draft.clone();
        final_lock.stage = LockStage::Final;
        assert_eq!(
            validate_lock(&final_lock)
                .expect_err("final needs sha256")
                .code(),
            "missing_hash"
        );
    }

    #[test]
    fn draft_lock_without_external_hash_is_rejected() {
        let mut draft = lock(vec![artifact("alpha", "mods/alpha.jar")]);
        draft.stage = LockStage::Draft;
        draft.artifacts[0].hashes = ArtifactHashes::default();
        assert_eq!(
            validate_lock(&draft).expect_err("unverifiable").code(),
            "unverifiable_draft_hash"
        );
    }

    #[test]
    fn provider_resolvable_draft_may_be_completely_unresolved() {
        let mut draft = lock(vec![artifact("alpha", "mods/alpha.jar")]);
        draft.stage = LockStage::Draft;
        draft.artifacts[0].source = ArtifactSource::CurseForge {
            project_id: 123,
            file_id: 456,
        };
        draft.artifacts[0].size = 0;
        draft.artifacts[0].hashes = ArtifactHashes::default();
        validate_lock(&draft).expect("the provider resolves name, size and bytes later");

        let mut final_lock = draft.clone();
        final_lock.stage = LockStage::Final;
        final_lock.artifacts[0].size = 10;
        assert_eq!(
            validate_lock(&final_lock)
                .expect_err("final still needs sha256")
                .code(),
            "missing_hash"
        );

        let mut zero_size_final = draft;
        zero_size_final.stage = LockStage::Final;
        assert_eq!(
            validate_lock(&zero_size_final)
                .expect_err("final needs a real size")
                .code(),
            "size_out_of_range"
        );
    }

    #[test]
    fn direct_artifact_url_with_a_signed_query_is_rejected() {
        let mut artifact = artifact("alpha", "mods/alpha.jar");
        artifact.source = ArtifactSource::Direct {
            url: "https://example.org/a.jar?token=secret".to_owned(),
        };
        let error = validate_artifact(&artifact).expect_err("signed query");
        assert_eq!(error.code(), "invalid_url");
    }

    #[test]
    fn direct_and_embedded_drafts_still_need_a_hash() {
        for source in [
            ArtifactSource::Direct {
                url: "https://example.org/a.jar".to_owned(),
            },
            ArtifactSource::Embedded {
                path: "objects/a.jar".to_owned(),
            },
        ] {
            let mut draft = lock(vec![artifact("alpha", "mods/alpha.jar")]);
            draft.stage = LockStage::Draft;
            draft.artifacts[0].source = source;
            draft.artifacts[0].hashes = ArtifactHashes::default();
            assert_eq!(
                validate_lock(&draft).expect_err("needs a hash").code(),
                "unverifiable_draft_hash"
            );
        }
    }

    #[test]
    fn a_mixed_draft_accepts_an_embedded_entry_with_sha256_only() {
        let mut draft = lock(vec![
            artifact("alpha", "mods/alpha.jar"),
            artifact("beta", "mods/beta.jar"),
        ]);
        draft.stage = LockStage::Draft;
        // beta is already final, alpha still waits for its provider
        draft.artifacts[0].hashes = ArtifactHashes {
            sha1: Some("a".repeat(40)),
            ..ArtifactHashes::default()
        };
        draft.artifacts[1].source = ArtifactSource::Embedded {
            path: "objects/beta.jar".into(),
        };
        draft.artifacts[1].hashes = ArtifactHashes::from_sha256("c".repeat(64));
        validate_lock(&draft).expect("sha256 verifies the embedded entry on its own");
    }

    #[test]
    fn digest_must_match_when_present() {
        let mut locked = lock(vec![artifact("alpha", "mods/alpha.jar")]);
        let digest = crate::digest::compute(&locked).expect("digest");
        let mut release = ReleaseMetadata::draft(Version::new(1, 0, 0), Default::default());
        release.lock_digest = Some(digest);
        locked.release = Some(release);
        validate_lock(&locked).expect("valid");

        locked.artifacts[0].size += 1;
        assert_eq!(
            validate_lock(&locked).expect_err("tampered").code(),
            "digest_mismatch"
        );
    }

    #[test]
    fn pair_reports_runtime_and_dependency_mismatches() {
        let manifest = manifest();
        let locked = lock(vec![artifact("alpha", "mods/alpha.jar")]);
        validate_pair(&manifest, &locked).expect("pair");

        let mut wrong_game = locked.clone();
        wrong_game.runtime.game.version = "1.21.2".to_owned();
        assert_eq!(
            validate_pair(&manifest, &wrong_game)
                .expect_err("game")
                .code(),
            "inconsistent_pack"
        );

        let mut with_dependency = manifest.clone();
        with_dependency.dependencies.push(Dependency {
            id: "missing".parse().expect("id"),
            kind: crate::model::dependency::DependencyKind::Mod,
            origin: crate::model::dependency::DependencyOrigin::Provider {
                provider: crate::model::dependency::ContentProvider::Modrinth,
                project_id: "AANobbMI".to_owned(),
            },
            version: None,
            target: "mods/missing.jar".to_owned(),
            side: Side::Client,
            relation: crate::model::dependency::DependencyRelation::Required,
            size: None,
            hashes: ArtifactHashes::default(),
        });
        assert_eq!(
            validate_pair(&with_dependency, &locked)
                .expect_err("dep")
                .code(),
            "inconsistent_pack"
        );
    }

    #[test]
    fn empty_optional_side_is_rejected() {
        let mut broken = artifact("alpha", "mods/alpha.jar");
        broken.side = Side::Optional(Default::default());
        assert_eq!(
            validate_artifact(&broken).expect_err("side").code(),
            "side_inconsistent"
        );
    }
}
