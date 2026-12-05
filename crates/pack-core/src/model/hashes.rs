//! Content hashes attached to lock entries.
//!
//! SHA-256 is the identity hash: an artifact is registered only when its SHA-256
//! matches. SHA-1 and SHA-512 are kept because providers publish them and they make
//! cross-checks cheap, but they never replace SHA-256.

use serde::{Deserialize, Serialize};

use crate::error::PackError;
use crate::model::stage::LockStage;

/// Upper bound for a single artifact. Minecraft jars and mods are far below this;
/// the limit exists to catch corrupt size fields before we reserve disk space.
pub const MAX_ARTIFACT_SIZE: u64 = 8 * 1024 * 1024 * 1024;

/// Hash set of one lock entry.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactHashes {
    /// Primary identity hash, lowercase hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Compatibility hash, lowercase hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha1: Option<String>,
    /// Compatibility hash, lowercase hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha512: Option<String>,
}

impl ArtifactHashes {
    /// Builds a hash set from a validated SHA-256 hex string.
    pub fn from_sha256(sha256: impl Into<String>) -> Self {
        Self {
            sha256: Some(sha256.into()),
            ..Self::default()
        }
    }

    /// The primary hash, if present.
    pub fn sha256(&self) -> Option<&str> {
        self.sha256.as_deref()
    }

    /// True when no hash was recorded at all.
    pub fn is_empty(&self) -> bool {
        self.sha256.is_none() && self.sha1.is_none() && self.sha512.is_none()
    }
}

fn hex_length(algorithm: &str) -> Option<usize> {
    match algorithm {
        "sha1" => Some(40),
        "sha256" => Some(64),
        "sha512" => Some(128),
        _ => None,
    }
}

/// Checks one hex hash against the length its algorithm requires.
pub fn validate_hash(item: &str, algorithm: &'static str, value: &str) -> Result<(), PackError> {
    let Some(expected_len) = hex_length(algorithm) else {
        return Err(PackError::InvalidHash {
            item: item.to_owned(),
            algorithm,
            detail: "unsupported hash algorithm",
        });
    };
    if value.len() != expected_len {
        return Err(PackError::InvalidHash {
            item: item.to_owned(),
            algorithm,
            detail: "unexpected length",
        });
    }
    if !value
        .bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(PackError::InvalidHash {
            item: item.to_owned(),
            algorithm,
            detail: "not lowercase hex",
        });
    }
    Ok(())
}

/// Validates a whole hash set: SHA-256 is mandatory, the rest are checked when set.
pub fn validate_hashes(item: &str, hashes: &ArtifactHashes) -> Result<(), PackError> {
    let Some(sha256) = hashes.sha256() else {
        return Err(PackError::MissingHash {
            item: item.to_owned(),
            algorithm: "sha256",
        });
    };
    validate_hash(item, "sha256", sha256)?;
    if let Some(sha1) = hashes.sha1.as_deref() {
        validate_hash(item, "sha1", sha1)?;
    }
    if let Some(sha512) = hashes.sha512.as_deref() {
        validate_hash(item, "sha512", sha512)?;
    }
    Ok(())
}

/// Validates every hash that is present, without requiring SHA-256.
///
/// Dependency declarations may carry a partial hash set: a remote artifact-store
/// object can be pinned by SHA-1 alone until the download computes its identity
/// digest. Empty sets are valid here; the caller decides whether at least one
/// digest is required.
pub fn validate_optional_hashes(item: &str, hashes: &ArtifactHashes) -> Result<(), PackError> {
    if let Some(sha256) = hashes.sha256.as_deref() {
        validate_hash(item, "sha256", sha256)?;
    }
    if let Some(sha1) = hashes.sha1.as_deref() {
        validate_hash(item, "sha1", sha1)?;
    }
    if let Some(sha512) = hashes.sha512.as_deref() {
        validate_hash(item, "sha512", sha512)?;
    }
    Ok(())
}

/// Validates a hash set according to the lock stage.
///
/// A final lock is exactly [`validate_hashes`]. A draft lock may omit SHA-256,
/// because that digest only exists after the download, but it must still carry at
/// least one hash that can verify the bytes. SHA-256 itself counts: a draft is a
/// whole-lock stage, so a mixed draft can already have final identity digests on
/// some entries while others wait for their download. Without any hash there is
/// nothing to check the download against, so the draft is rejected instead of
/// quietly becoming unverifiable.
///
/// This strict form is for entries that are not resolved by a provider. See
/// [`validate_hashes_for_source`] for the provider-aware rule.
pub fn validate_hashes_for_stage(
    item: &str,
    hashes: &ArtifactHashes,
    stage: LockStage,
) -> Result<(), PackError> {
    validate_hashes_for_source(item, hashes, stage, false)
}

