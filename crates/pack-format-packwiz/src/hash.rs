//! Mapping between packwiz hash-format strings and the lock hash set.
//!
//! Packwiz allows sha256, sha512, sha1, md5 and murmur2. The normalized lock only
//! stores sha256/sha1/sha512, so the first three map directly, md5/murmur2 are a
//! typed refusal, and a missing or malformed digest is rejected before it can
//! poison identity.
//!
//! Index hashes may use md5 too; we can verify those because `launcher-utils`
//! knows md5. Murmur2 has no maintained crate in the workspace, so an index hash
//! in murmur2 is not verified; the importer records a warning instead of
//! pretending it checked.

use std::io::Cursor;
use std::path::PathBuf;

use launcher_utils::{HashAlgorithm, hash_reader};
use pack_core::ArtifactHashes;
use pack_format_api::FormatError;

use crate::PackwizError;

/// One packwiz hash-format value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PackwizHash {
    /// SHA-256, the lock identity hash.
    Sha256,
    /// SHA-512, a draft verification hash.
    Sha512,
    /// SHA-1, a draft verification hash.
    Sha1,
    /// MD5, verifiable but not storable in the lock.
    Md5,
    /// Murmur2, numeric and not storable in the lock.
    Murmur2,
}

impl PackwizHash {
    /// Parses a `hash-format` value, case-insensitively.
    pub(crate) fn parse(value: &str) -> Result<Self, PackwizError> {
        match value.trim().to_ascii_lowercase().as_str() {
            "sha256" => Ok(Self::Sha256),
            "sha512" => Ok(Self::Sha512),
            "sha1" => Ok(Self::Sha1),
            "md5" => Ok(Self::Md5),
            "murmur2" => Ok(Self::Murmur2),
            other => Err(PackwizError::InvalidDocument {
                file: "hash-format".to_owned(),
                detail: format!("unknown hash-format `{other}`"),
            }),
        }
    }

