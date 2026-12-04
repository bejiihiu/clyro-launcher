//! Ed25519 release signatures.
//!
//! A release signature is not about the mods being safe; it says "this exact
//! release payload was published by the owner of this key". Two details make
//! that claim usable:
//!
//! - **Canonical digest.** Payloads are never signed directly. Both signing and
//!   verification run the payload through [`release_digest`], a SHA-256 over a
//!   fixed domain string, the payload length and the payload. That keeps the
//!   signed message short, stable and impossible to confuse with a signature
//!   made for another protocol.
//! - **Key identity.** [`ReleaseSignature`] carries the key id and the signer's
//!   public key, but a [`TrustStore`] only accepts a key id it already knows,
//!   and refuses the signature when the embedded key is not byte-for-byte the
//!   trusted one. A key id alone cannot authorize a foreign key.
//!
//! Verification uses `verify_strict`, which rejects the malleable/weak-key edge
//! cases plain verification tolerates. Malformed hex and wrong lengths are
//! typed errors with the field name; nothing in this module panics on untrusted
//! input.

use std::collections::BTreeMap;
use std::fmt;

use ed25519_dalek::Signature as DalekSignature;
use ed25519_dalek::Signer as _;
use ed25519_dalek::SigningKey as DalekSigningKey;
use ed25519_dalek::VerifyingKey as DalekVerifyingKey;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Domain separation string mixed into every release digest.
pub const SIGNATURE_DOMAIN: &[u8] = b"clyro-launcher/release-signature/v1";

/// Longest key id we accept, in bytes.
pub const KEY_ID_MAX_LEN: usize = 128;

const PUBLIC_KEY_LEN: usize = 32;
const SIGNATURE_LEN: usize = 64;

/// Canonical digest of a release payload.
///
/// The length prefix keeps `("ab", "c")` and `("a", "bc")` distinct even if the
/// domain string were ever shared with another format.
pub fn release_digest(payload: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(SIGNATURE_DOMAIN);
    hasher.update((payload.len() as u64).to_le_bytes());
    hasher.update(payload);
    hasher.finalize().into()
}

/// Lowercase hex form of [`release_digest`], what the lockfile and the trust
/// report carry around.
pub fn release_digest_hex(payload: &[u8]) -> String {
    hex::encode(release_digest(payload))
}

/// A typed signature failure.
#[derive(Debug, Error)]
pub enum SignatureError {
    /// The key id was empty.
    #[error("key id is empty")]
    EmptyKeyId,

    /// The key id is absurdly long.
    #[error("key id `{key_id}` is longer than {max} bytes")]
    KeyIdTooLong {
        /// Offending id.
        key_id: String,
        /// Configured maximum.
        max: usize,
    },

    /// A hex field did not decode.
    #[error("field `{field}` is not valid hex: {source}")]
    MalformedHex {
        /// Which field (`public_key`, `signature`, ...).
        field: &'static str,
        /// Hex crate failure.
        #[source]
        source: hex::FromHexError,
    },

    /// A fixed-size key or signature had the wrong number of bytes.
    #[error("field `{field}` is {len} bytes, expected {expected}")]
    WrongLength {
        /// Which field.
        field: &'static str,
        /// Actual byte length.
        len: usize,
        /// Required byte length.
        expected: usize,
    },

    /// The public key bytes are not a valid compressed Edwards point.
    #[error("public key is not a valid ed25519 point")]
    InvalidPublicKey,

    /// No trusted key carries that id.
    #[error("no trusted key with id `{key_id}`")]
    UnknownKey {
        /// Id the signature claims.
        key_id: String,
    },

    /// The signature's embedded key differs from the trusted key for that id.
    #[error("signature `{key_id}` embeds a public key that does not match the trusted key")]
    PublicKeyMismatch {
        /// Id the signature claims.
        key_id: String,
    },

    /// Strict verification rejected the signature.
    #[error("signature does not match the payload")]
    Mismatch,
}

/// An Ed25519 signing key.
///
/// `Debug` is redacted on purpose: a secret seed must never reach a log line.
#[derive(Clone)]
pub struct SigningKey {
    inner: DalekSigningKey,
}

impl fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SigningKey(<redacted>)")
    }
}

impl SigningKey {
    /// Build from a 32-byte seed. Any 32 bytes are a valid seed.
    pub fn from_seed(seed: &[u8; 32]) -> Self {
        Self {
            inner: DalekSigningKey::from_bytes(seed),
        }
    }

