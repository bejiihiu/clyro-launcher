//! Content hashing with a typed algorithm plus a validated digest wrapper.
//!
//! SHA-256 is the launcher's internal identity; SHA-1, SHA-512 and MD5 exist
//! only because external metadata still speaks them. The wrapper keeps the
//! algorithm and the lowercase hex digest together so they cannot drift apart.
//!
//! Hashing is streamed with a fixed buffer, so a 4 GiB jar never lands in RAM.

use std::fmt;
use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::Path;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::{HashError, Result, UtilsError};

/// Hash algorithms the launcher understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HashAlgorithm {
    /// SHA-1, still used by Mojang metadata and some maven repositories.
    Sha1,
    /// SHA-256, the internal content identity.
    Sha256,
    /// SHA-512, accepted from external metadata.
    Sha512,
    /// MD5, legacy compatibility only.
    Md5,
}

impl HashAlgorithm {
    /// Every supported algorithm, handy for tests and UI pickers.
    pub const ALL: [Self; 4] = [Self::Sha1, Self::Sha256, Self::Sha512, Self::Md5];

    /// Lowercase wire name (`sha256`, ...).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sha1 => "sha1",
            Self::Sha256 => "sha256",
            Self::Sha512 => "sha512",
            Self::Md5 => "md5",
        }
    }

    /// Number of hex characters in a digest of this algorithm.
    pub const fn hex_len(self) -> usize {
        match self {
            Self::Sha1 => 40,
            Self::Sha256 => 64,
            Self::Sha512 => 128,
            Self::Md5 => 32,
        }
    }

    /// Guess the algorithm from a bare digest length.
    ///
    /// The four supported lengths are distinct, so this is unambiguous.
    pub const fn from_hex_len(len: usize) -> Option<Self> {
        match len {
            40 => Some(Self::Sha1),
            64 => Some(Self::Sha256),
            128 => Some(Self::Sha512),
            32 => Some(Self::Md5),
            _ => None,
        }
    }
}

impl fmt::Display for HashAlgorithm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for HashAlgorithm {
    type Err = HashError;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        let lowered = value.trim().to_ascii_lowercase();
        match lowered.as_str() {
            "sha1" | "sha-1" => Ok(Self::Sha1),
            "sha256" | "sha-256" => Ok(Self::Sha256),
            "sha512" | "sha-512" => Ok(Self::Sha512),
            "md5" => Ok(Self::Md5),
            other => Err(HashError::UnknownAlgorithm(other.to_owned())),
        }
    }
}

/// An algorithm paired with a lowercase hex digest.
///
/// The fields are public to match the cross-crate contract, but construct it
/// through [`ContentHash::new`] or [`ContentHash::parse`] when the value comes
/// from outside. `verify_*` helpers call [`ContentHash::validate`] first, so a
/// malformed digest can never accidentally compare equal to something.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ContentHash {
    /// Digest algorithm.
    pub algorithm: HashAlgorithm,
    /// Lowercase hex digest.
    pub hex: String,
}

impl ContentHash {
    /// Build a hash from an algorithm and a hex digest, normalizing case.
    pub fn new(algorithm: HashAlgorithm, hex: impl AsRef<str>) -> Result<Self> {
        let hex = hex.as_ref().trim().to_ascii_lowercase();
        validate_digest(algorithm, &hex)?;
        Ok(Self { algorithm, hex })
    }

    /// Parse `algorithm:hex` or a bare digest.
    pub fn parse(value: &str) -> Result<Self> {
        let value = value.trim();
        if value.is_empty() {
            return Err(UtilsError::hash(value, HashError::Empty));
        }
        if let Some((algorithm, digest)) = value.split_once(':') {
            let algorithm = algorithm
                .parse::<HashAlgorithm>()
                .map_err(|reason| UtilsError::hash(value, reason))?;
            return Self::new(algorithm, digest);
        }
        let algorithm = HashAlgorithm::from_hex_len(value.len())
            .ok_or_else(|| UtilsError::hash(value, HashError::NonHex))?;
        Self::new(algorithm, value)
    }

    /// Check that the digest length and alphabet match the algorithm.
    pub fn validate(&self) -> Result<()> {
        validate_digest(self.algorithm, &self.hex)
    }

    /// Digest as lowercase hex without the algorithm prefix.
    pub fn as_hex(&self) -> &str {
        &self.hex
    }

    /// `algorithm:hex`, the canonical display form.
    pub fn to_prefixed_string(&self) -> String {
        format!("{}:{}", self.algorithm, self.hex)
    }
}