    /// Wire name, used in errors and exported metadata.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Sha256 => "sha256",
            Self::Sha512 => "sha512",
            Self::Sha1 => "sha1",
            Self::Md5 => "md5",
            Self::Murmur2 => "murmur2",
        }
    }

    /// True when the lock can store this algorithm.
    pub(crate) const fn is_lock_hash(self) -> bool {
        matches!(self, Self::Sha256 | Self::Sha512 | Self::Sha1)
    }

    /// The shared hasher, when one exists.
    pub(crate) const fn shared_algorithm(self) -> Option<HashAlgorithm> {
        match self {
            Self::Sha256 => Some(HashAlgorithm::Sha256),
            Self::Sha512 => Some(HashAlgorithm::Sha512),
            Self::Sha1 => Some(HashAlgorithm::Sha1),
            Self::Md5 => Some(HashAlgorithm::Md5),
            Self::Murmur2 => None,
        }
    }

    /// Normalizes and validates a hex digest.
    pub(crate) fn digest(self, item: &str, value: &str) -> Result<String, PackwizError> {
        let Some(algorithm) = self.shared_algorithm() else {
            if value.trim().is_empty() {
                return Err(PackwizError::InvalidDocument {
                    file: item.to_owned(),
                    detail: "empty murmur2 hash".to_owned(),
                });
            }
            return Ok(value.trim().to_owned());
        };
        let lower = value.trim().to_ascii_lowercase();
        if lower.len() != algorithm.hex_len()
            || !lower
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(PackwizError::InvalidDocument {
                file: item.to_owned(),
                detail: format!("invalid {} digest", algorithm.as_str()),
            });
        }
        Ok(lower)
    }

    /// Stores the digest in the lock hash set.
    pub(crate) fn apply(
        self,
        item: &str,
        value: &str,
        hashes: &mut ArtifactHashes,
    ) -> Result<(), PackwizError> {
        let digest = self.digest(item, value)?;
        match self {
            Self::Sha256 => hashes.sha256 = Some(digest),
            Self::Sha512 => hashes.sha512 = Some(digest),
            Self::Sha1 => hashes.sha1 = Some(digest),
            Self::Md5 | Self::Murmur2 => {
                return Err(PackwizError::UnsupportedHashForLock {
                    item: item.to_owned(),
                    algorithm: self.as_str().to_owned(),
                });
            }
        }
        Ok(())
    }

    /// Computes the digest of `bytes`, or `None` when the algorithm is not
    /// computable in this build (murmur2).
    pub(crate) fn compute(self, bytes: &[u8]) -> Result<Option<String>, PackwizError> {
        let Some(algorithm) = self.shared_algorithm() else {
            return Ok(None);
        };
        let digest =
            hash_reader(algorithm, Cursor::new(bytes)).map_err(|source| PackwizError::Io {
                path: PathBuf::from(format!("<{}-hash>", algorithm.as_str())),
                source,
            })?;
        Ok(Some(digest.to_ascii_lowercase()))
    }

    /// Verifies `bytes` against `expected`, skipping algorithms this build cannot
    /// compute.
    pub(crate) fn verify(
        self,
        item: &str,
        expected: &str,
        bytes: &[u8],
    ) -> Result<(), PackwizError> {
        let Some(actual) = self.compute(bytes)? else {
            return Ok(());
        };
        let expected = self.digest(item, expected)?;
        if actual == expected {
            return Ok(());
        }
        Err(PackwizError::Format(FormatError::IntegrityMismatch {
            path: PathBuf::from(item),
            expected,
            actual,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha256(bytes: &[u8]) -> String {
        hash_reader(HashAlgorithm::Sha256, Cursor::new(bytes)).expect("hash")
    }

    #[test]
    fn every_declared_algorithm_parses() {
        for (text, expected) in [
            ("sha256", PackwizHash::Sha256),
            ("SHA512", PackwizHash::Sha512),
            ("sha1", PackwizHash::Sha1),
            ("md5", PackwizHash::Md5),
            ("murmur2", PackwizHash::Murmur2),
        ] {
            assert_eq!(PackwizHash::parse(text).expect(text), expected);
        }
        assert!(PackwizHash::parse("crc32").is_err());
    }

    #[test]
    fn sha256_maps_into_the_identity_slot() {
        let mut hashes = ArtifactHashes::default();
        let digest = sha256(b"hello");
        PackwizHash::Sha256
            .apply("mods/a.jar", &digest.to_ascii_uppercase(), &mut hashes)
            .expect("apply");
        assert_eq!(hashes.sha256.as_deref(), Some(digest.as_str()));
    }

    #[test]
    fn sha1_and_sha512_map_into_external_slots() {
        let mut hashes = ArtifactHashes::default();
        PackwizHash::Sha1
            .apply("x", &"a".repeat(40), &mut hashes)
            .expect("sha1");
        PackwizHash::Sha512
            .apply("x", &"b".repeat(128), &mut hashes)
            .expect("sha512");
        assert_eq!(hashes.sha1.as_deref(), Some("a".repeat(40).as_str()));
        assert_eq!(hashes.sha512.as_deref(), Some("b".repeat(128).as_str()));
    }

    #[test]
    fn md5_and_murmur2_are_typed_refusals() {
        for algorithm in [PackwizHash::Md5, PackwizHash::Murmur2] {
            let mut hashes = ArtifactHashes::default();
            let value = if algorithm == PackwizHash::Md5 {
                "c".repeat(32)
            } else {
                "123456".to_owned()
            };
            let error = algorithm
                .apply("mods/a.jar", &value, &mut hashes)
                .expect_err("unsupported");
            assert!(matches!(error, PackwizError::UnsupportedHashForLock { .. }));
        }
    }

    #[test]
    fn malformed_digests_are_rejected() {
        let error = PackwizHash::Sha256
            .apply("x", "not-hex", &mut ArtifactHashes::default())
            .expect_err("bad");
        assert!(matches!(error, PackwizError::InvalidDocument { .. }));
    }

    #[test]
    fn verify_accepts_matching_bytes_and_reports_mismatch() {
        PackwizHash::Sha256
            .verify("x", &sha256(b"hello"), b"hello")
            .expect("match");
        let error = PackwizHash::Sha256
            .verify("x", &sha256(b"hello"), b"other")
            .expect_err("mismatch");
        assert_eq!(FormatError::from(error).code(), "integrity_mismatch");
    }
}