    /// Build from a hex-encoded 32-byte seed.
    pub fn from_hex(seed: &str) -> Result<Self, SignatureError> {
        let bytes = decode_array::<PUBLIC_KEY_LEN>(seed, "seed")?;
        Ok(Self::from_seed(&bytes))
    }

    /// The matching public key.
    pub fn verifying_key(&self) -> VerifyingKey {
        VerifyingKey {
            inner: self.inner.verifying_key(),
        }
    }

    /// Raw 32-byte public key.
    pub fn public_key_bytes(&self) -> [u8; 32] {
        self.inner.verifying_key().to_bytes()
    }

    /// Sign the canonical digest of `payload`.
    pub fn sign_bytes(&self, payload: &[u8]) -> [u8; SIGNATURE_LEN] {
        self.sign_digest(&release_digest(payload))
    }

    /// Sign an already computed digest (use [`release_digest`]).
    pub fn sign_digest(&self, digest: &[u8; 32]) -> [u8; SIGNATURE_LEN] {
        self.inner.sign(digest).to_bytes()
    }

    /// Produce a complete [`ReleaseSignature`] for a payload.
    pub fn sign_release(
        &self,
        key_id: impl Into<String>,
        payload: &[u8],
        created_at: i64,
    ) -> ReleaseSignature {
        ReleaseSignature::new(
            key_id,
            self.public_key_bytes(),
            self.sign_bytes(payload),
            created_at,
        )
    }
}

/// A verifying key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyingKey {
    inner: DalekVerifyingKey,
}

impl VerifyingKey {
    /// Build from 32 compressed Edwards-y bytes.
    pub fn from_bytes(bytes: &[u8; 32]) -> Result<Self, SignatureError> {
        let inner =
            DalekVerifyingKey::from_bytes(bytes).map_err(|_| SignatureError::InvalidPublicKey)?;
        Ok(Self { inner })
    }

    /// Build from a hex-encoded 32-byte key.
    pub fn from_hex(value: &str) -> Result<Self, SignatureError> {
        let bytes = decode_array::<PUBLIC_KEY_LEN>(value, "public_key")?;
        Self::from_bytes(&bytes)
    }

    /// Raw 32-byte key.
    pub fn to_bytes(&self) -> [u8; 32] {
        self.inner.to_bytes()
    }

    /// Lowercase hex form, for logs and trust-store files.
    pub fn to_hex(&self) -> String {
        hex::encode(self.to_bytes())
    }

    /// Strictly verify a signature over an already computed digest.
    ///
    /// This is the `verify_strict` path from ed25519-dalek: non-canonical
    /// signatures and small-order keys are rejected.
    pub fn verify_digest(
        &self,
        digest: &[u8; 32],
        signature: &[u8; SIGNATURE_LEN],
    ) -> Result<(), SignatureError> {
        let signature = DalekSignature::from_bytes(signature);
        self.inner
            .verify_strict(digest, &signature)
            .map_err(|_| SignatureError::Mismatch)
    }

    /// Strictly verify a signature over a payload (hashes first).
    pub fn verify_bytes(
        &self,
        payload: &[u8],
        signature: &[u8; SIGNATURE_LEN],
    ) -> Result<(), SignatureError> {
        self.verify_digest(&release_digest(payload), signature)
    }
}

/// A detached release signature.
///
/// `public_key` and `signature` are lowercase hex so the structure can live in
/// release metadata without a binary encoding. `created_at` is unix seconds and
/// is informational: the trust store, not the timestamp, decides trust.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseSignature {
    /// Id of the signing key, as published by the pack owner.
    pub key_id: String,
    /// Signer's 32-byte public key, hex encoded.
    pub public_key: String,
    /// 64-byte Ed25519 signature over the canonical digest, hex encoded.
    pub signature: String,
    /// Unix timestamp (seconds) the signature was created.
    pub created_at: i64,
}

impl ReleaseSignature {
    /// Build from raw bytes, hex-encoding both fields.
    pub fn new(
        key_id: impl Into<String>,
        public_key: [u8; PUBLIC_KEY_LEN],
        signature: [u8; SIGNATURE_LEN],
        created_at: i64,
    ) -> Self {
        Self {
            key_id: key_id.into(),
            public_key: hex::encode(public_key),
            signature: hex::encode(signature),
            created_at,
        }
    }

    /// Decode and length-check the embedded public key.
    pub fn public_key_bytes(&self) -> Result<[u8; PUBLIC_KEY_LEN], SignatureError> {
        decode_array::<PUBLIC_KEY_LEN>(&self.public_key, "public_key")
    }

