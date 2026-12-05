//! Canonical digest of a lock.
//!
//! The digest exists so two launchers, or a launcher and a published release, can
//! agree that they are talking about exactly the same content. It is therefore
//! computed over a canonical form, not over the bytes of the file:
//!
//! - field order follows the model, and JSON object keys are sorted on the way out;
//! - no whitespace: the payload is serialized compactly;
//! - arrays that are sets are sorted: artifacts by id, override entries by path;
//! - the `release` block is excluded because it carries the digest itself;
//! - the lock `stage` is excluded too: it is workflow state, and an identical
//!   draft and final lock differ in their artifact hashes anyway.
//!
//! Reformatting a lock, adding an indentation level or reordering the artifacts by
//! hand therefore does not change the digest. Changing a hash, size, path, side or
//! source does.
//!
//! Key order is sorted here instead of being inherited from `serde_json::Value`:
//! the map type changes when some other crate in the dependency graph turns on
//! serde_json's `preserve_order` feature, and a digest that depends on unrelated
//! build flags would not be a digest.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::PackError;
use crate::model::artifact::Artifact;
use crate::model::lock::{LockedPack, OverrideEntry, PackLock};
use crate::model::runtime::LockedRuntime;

/// Prefix used when a digest is written as text.
pub const DIGEST_PREFIX: &str = "sha256:";

/// SHA-256 of the canonical lock content.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct LockDigest(String);

impl LockDigest {
    /// Wraps a 64 character lowercase hex string.
    pub fn new(hex: impl Into<String>) -> Result<Self, PackError> {
        let hex = hex.into();
        if hex.len() != 64 {
            return Err(PackError::InvalidHash {
                item: "lock digest".to_owned(),
                algorithm: "sha256",
                detail: "unexpected length",
            });
        }
        if !hex
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(PackError::InvalidHash {
                item: "lock digest".to_owned(),
                algorithm: "sha256",
                detail: "not lowercase hex",
            });
        }
        Ok(Self(hex))
    }

    /// Bare hex, without the algorithm prefix.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Text form written into documents: `sha256:<hex>`.
    pub fn prefixed(&self) -> String {
        format!("{DIGEST_PREFIX}{}", self.0)
    }
}

impl fmt::Display for LockDigest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(DIGEST_PREFIX)?;
        formatter.write_str(&self.0)
    }
}

impl FromStr for LockDigest {
    type Err = PackError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let hex = value.strip_prefix(DIGEST_PREFIX).unwrap_or(value);
        Self::new(hex)
    }
}

impl TryFrom<String> for LockDigest {
    type Error = PackError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<LockDigest> for String {
    fn from(value: LockDigest) -> Self {
        value.prefixed()
    }
}

/// Canonical payload shape. Field order here is the field order in the digest.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CanonicalLock<'a> {
    schema_version: u32,
    pack: &'a LockedPack,
    runtime: &'a LockedRuntime,
    artifacts: Vec<&'a Artifact>,
    overrides: CanonicalOverrides<'a>,
}

#[derive(Serialize)]
struct CanonicalOverrides<'a> {
    common: Vec<&'a OverrideEntry>,
    client: Vec<&'a OverrideEntry>,
    server: Vec<&'a OverrideEntry>,
}

fn sorted_entries(entries: &[OverrideEntry]) -> Vec<&OverrideEntry> {
    let mut sorted: Vec<_> = entries.iter().collect();
    sorted.sort_by(|left, right| left.path.cmp(&right.path));
    sorted
}

fn canonical_value(lock: &PackLock) -> Result<serde_json::Value, PackError> {
    let mut artifacts: Vec<_> = lock.artifacts.iter().collect();
    artifacts.sort_by(|left, right| left.id.cmp(&right.id));
    let payload = CanonicalLock {
        schema_version: lock.schema_version,
        pack: &lock.pack,
        runtime: &lock.runtime,
        artifacts,
        overrides: CanonicalOverrides {
            common: sorted_entries(&lock.overrides.common),
            client: sorted_entries(&lock.overrides.client),
            server: sorted_entries(&lock.overrides.server),
        },
    };
    Ok(sort_keys(serde_json::to_value(&payload)?))
}

/// Recursively orders object keys by name.
///
/// `serde_json::Value` is a `BTreeMap` only while the `preserve_order` feature is
/// off. Any dependency can turn that feature on for the whole graph, and then the
/// same document would digest differently. Sorting explicitly keeps the canonical
/// form stable across builds.
fn sort_keys(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut entries: Vec<_> = map.into_iter().collect();
            entries.sort_by(|(left, _), (right, _)| left.cmp(right));
            let mut sorted = serde_json::Map::new();
            for (key, value) in entries {
                sorted.insert(key, sort_keys(value));
            }
            serde_json::Value::Object(sorted)
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(sort_keys).collect())
        }
        other => other,
    }
}

/// Compact canonical JSON of the lock content, without the release block.
pub fn canonical_json(lock: &PackLock) -> Result<String, PackError> {
    Ok(serde_json::to_string(&canonical_value(lock)?)?)
}

/// Computes the digest of the lock content.
pub fn compute(lock: &PackLock) -> Result<LockDigest, PackError> {
    let bytes = canonical_json(lock)?;
    let hash = Sha256::digest(bytes.as_bytes());
    LockDigest::new(hex::encode(hash))
}

/// Verifies a lock against the digest stored in its own release block.
pub fn verify(lock: &PackLock) -> Result<(), PackError> {
    let expected = lock
        .release
        .as_ref()
        .and_then(|release| release.lock_digest.clone())
        .ok_or_else(|| PackError::InvalidLock {
            detail: "lock has no release.lockDigest to verify against".to_owned(),
        })?;
    verify_against(lock, &expected)
}

