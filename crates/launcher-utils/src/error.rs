//! Typed errors shared by every helper in this crate.
//!
//! The point is context: an I/O failure without the path it happened on is
//! almost useless in a launcher log. Every variant that can carry a location
//! does, and the path/hash/archive variants carry a small reason enum instead
//! of a free-form string so callers can match on the actual problem.

use std::io;
use std::path::PathBuf;

use thiserror::Error;

/// Convenient result alias for this crate.
pub type Result<T> = std::result::Result<T, UtilsError>;

/// Something went wrong in a shared primitive.
#[derive(Debug, Error)]
pub enum UtilsError {
    /// An I/O operation failed. `path` is where it happened.
    #[error("i/o error at {path}: {source}")]
    Io {
        /// Location of the failing operation.
        path: PathBuf,
        /// Underlying operating-system error.
        #[source]
        source: io::Error,
    },

    /// A path was rejected by the safety checks.
    #[error("invalid path `{path}`: {reason}")]
    Path {
        /// The offending path, rendered lossily so it is always printable.
        path: String,
        /// Why it was rejected.
        #[source]
        reason: PathError,
    },

    /// A content hash string was malformed.
    #[error("invalid content hash `{value}`: {reason}")]
    Hash {
        /// The offending value as supplied by the caller.
        value: String,
        /// Why it was rejected.
        #[source]
        reason: HashError,
    },

    /// JSON (de)serialization failed.
    #[error("json error at {path}: {source}")]
    Json {
        /// File being read or written.
        path: PathBuf,
        /// Parser or serializer error.
        #[source]
        source: serde_json::Error,
    },

    /// A cross-process file lock could not be taken or released.
    #[error("lock error at {path}: {source}")]
    Lock {
        /// Lock file path.
        path: PathBuf,
        /// Underlying operating-system error.
        #[source]
        source: io::Error,
    },

    /// An archive entry was rejected by the bomb/traversal guards.
    #[error("archive rejected: {reason}")]
    Archive {
        /// Why the archive entry was rejected.
        #[source]
        reason: ArchiveError,
    },

    /// The operating system did not give us a directory for this purpose.
    #[error("the operating system did not provide a {kind} directory")]
    MissingOsDir {
        /// Which directory we asked for (data, config, cache, ...).
        kind: &'static str,
    },

    /// A blocking task failed while joining its async wrapper.
    #[error("background task failed: {0}")]
    Join(String),

    /// Retrying did not produce a success within the configured budget.
    #[error("retry exhausted after {attempts} attempts: {last}")]
    RetryExhausted {
        /// How many attempts were made.
        attempts: u32,
        /// Rendered final error. Kept as text so the error type stays object-safe.
        last: String,
    },

    /// A number did not fit the requested range.
    #[error("value out of range: {0}")]
    OutOfRange(String),
}

impl UtilsError {
    /// Build an [`UtilsError::Io`] with the path attached.
    pub fn io(path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }

    /// Build a path rejection from anything path-like.
    pub fn path(path: impl std::fmt::Display, reason: PathError) -> Self {
        Self::Path {
            path: path.to_string(),
            reason,
        }
    }

    /// Build a hash rejection.
    pub fn hash(value: impl Into<String>, reason: HashError) -> Self {
        Self::Hash {
            value: value.into(),
            reason,
        }
    }
}