    /// Decode and length-check the signature bytes.
    pub fn signature_bytes(&self) -> Result<[u8; SIGNATURE_LEN], SignatureError> {
        decode_array::<SIGNATURE_LEN>(&self.signature, "signature")
    }
}

/// Key ids mapped to the public keys the launcher trusts.
///
/// Empty by default. An empty store trusts nothing, which is the only safe
/// default: a pack owner must be added deliberately.
#[derive(Debug, Default, Clone)]
pub struct TrustStore {
    keys: BTreeMap<String, VerifyingKey>,
}

impl TrustStore {
    /// Empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add or replace a trusted key.
    pub fn insert(
        &mut self,
        key_id: impl Into<String>,
        key: VerifyingKey,
    ) -> Result<(), SignatureError> {
        let key_id = key_id.into();
        validate_key_id(&key_id)?;
        self.keys.insert(key_id, key);
        Ok(())
    }

    /// Add a trusted key from its hex encoding.
    pub fn insert_hex(
        &mut self,
        key_id: impl Into<String>,
        public_key_hex: &str,
    ) -> Result<(), SignatureError> {
        let key = VerifyingKey::from_hex(public_key_hex)?;
        self.insert(key_id, key)
    }

    /// Remove a key, returning it if it was present.
    pub fn remove(&mut self, key_id: &str) -> Option<VerifyingKey> {
        self.keys.remove(key_id)
    }

    /// Look up a key without verifying anything.
    pub fn get(&self, key_id: &str) -> Option<&VerifyingKey> {
        self.keys.get(key_id)
    }

    /// Ids currently trusted, sorted.
    pub fn key_ids(&self) -> impl Iterator<Item = &str> {
        self.keys.keys().map(String::as_str)
    }

    /// Number of trusted keys.
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    /// Whether the store trusts nothing.
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Full strict check: known id, matching embedded key, valid signature.
    ///
    /// Returns the key id that verified so callers can record provenance.
    pub fn verify_strict<'a>(
        &self,
        signature: &'a ReleaseSignature,
        digest: &[u8; 32],
    ) -> Result<&'a str, SignatureError> {
        validate_key_id(&signature.key_id)?;
        let trusted =
            self.keys
                .get(&signature.key_id)
                .ok_or_else(|| SignatureError::UnknownKey {
                    key_id: signature.key_id.clone(),
                })?;

        let embedded = signature.public_key_bytes()?;
        if embedded != trusted.to_bytes() {
            return Err(SignatureError::PublicKeyMismatch {
                key_id: signature.key_id.clone(),
            });
        }

        let bytes = signature.signature_bytes()?;
        trusted.verify_digest(digest, &bytes)?;
        Ok(&signature.key_id)
    }

    /// Same check as [`TrustStore::verify_strict`], named for its input.
    pub fn verify_digest<'a>(
        &self,
        signature: &'a ReleaseSignature,
        digest: &[u8; 32],
    ) -> Result<&'a str, SignatureError> {
        self.verify_strict(signature, digest)
    }

    /// Verify a signature over a payload (hashes first, then strict check).
    pub fn verify_bytes<'a>(
        &self,
        signature: &'a ReleaseSignature,
        payload: &[u8],
    ) -> Result<&'a str, SignatureError> {
        self.verify_strict(signature, &release_digest(payload))
    }
}

fn validate_key_id(key_id: &str) -> Result<(), SignatureError> {
    if key_id.trim().is_empty() {
        return Err(SignatureError::EmptyKeyId);
    }
    if key_id.len() > KEY_ID_MAX_LEN {
        return Err(SignatureError::KeyIdTooLong {
            key_id: key_id.to_owned(),
            max: KEY_ID_MAX_LEN,
        });
    }
    Ok(())
}