/// Validates a hash set for `stage`, allowing a provider to resolve it later.
///
/// `provider_resolvable` is true for id-based sources (Modrinth, CurseForge, Git,
/// ArtifactStore): the provider will return the real bytes, so a draft may carry
/// no hash at all. A direct URL still needs a hash, and an embedded file already
/// has bytes, so both keep the strict rule.
pub fn validate_hashes_for_source(
    item: &str,
    hashes: &ArtifactHashes,
    stage: LockStage,
    provider_resolvable: bool,
) -> Result<(), PackError> {
    match stage {
        LockStage::Final => validate_hashes(item, hashes),
        LockStage::Draft => {
            if hashes.is_empty() {
                return if provider_resolvable {
                    Ok(())
                } else {
                    Err(PackError::UnverifiableDraftHash {
                        item: item.to_owned(),
                    })
                };
            }
            // at least one digest is present, so the eventual download is
            // verifiable; check whatever the entry carries
            validate_optional_hashes(item, hashes)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA256: &str = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";

    #[test]
    fn accepts_well_formed_hashes() {
        let hashes = ArtifactHashes {
            sha256: Some(SHA256.to_owned()),
            sha1: Some("a".repeat(40)),
            sha512: Some("b".repeat(128)),
        };
        validate_hashes("artifact", &hashes).expect("valid");
    }

    #[test]
    fn sha256_is_required() {
        let error = validate_hashes("artifact", &ArtifactHashes::default()).expect_err("missing");
        assert_eq!(error.code(), "missing_hash");
    }

    #[test]
    fn rejects_short_uppercase_and_non_hex() {
        let uppercase = "A".repeat(64);
        let non_hex = "g".repeat(64);
        for value in ["abc", uppercase.as_str(), non_hex.as_str()] {
            let error = validate_hash("artifact", "sha256", value).expect_err("invalid");
            assert_eq!(error.code(), "invalid_hash");
        }
    }

    #[test]
    fn draft_accepts_external_hashes_without_sha256() {
        let hashes = ArtifactHashes {
            sha1: Some("a".repeat(40)),
            sha512: Some("b".repeat(128)),
            ..ArtifactHashes::default()
        };
        validate_hashes_for_stage("draft", &hashes, LockStage::Draft).expect("draft");
        assert_eq!(
            validate_hashes_for_stage("final", &hashes, LockStage::Final)
                .expect_err("final needs sha256")
                .code(),
            "missing_hash"
        );
    }

    #[test]
    fn draft_accepts_any_hash_and_rejects_none() {
        // sha256 alone is a perfectly good verification hash; a mixed draft can
        // already have identity digests on some entries
        let sha256_only = ArtifactHashes::from_sha256(SHA256);
        validate_hashes_for_stage("draft", &sha256_only, LockStage::Draft)
            .expect("sha256 verifies the download on its own");

        // no digest at all is still unverifiable
        let error =
            validate_hashes_for_stage("draft", &ArtifactHashes::default(), LockStage::Draft)
                .expect_err("nothing to verify the download against");
        assert_eq!(error.code(), "unverifiable_draft_hash");

        let sha1_only = ArtifactHashes {
            sha1: Some("a".repeat(40)),
            ..ArtifactHashes::default()
        };
        validate_hashes_for_stage("draft", &sha1_only, LockStage::Draft).expect("sha1 is enough");
    }

    #[test]
    fn provider_resolvable_draft_may_have_no_hash_at_all() {
        validate_hashes_for_source("draft", &ArtifactHashes::default(), LockStage::Draft, true)
            .expect("provider resolves the bytes");
        let error =
            validate_hashes_for_source("final", &ArtifactHashes::default(), LockStage::Final, true)
                .expect_err("final still needs sha256");
        assert_eq!(error.code(), "missing_hash");
        assert_eq!(
            validate_hashes_for_source(
                "draft",
                &ArtifactHashes::default(),
                LockStage::Draft,
                false
            )
            .expect_err("direct needs a hash")
            .code(),
            "unverifiable_draft_hash"
        );
    }

    #[test]
    fn provider_resolvable_draft_still_validates_present_hashes() {
        let hashes = ArtifactHashes {
            sha1: Some("not-hex".to_owned()),
            ..ArtifactHashes::default()
        };
        assert_eq!(
            validate_hashes_for_source("draft", &hashes, LockStage::Draft, true)
                .expect_err("bad sha1")
                .code(),
            "invalid_hash"
        );
    }
}