/// Reasons a relative path is not safe to join onto a storage root.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PathError {
    /// The path was empty, or a separator produced an empty component.
    #[error("empty path component")]
    EmptyComponent,

    /// The path was absolute or rooted (`/x`, `\\server\share`, `C:\x`).
    #[error("absolute paths are not allowed")]
    Absolute,

    /// A `..` component was present.
    #[error("parent traversal (`..`) is not allowed")]
    ParentTraversal,

    /// A Windows drive prefix (`C:`) or UNC prefix was present.
    #[error("drive or UNC prefixes are not allowed")]
    Prefix,

    /// An alternate data stream separator (`:`) was present.
    #[error("alternate data stream (`:`) is not allowed")]
    AlternateDataStream,

    /// A NUL byte was present.
    #[error("NUL bytes are not allowed")]
    NulByte,

    /// A control character was present.
    #[error("control characters are not allowed")]
    ControlCharacter,

    /// A character Windows cannot store in a file name was present.
    #[error("character `{0}` is not allowed in a file name")]
    InvalidCharacter(char),

    /// A reserved DOS device name was used (`CON`, `NUL`, `COM1`, ...).
    #[error("`{0}` is a reserved device name")]
    ReservedName(String),

    /// The name ended in a dot or a space.
    #[error("names may not end in a dot or a space")]
    TrailingDotOrSpace,

    /// A single component exceeded 255 bytes.
    #[error("path component is longer than 255 bytes")]
    ComponentTooLong,

    /// The path was not valid UTF-8.
    #[error("path is not valid UTF-8")]
    NonUnicode,

    /// The joined path did not stay under the requested root.
    #[error("path escapes the storage root")]
    EscapesRoot,
}

/// Reasons a content hash string was rejected.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum HashError {
    /// The hex digest had the wrong length for the algorithm.
    #[error("wrong digest length for {algorithm}: expected {expected} hex chars, got {actual}")]
    BadLength {
        /// Algorithm the digest was checked against.
        algorithm: &'static str,
        /// Expected number of hex characters.
        expected: usize,
        /// Actual number of characters.
        actual: usize,
    },

    /// A non-hex character was present.
    #[error("digest contains non-hex characters")]
    NonHex,

    /// The algorithm name was not recognized.
    #[error("unknown hash algorithm `{0}`")]
    UnknownAlgorithm(String),

    /// Neither `algorithm:hex` nor a bare digest was supplied.
    #[error("expected `algorithm:hex` or a bare hex digest")]
    Empty,
}

/// Reasons an archive entry was rejected.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum ArchiveError {
    /// More entries than the configured ceiling.
    #[error("archive has more than {max} entries")]
    TooManyEntries {
        /// Configured maximum.
        max: usize,
    },

    /// The cumulative uncompressed size would exceed the ceiling.
    #[error("uncompressed size would exceed {limit} bytes (requested {requested})")]
    UncompressedTooLarge {
        /// Configured maximum in bytes.
        limit: u64,
        /// Running total after adding this entry.
        requested: u64,
    },

    /// The entry expands more than the allowed ratio.
    #[error("compression ratio {ratio:.1}:1 exceeds the limit of {limit:.1}:1")]
    CompressionRatioTooHigh {
        /// Actual expansion ratio.
        ratio: f64,
        /// Configured maximum ratio.
        limit: f64,
    },

    /// The entry name is longer than the ceiling.
    #[error("entry name is {len} bytes, over the {max} byte limit")]
    NameTooLong {
        /// Actual length.
        len: usize,
        /// Configured maximum.
        max: usize,
    },

    /// The entry nests deeper than the ceiling.
    #[error("entry depth {depth} exceeds the limit of {max}")]
    DepthTooDeep {
        /// Actual depth.
        depth: usize,
        /// Configured maximum.
        max: usize,
    },

    /// The same normalized path appears twice.
    #[error("duplicate archive entry `{name}` (first seen as `{first}`)")]
    DuplicateEntry {
        /// The repeated path.
        name: String,
        /// The spelling used the first time.
        first: String,
    },

    /// Two entries differ only by case.
    #[error("case collision between `{first}` and `{second}`")]
    CaseCollision {
        /// First spelling seen.
        first: String,
        /// Colliding spelling.
        second: String,
    },

    /// Two entries are canonically equivalent Unicode (NFC and NFD spellings of
    /// the same name) and would land on the same file on a normalizing filesystem.
    #[error("Unicode normalization collision between `{first}` and `{second}`")]
    UnicodeCollision {
        /// First spelling seen.
        first: String,
        /// Colliding spelling.
        second: String,
    },
}