fn decode_array<const N: usize>(
    value: &str,
    field: &'static str,
) -> Result<[u8; N], SignatureError> {
    let bytes = hex::decode(value.trim())
        .map_err(|source| SignatureError::MalformedHex { field, source })?;
    let len = bytes.len();
    bytes.try_into().map_err(|_| SignatureError::WrongLength {
        field,
        len,
        expected: N,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_seed(&[seed; 32])
    }

    fn store_with(id: &str, key: &SigningKey) -> TrustStore {
        let mut store = TrustStore::new();
        store.insert(id, key.verifying_key()).unwrap();
        store
    }

    #[test]
    fn digest_is_domain_separated_and_stable() {
        let digest = release_digest(b"release");
        assert_eq!(digest, release_digest(b"release"));
        assert_ne!(digest, release_digest(b"releasf"));
        assert_ne!(digest, release_digest(b"release "));
        assert_eq!(release_digest_hex(b"release").len(), 64);
    }

    #[test]
    fn sign_and_verify_roundtrip() {
        let signing = key(7);
        let store = store_with("release-2026", &signing);
        let payload = b"lock digest bytes";
        let signature = signing.sign_release("release-2026", payload, 1_700_000_000);

        assert_eq!(
            store.verify_bytes(&signature, payload).unwrap(),
            "release-2026"
        );
        assert_eq!(
            store
                .verify_digest(&signature, &release_digest(payload))
                .unwrap(),
            "release-2026"
        );
        assert_eq!(
            store
                .verify_strict(&signature, &release_digest(payload))
                .unwrap(),
            "release-2026"
        );
    }

    #[test]
    fn tampered_payload_fails() {
        let signing = key(7);
        let store = store_with("release", &signing);
        let signature = signing.sign_release("release", b"original", 0);
        assert!(matches!(
            store.verify_bytes(&signature, b"tampered"),
            Err(SignatureError::Mismatch)
        ));
    }

    #[test]
    fn tampered_signature_fails() {
        let signing = key(7);
        let store = store_with("release", &signing);
        let mut signature = signing.sign_release("release", b"payload", 0);
        let mut bytes = signature.signature_bytes().unwrap();
        bytes[0] ^= 0xFF;
        signature.signature = hex::encode(bytes);
        assert!(matches!(
            store.verify_bytes(&signature, b"payload"),
            Err(SignatureError::Mismatch)
        ));
    }

    #[test]
    fn unknown_key_is_rejected() {
        let signing = key(7);
        let store = store_with("known", &signing);
        let signature = signing.sign_release("other", b"payload", 0);
        assert!(matches!(
            store.verify_bytes(&signature, b"payload"),
            Err(SignatureError::UnknownKey { .. })
        ));
    }

    #[test]
    fn key_substitution_is_rejected() {
        let trusted = key(7);
        let attacker = key(9);
        let store = store_with("release", &trusted);
        // attacker claims the trusted id but signs with their own key
        let signature = attacker.sign_release("release", b"payload", 0);
        assert!(matches!(
            store.verify_bytes(&signature, b"payload"),
            Err(SignatureError::PublicKeyMismatch { .. })
        ));
    }

    #[test]
    fn malformed_and_mislength_fields_are_typed() {
        let signing = key(7);
        let store = store_with("release", &signing);

        let mut bad_hex = signing.sign_release("release", b"payload", 0);
        bad_hex.signature = "zz".to_owned();
        assert!(matches!(
            store.verify_bytes(&bad_hex, b"payload"),
            Err(SignatureError::MalformedHex {
                field: "signature",
                ..
            })
        ));

        let mut short = signing.sign_release("release", b"payload", 0);
        short.signature = "00".to_owned();
        assert!(matches!(
            store.verify_bytes(&short, b"payload"),
            Err(SignatureError::WrongLength {
                field: "signature",
                len: 1,
                expected: 64
            })
        ));
    }

    #[test]
    fn invalid_public_key_material_is_rejected() {
        // wrong length
        assert!(matches!(
            VerifyingKey::from_hex("00"),
            Err(SignatureError::WrongLength {
                field: "public_key",
                len: 1,
                expected: 32
            })
        ));
        // not hex at all
        assert!(matches!(
            VerifyingKey::from_hex(&"zz".repeat(32)),
            Err(SignatureError::MalformedHex {
                field: "public_key",
                ..
            })
        ));
    }

    #[test]
    fn empty_key_ids_are_rejected() {
        let mut store = TrustStore::new();
        let error = store.insert("   ", key(7).verifying_key()).unwrap_err();
        assert!(matches!(error, SignatureError::EmptyKeyId));
        assert!(store.is_empty());
    }

    #[test]
    fn signature_survives_json_roundtrip() {
        let signing = key(7);
        let store = store_with("release", &signing);
        let signature = signing.sign_release("release", b"payload", 42);

        let json = serde_json::to_string(&signature).unwrap();
        let parsed: ReleaseSignature = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, signature);
        store.verify_bytes(&parsed, b"payload").unwrap();
    }

    #[test]
    fn signing_key_debug_is_redacted() {
        let rendered = format!("{:?}", key(7));
        assert_eq!(rendered, "SigningKey(<redacted>)");
        assert!(!rendered.contains("07"));
    }
}