fn validate_digest(algorithm: HashAlgorithm, hex: &str) -> Result<()> {
    if hex.len() != algorithm.hex_len() {
        return Err(UtilsError::hash(
            hex,
            HashError::BadLength {
                algorithm: algorithm.as_str(),
                expected: algorithm.hex_len(),
                actual: hex.len(),
            },
        ));
    }
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(UtilsError::hash(hex, HashError::NonHex));
    }
    // decode once so the compiler can't optimize away the alphabet check
    if hex::decode(hex).is_err() {
        return Err(UtilsError::hash(hex, HashError::NonHex));
    }
    Ok(())
}

impl fmt::Display for ContentHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.algorithm, self.hex)
    }
}

impl FromStr for ContentHash {
    type Err = UtilsError;

    fn from_str(value: &str) -> Result<Self> {
        Self::parse(value)
    }
}

impl Serialize for ContentHash {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("ContentHash", 2)?;
        state.serialize_field("algorithm", &self.algorithm)?;
        state.serialize_field("hex", &self.hex)?;
        state.end()
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ContentHashRepr {
    Text(String),
    Fields {
        algorithm: HashAlgorithm,
        hex: String,
    },
}

impl<'de> Deserialize<'de> for ContentHash {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let repr = ContentHashRepr::deserialize(deserializer)?;
        match repr {
            ContentHashRepr::Text(text) => Self::parse(&text).map_err(serde::de::Error::custom),
            ContentHashRepr::Fields { algorithm, hex } => {
                Self::new(algorithm, hex).map_err(serde::de::Error::custom)
            }
        }
    }
}

/// Hash everything a reader yields, returning lowercase hex.
///
/// This is the streaming primitive behind [`hash_file`]; it never buffers more
/// than 64 KiB.
pub fn hash_reader<R: Read>(algorithm: HashAlgorithm, reader: R) -> io::Result<String> {
    stream_digest(algorithm, reader)
}

/// Hash a file on disk.
pub fn hash_file(algorithm: HashAlgorithm, path: impl AsRef<Path>) -> Result<String> {
    let path = path.as_ref();
    let file = File::open(path).map_err(|e| UtilsError::io(path, e))?;
    let reader = BufReader::new(file);
    hash_reader(algorithm, reader).map_err(|e| UtilsError::io(path, e))
}

/// Check a file against an expected hash.
///
/// Returns `Ok(false)` on a plain mismatch and only errors on I/O or a
/// malformed expectation.
pub fn verify_file(path: impl AsRef<Path>, expected: &ContentHash) -> Result<bool> {
    expected.validate()?;
    let actual = hash_file(expected.algorithm, path)?;
    Ok(constant_time_eq_hex(&expected.hex, &actual))
}

/// Compare two byte slices without an early exit on the first difference.
///
/// This is "constant-time-ish": it hides the position of the first mismatch but
/// still leaks the length, which is fine for non-secret file hashes.
pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right) {
        diff |= a ^ b;
    }
    diff == 0
}

/// Compare two hex digests, ignoring ASCII case.
pub fn constant_time_eq_hex(left: &str, right: &str) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.bytes().zip(right.bytes()) {
        diff |= a.to_ascii_lowercase() ^ b.to_ascii_lowercase();
    }
    diff == 0
}

macro_rules! stream_with {
    ($krate:ident, $hasher:ty, $reader:expr) => {{
        // each RustCrypto crate re-exports Digest, so this works even if the
        // crates ever stop sharing one digest version
        use $krate::Digest as _;
        let mut hasher = <$hasher>::new();
        let mut reader = $reader;
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let read = reader.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        Ok(hex::encode(hasher.finalize()))
    }};
}