/// Verifies a lock against a digest obtained elsewhere, for example from a release
/// manifest or a trusted channel pointer.
pub fn verify_against(lock: &PackLock, expected: &LockDigest) -> Result<(), PackError> {
    let actual = compute(lock)?;
    if actual != *expected {
        return Err(PackError::DigestMismatch {
            expected: expected.to_string(),
            actual: actual.to_string(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::artifact::ArtifactKind;
    use crate::model::hashes::ArtifactHashes;
    use crate::model::ids::{ArtifactId, PackId};
    use crate::model::lock::{OverrideSet, ReleaseMetadata};
    use crate::model::runtime::GameRef;
    use crate::model::side::Side;
    use crate::model::source::ArtifactSource;
    use semver::Version;

    fn artifact(id: &str, target: &str, size: u64) -> Artifact {
        Artifact {
            id: ArtifactId::new(id).expect("id"),
            kind: ArtifactKind::Mod,
            target: target.to_owned(),
            side: Side::Both,
            required: true,
            size,
            hashes: ArtifactHashes::from_sha256("a".repeat(64)),
            source: ArtifactSource::Embedded { path: "x".into() },
            metadata: None,
        }
    }

    fn lock() -> PackLock {
        PackLock {
            schema_version: 1,
            stage: crate::model::stage::LockStage::Final,
            pack: LockedPack {
                id: PackId::new("com.example.pack").expect("id"),
                version: Version::new(1, 2, 0),
            },
            runtime: LockedRuntime {
                game: GameRef::minecraft("1.21.1"),
                loader: None,
                java: None,
            },
            artifacts: vec![
                artifact("zeta", "mods/zeta.jar", 2),
                artifact("alpha", "mods/alpha.jar", 1),
            ],
            overrides: OverrideSet {
                common: vec![OverrideEntry {
                    path: "config/b.json".into(),
                    size: 4,
                    hashes: ArtifactHashes::from_sha256("b".repeat(64)),
                }],
                client: Vec::new(),
                server: Vec::new(),
            },
            release: None,
        }
    }

    #[test]
    fn digest_is_stable_across_order_and_whitespace() {
        let first = lock();
        let digest = compute(&first).expect("digest");

        let mut reordered = first.clone();
        reordered.artifacts.reverse();
        assert_eq!(compute(&reordered).expect("digest"), digest);

        let text = canonical_json(&reordered).expect("json");
        let reparsed: PackLock = serde_json::from_str(&text).expect("parse");
        assert_eq!(compute(&reparsed).expect("digest"), digest);
    }

    #[test]
    fn digest_ignores_override_order() {
        let mut first = lock();
        let second_entry = OverrideEntry {
            path: "config/a.json".into(),
            size: 1,
            hashes: ArtifactHashes::from_sha256("c".repeat(64)),
        };
        first.overrides.common.push(second_entry);
        let digest = compute(&first).expect("digest");

        first.overrides.common.reverse();
        assert_eq!(compute(&first).expect("digest"), digest);
    }

    #[test]
    fn digest_changes_when_content_changes() {
        let base = compute(&lock()).expect("digest");
        let mut changed = lock();
        changed.artifacts[0].size += 1;
        assert_ne!(compute(&changed).expect("digest"), base);
    }

    #[test]
    fn release_block_is_outside_the_digest() {
        let mut with_release = lock();
        with_release.release = Some(ReleaseMetadata::draft(
            Version::new(1, 2, 0),
            Default::default(),
        ));
        assert_eq!(
            compute(&with_release).expect("digest"),
            compute(&lock()).expect("digest")
        );
    }

    #[test]
    fn verify_uses_the_stored_digest() {
        let mut with_release = lock();
        let digest = compute(&with_release).expect("digest");
        if let Some(release) = with_release.release.as_mut() {
            release.lock_digest = Some(digest);
        } else {
            let mut release = ReleaseMetadata::draft(Version::new(1, 2, 0), Default::default());
            release.lock_digest = Some(digest);
            with_release.release = Some(release);
        }
        verify(&with_release).expect("verified");

        // mutating content after signing must be detected
        with_release.artifacts[0].size += 1;
        let error = verify(&with_release).expect_err("mismatch");
        assert_eq!(error.code(), "digest_mismatch");
    }

    #[test]
    fn canonical_json_sorts_object_keys() {
        // explicit sorting must not depend on serde_json's map implementation: a
        // dependency enabling `preserve_order` flips it to insertion order
        let text = canonical_json(&lock()).expect("json");
        let schema = text.find("\"schemaVersion\"").expect("schemaVersion");
        let artifacts = text.find("\"artifacts\"").expect("artifacts");
        let pack = text.find("\"pack\"").expect("pack");
        assert!(artifacts < pack && pack < schema, "{text}");
        // and nested objects are sorted too: the tagged source would put `type`
        // first if the ordering came from the serializer
        let source = text.find("\"source\"").expect("source");
        let path = text[source..].find("\"path\"").expect("path");
        let kind = text[source..].find("\"type\"").expect("type");
        assert!(path < kind, "{text}");
    }

    #[test]
    fn digest_text_form_is_prefixed() {
        let digest = compute(&lock()).expect("digest");
        assert_eq!(digest.to_string(), format!("sha256:{}", digest.as_str()));
        let parsed: LockDigest = digest.to_string().parse().expect("parse");
        assert_eq!(parsed, digest);
        assert_eq!(
            format!("{digest}").parse::<LockDigest>().expect("bare"),
            digest
        );
    }
}
