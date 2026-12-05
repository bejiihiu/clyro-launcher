//! Pack security.
//!
//! Every pack that enters the launcher comes from the network, Git or a random
//! ZIP on disk, so this crate treats all of it as hostile until proven
//! otherwise. Four jobs, one shared error type:
//!
//! - [`archive`] — inspect a ZIP before touching disk (entry count, total and
//!   per-file size, compression ratio, depth, names, duplicates, case
//!   collisions, symlinks, encryption, special files) and then extract it into
//!   a staging directory with atomic per-file writes. Path rules are delegated
//!   to `launcher-utils`, which owns the lexical and canonicalization gates.
//! - [`trust`] — decide whether a download URL is a source we trust. Hosts are
//!   compared after WHATWG normalization (lowercase, IDN to punycode), userinfo
//!   is rejected, plain HTTP survives only for loopback when the policy opts in
//!   and every unknown host or blocked source produces a typed outcome instead of
//!   a silent pass.
//! - [`signature`] — Ed25519 release signatures over a canonical, domain
//!   separated SHA-256 digest, with a key-id trust store that refuses unknown
//!   keys and key substitution.
//! - [`script_policy`] — find shell, batch, PowerShell and installer scripts in
//!   a pack, classify them as requiring explicit consent and produce a bounded,
//!   redacted preview. Nothing in this crate can execute a script.
//!
//! A signature is an integrity and origin claim only. It never replaces hash
//! checks, and this crate never executes pack content.
//!
//! ```
//! use pack_security::{ArchiveLimits, inspect_reader};
//!
//! let empty_zip: &[u8] = b"PK\x05\x06\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0";
//! let report = inspect_reader(std::io::Cursor::new(empty_zip), &ArchiveLimits::default())
//!     .expect("an empty zip is readable");
//! assert!(report.is_safe());
//! assert!(report.entries.is_empty());
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod archive;
pub mod script_policy;
pub mod signature;
pub mod trust;

use std::io;
use std::path::PathBuf;

use thiserror::Error;

pub use archive::{
    ArchiveEntry, ArchiveFormat, ArchiveLimits, ArchiveReport, ArchiveViolation, ArchiveWarning,
    ExtractOptions, ExtractProgress, ExtractReport, PackArchive, ZipPackArchive, extract_path,
    extract_reader, inspect_path, inspect_reader,
};
pub use script_policy::{
    ConsentRequirement, ScriptFile, ScriptKind, ScriptPolicy, ScriptPreview, ScriptScan,
};
pub use signature::{
    KEY_ID_MAX_LEN, ReleaseSignature, SIGNATURE_DOMAIN, SignatureError, SigningKey, TrustStore,
    VerifyingKey, release_digest, release_digest_hex,
};
pub use trust::{
    SignatureStatus, SourceKind, SourceProvenance, TrustDecision, TrustPolicy, TrustReport,
    TrustViolation, TrustWarning,
};

/// Something went wrong in one of the security gates.
///
/// The archive variants are deliberately distinct: a caller can tell "this
/// archive is hostile" ([`SecurityError::ArchiveRejected`]) apart from "this
/// archive is not a zip at all" ([`SecurityError::Zip`]) and from "the file was
/// a lie about its size" ([`SecurityError::SizeMismatch`]).
#[derive(Debug, Error)]
pub enum SecurityError {
    /// A local file operation failed.
    #[error("i/o error at {path}: {source}")]
    Io {
        /// Path the operation was working on.
        path: PathBuf,
        /// Underlying operating-system error.
        #[source]
        source: io::Error,
    },

    /// The bytes are not a readable ZIP, or an entry could not be opened.
    #[error("invalid zip archive: {source}")]
    Zip {
        /// Reader-level failure from the zip crate.
        #[source]
        source: zip::result::ZipError,
    },

    /// The path exists but is not a regular file (directory, device, ...).
    #[error("not a regular file: {path}")]
    NotAFile {
        /// Offending path.
        path: PathBuf,
    },

    /// Pre-extraction inspection found at least one violation.
    #[error("archive failed the safety gate with {} violation(s)", .violations.len())]
    ArchiveRejected {
        /// Everything the gate objected to, in entry order.
        violations: Vec<ArchiveViolation>,
    },

    /// The streamed entry produced a different number of bytes than its header
    /// declared. A file that lies about its size is a hostile file.
    #[error("entry `{entry}` declared {declared} bytes but produced {actual}")]
    SizeMismatch {
        /// Entry path, normalized.
        entry: String,
        /// Size from the central directory.
        declared: u64,
        /// Bytes actually read.
        actual: u64,
    },

    /// An entry's data could not be read (corrupt stream, CRC mismatch, ...).
    #[error("entry `{entry}` could not be read: {source}")]
    EntryRead {
        /// Entry path, normalized.
        entry: String,
        /// Underlying reader error.
        #[source]
        source: io::Error,
    },

    /// The caller's cancellation flag was set.
    #[error("extraction cancelled")]
    Cancelled,

    /// A path, hash or other shared primitive rejected the input.
    #[error(transparent)]
    Path(#[from] launcher_utils::UtilsError),

    /// The source failed the trust policy.
    #[error(transparent)]
    Trust(#[from] TrustViolation),

    /// A release signature was malformed or did not verify.
    #[error(transparent)]
    Signature(#[from] SignatureError),
}

impl SecurityError {
    /// Violations carried by an [`SecurityError::ArchiveRejected`], if any.
    pub fn archive_violations(&self) -> Option<&[ArchiveViolation]> {
        match self {
            Self::ArchiveRejected { violations } => Some(violations),
            _ => None,
        }
    }
}
