//! Reading and writing pack documents.
//!
//! Parsing is strict about meaning and permissive about unknown optional fields:
//! older documents are migrated first, then the typed model is built, then declared
//! capabilities are checked. Writing always produces the deterministic order the
//! digest expects, regardless of the order the caller kept in memory.
//!
//! There is no filesystem access here on purpose. Writing a manifest or lock is a
//! decision for the caller (it may be an editor buffer, a git object or a staging
//! file), and it must go through the shared atomic-write helper rather than a bare
//! `fs::write`. Both helpers only produce `String`s.

use crate::digest::LockDigest;
use crate::error::PackError;
use crate::migrations::{self, MigrationReport};
use crate::model::lock::PackLock;
use crate::model::manifest::PackManifest;
use crate::schema::{SupportedCapabilities, inspect_lock, inspect_manifest};

/// A manifest plus what had to be done to read it.
#[derive(Clone, Debug)]
pub struct ParsedManifest {
    /// The normalized manifest.
    pub manifest: PackManifest,
    /// Migration steps that ran before parsing.
    pub migrations: MigrationReport,
}

/// A lock plus what had to be done to read it.
#[derive(Clone, Debug)]
pub struct ParsedLock {
    /// The normalized lock.
    pub lock: PackLock,
    /// Migration steps that ran before parsing.
    pub migrations: MigrationReport,
}

/// Parses `pack.toml` with the capabilities this build supports.
pub fn parse_manifest(input: &str) -> Result<ParsedManifest, PackError> {
    parse_manifest_with(input, &SupportedCapabilities::current())
}

/// Parses `pack.toml`, gating declared features against `capabilities`.
pub fn parse_manifest_with(
    input: &str,
    capabilities: &SupportedCapabilities,
) -> Result<ParsedManifest, PackError> {
    let mut value: toml::Value = toml::from_str(input)?;
    let migrations = migrations::migrate_manifest(&mut value)?;
    inspect_manifest(&value, capabilities)?;
    let manifest: PackManifest = value.try_into()?;
    Ok(ParsedManifest {
        manifest,
        migrations,
    })
}

/// Parses `pack.lock.json` with the capabilities this build supports.
pub fn parse_lock(input: &str) -> Result<ParsedLock, PackError> {
    parse_lock_with(input, &SupportedCapabilities::current())
}

/// Parses `pack.lock.json`, gating declared features against `capabilities`.
pub fn parse_lock_with(
    input: &str,
    capabilities: &SupportedCapabilities,
) -> Result<ParsedLock, PackError> {
    let mut value: serde_json::Value = serde_json::from_str(input)?;
    let migrations = migrations::migrate_lock(&mut value)?;
    inspect_lock(&value, capabilities)?;
    let lock: PackLock = serde_json::from_value(value)?;
    Ok(ParsedLock { lock, migrations })
}

/// Serializes a manifest in canonical order.
///
/// Dependencies are sorted by id; everything else keeps the field order of the
/// model. The result ends with a newline so git diffs stay tidy.
pub fn serialize_manifest(manifest: &PackManifest) -> Result<String, PackError> {
    let mut canonical = manifest.clone();
    canonical
        .dependencies
        .sort_by(|left, right| left.id.cmp(&right.id));
    let mut text = toml::to_string_pretty(&canonical)?;
    if !text.ends_with('\n') {
        text.push('\n');
    }
    Ok(text)
}

/// Serializes a lock in canonical order.
///
/// Artifacts are sorted by id and every override set by path, which is exactly the
/// order the digest canonicalizes to. Indentation is two spaces to match the rest
/// of the repository.
pub fn serialize_lock(lock: &PackLock) -> Result<String, PackError> {
    let mut canonical = lock.clone();
    canonical
        .artifacts
        .sort_by(|left, right| left.id.cmp(&right.id));
    canonical
        .overrides
        .common
        .sort_by(|left, right| left.path.cmp(&right.path));
    canonical
        .overrides
        .client
        .sort_by(|left, right| left.path.cmp(&right.path));
    canonical
        .overrides
        .server
        .sort_by(|left, right| left.path.cmp(&right.path));
    let mut text = serde_json::to_string_pretty(&canonical)?;
    if !text.ends_with('\n') {
        text.push('\n');
    }
    Ok(text)
}

/// Attaches a freshly computed digest to the release block.
///
/// Returns the digest so the caller can log it or publish it next to the lock.
pub fn stamp_release_digest(lock: &mut PackLock) -> Result<LockDigest, PackError> {
    let digest = crate::digest::compute(lock)?;
    match lock.release.as_mut() {
        Some(release) => release.lock_digest = Some(digest.clone()),
        None => {
            return Err(PackError::InvalidLock {
                detail: "lock has no release block to stamp".to_owned(),
            });
        }
    }
    Ok(digest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::lock::{LockedPack, OverrideSet, ReleaseMetadata};
    use crate::model::runtime::{GameRef, LockedRuntime};
    use semver::Version;

    fn lock() -> PackLock {
        PackLock {
            schema_version: 1,
            stage: crate::model::stage::LockStage::Final,
            pack: LockedPack {
                id: "com.example.pack".parse().expect("id"),
                version: Version::new(1, 0, 0),
            },
            runtime: LockedRuntime {
                game: GameRef::minecraft("1.21.1"),
                loader: None,
                java: None,
            },
            artifacts: Vec::new(),
            overrides: OverrideSet::default(),
            release: Some(ReleaseMetadata::draft(
                Version::new(1, 0, 0),
                Default::default(),
            )),
        }
    }

    #[test]
    fn release_digest_can_be_stamped_and_verified() {
        let mut lock = lock();
        let digest = stamp_release_digest(&mut lock).expect("stamp");
        assert_eq!(
            lock.release.as_ref().expect("release").lock_digest,
            Some(digest.clone())
        );
        crate::digest::verify(&lock).expect("verify");
    }

    #[test]
    fn stamping_without_release_fails() {
        let mut lock = lock();
        lock.release = None;
        assert_eq!(
            stamp_release_digest(&mut lock)
                .expect_err("no release")
                .code(),
            "invalid_lock"
        );
    }

    #[test]
    fn serialized_lock_ends_with_a_newline() {
        let text = serialize_lock(&lock()).expect("serialize");
        assert!(text.ends_with('\n'));
        assert!(text.contains("\"schemaVersion\": 1"));
    }
}