fn stream_digest<R: Read>(algorithm: HashAlgorithm, reader: R) -> io::Result<String> {
    match algorithm {
        HashAlgorithm::Sha1 => stream_with!(sha1, sha1::Sha1, reader),
        HashAlgorithm::Sha256 => stream_with!(sha2, sha2::Sha256, reader),
        HashAlgorithm::Sha512 => stream_with!(sha2, sha2::Sha512, reader),
        HashAlgorithm::Md5 => stream_with!(md5, md5::Md5, reader),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const SHA1_EMPTY: &str = "da39a3ee5e6b4b0d3255bfef95601890afd80709";
    const SHA1_ABC: &str = "a9993e364706816aba3e25717850c26c9cd0d89d";
    const SHA256_EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    const SHA256_ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    const SHA512_ABC: &str = "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a\
        2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f";
    const MD5_EMPTY: &str = "d41d8cd98f00b204e9800998ecf8427e";
    const MD5_ABC: &str = "900150983cd24fb0d6963f7d28e17f72";

    fn hash_str(algorithm: HashAlgorithm, value: &str) -> String {
        hash_reader(algorithm, Cursor::new(value.as_bytes())).unwrap()
    }

    #[test]
    fn known_answers_for_every_algorithm() {
        assert_eq!(hash_str(HashAlgorithm::Sha1, ""), SHA1_EMPTY);
        assert_eq!(hash_str(HashAlgorithm::Sha1, "abc"), SHA1_ABC);
        assert_eq!(hash_str(HashAlgorithm::Sha256, ""), SHA256_EMPTY);
        assert_eq!(hash_str(HashAlgorithm::Sha256, "abc"), SHA256_ABC);
        assert_eq!(hash_str(HashAlgorithm::Sha512, "abc"), SHA512_ABC);
        assert_eq!(hash_str(HashAlgorithm::Md5, ""), MD5_EMPTY);
        assert_eq!(hash_str(HashAlgorithm::Md5, "abc"), MD5_ABC);
    }

    #[test]
    fn algorithm_lengths_round_trip() {
        for algorithm in HashAlgorithm::ALL {
            assert_eq!(
                HashAlgorithm::from_hex_len(algorithm.hex_len()),
                Some(algorithm)
            );
            assert_eq!(
                algorithm.as_str().parse::<HashAlgorithm>().unwrap(),
                algorithm
            );
            assert_eq!(format!("{algorithm}"), algorithm.as_str());
        }
    }

    #[test]
    fn parse_accepts_prefixed_and_bare_and_normalizes_case() {
        let prefixed =
            ContentHash::parse(&format!("SHA256:{}", SHA256_ABC.to_uppercase())).unwrap();
        assert_eq!(prefixed.algorithm, HashAlgorithm::Sha256);
        assert_eq!(prefixed.hex, SHA256_ABC);
        assert_eq!(prefixed.to_string(), format!("sha256:{SHA256_ABC}"));

        let bare = ContentHash::parse(MD5_ABC).unwrap();
        assert_eq!(bare.algorithm, HashAlgorithm::Md5);
        assert_eq!(bare.hex, MD5_ABC);
    }

    #[test]
    fn parse_rejects_bad_input() {
        assert!(ContentHash::parse("").is_err());
        assert!(ContentHash::parse("sha256:xyz").is_err());
        assert!(ContentHash::parse("sha999:abcdef").is_err());
        assert!(ContentHash::parse("1234").is_err());
        assert!(ContentHash::new(HashAlgorithm::Sha1, "abc").is_err());
        // uppercase parses fine
        assert!(ContentHash::new(HashAlgorithm::Sha1, SHA1_ABC.to_uppercase()).is_ok());
    }

    #[test]
    fn serde_accepts_both_shapes() {
        let structured: ContentHash =
            serde_json::from_str(&format!(r#"{{"algorithm":"sha256","hex":"{SHA256_ABC}"}}"#))
                .unwrap();
        assert_eq!(structured.algorithm, HashAlgorithm::Sha256);

        let text: ContentHash = serde_json::from_str(&format!(r#""sha1:{SHA1_ABC}""#)).unwrap();
        assert_eq!(text.algorithm, HashAlgorithm::Sha1);

        let round = serde_json::to_string(&structured).unwrap();
        let back: ContentHash = serde_json::from_str(&round).unwrap();
        assert_eq!(back, structured);
    }

    #[test]
    fn serde_rejects_invalid_digest() {
        let bad = serde_json::from_str::<ContentHash>(r#"{"algorithm":"sha256","hex":"00"}"#);
        assert!(bad.is_err());
    }

    #[test]
    fn verify_file_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("payload.bin");
        fs_err_write(&path, b"abc");
        let expected = ContentHash::new(HashAlgorithm::Sha256, SHA256_ABC).unwrap();
        assert!(verify_file(&path, &expected).unwrap());
        fs_err_write(&path, b"abd");
        assert!(!verify_file(&path, &expected).unwrap());
    }

    fn fs_err_write(path: &Path, bytes: &[u8]) {
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn constant_time_comparison() {
        assert!(constant_time_eq(b"hello", b"hello"));
        assert!(!constant_time_eq(b"hello", b"hellp"));
        assert!(!constant_time_eq(b"hello", b"hell"));
        assert!(constant_time_eq_hex(SHA1_ABC, &SHA1_ABC.to_uppercase()));
        assert!(!constant_time_eq_hex(SHA1_ABC, SHA256_ABC));
    }
}
