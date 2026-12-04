//! One error type for every format adapter.
//!
//! Formats are adapters, not independent domains: a caller that catches a format
//! failure wants to know whether the input was unreadable, hostile, not a pack at
//! all, or simply not representable in the target format. Keeping a single enum
//! here means the orchestration layer does not have to know every adapter's
//! private error module.

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use pack_core::PackError;
use pack_security::SecurityError;
use thiserror::Error;

use crate::loss::LossReport;

/// Identity of a modpack format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FormatKind {
    /// The launcher's own `pack.toml` + `pack.lock.json` format.
    Native,
    /// Modrinth `.mrpack`.
    Modrinth,
    /// CurseForge modpack ZIP.
    CurseForge,
    /// Prism Launcher / MultiMC instance archive.
    Prism,
    /// Packwiz project.
    Packwiz,
    /// Nothing matched the structural probes.
    Unknown,
}

impl FormatKind {
    /// Stable lowercase token used in reports and logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Modrinth => "modrinth",
            Self::CurseForge => "curseforge",
            Self::Prism => "prism",
            Self::Packwiz => "packwiz",
            Self::Unknown => "unknown",
        }
    }

    /// Every format a detector may return.
    pub const ALL: &'static [Self] = &[
        Self::Native,
        Self::Modrinth,
        Self::CurseForge,
        Self::Prism,
        Self::Packwiz,
        Self::Unknown,
    ];

    /// True when the format can be imported or exported by this build.
    pub const fn is_known(self) -> bool {
        !matches!(self, Self::Unknown)
    }
}

impl fmt::Display for FormatKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for FormatKind {
    type Err = FormatError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let lowered = value.trim().to_ascii_lowercase();
        Self::ALL
            .iter()
            .copied()
            .find(|kind| kind.as_str() == lowered)
            .ok_or_else(|| FormatError::InvalidInput {
                detail: format!("unknown format `{value}`"),
            })
    }
}

/// Something went wrong while detecting, importing or exporting a pack.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum FormatError {
    /// A local file or directory operation failed.
    #[error("i/o error at {path}: {source}")]
    Io {
        /// Path the operation was working on.
        path: PathBuf,
        /// Operating-system error.
        #[source]
        source: std::io::Error,
    },

    /// The normalized pack model rejected a document.
    #[error(transparent)]
    Pack(#[from] PackError),

    /// The archive safety gate rejected the input.
    #[error(transparent)]
    Security(#[from] SecurityError),

    /// A shared filesystem, path or hashing primitive failed.
    #[error(transparent)]
    Utils(#[from] launcher_utils::UtilsError),

    /// The target format cannot express this input at all.
    #[error("{format} cannot represent this pack: {detail}")]
    Unsupported {
        /// Target format.
        format: FormatKind,
        /// What exactly it cannot express.
        detail: String,
    },

    /// The bytes or path are not a pack this adapter understands.
    #[error("not a recognized pack: {detail}")]
    NotRecognized {
        /// What was checked.
        detail: String,
    },

    /// The archive container could not be read or written.
    #[error("archive error: {detail}")]
    Archive {
        /// Reader or writer failure that has no better classification.
        detail: String,
    },

    /// The caller passed something the contract cannot use.
    #[error("invalid import input: {detail}")]
    InvalidInput {
        /// What is wrong.
        detail: String,
    },

    /// An archive import needs a directory to materialize its content in.
    #[error("importing {path} needs a staging directory")]
    StagingRequired {
        /// Input path that needed staging.
        path: PathBuf,
    },

    /// The caller's staging directory already contains files.
    #[error("staging directory {path} is not empty")]
    StagingNotEmpty {
        /// Directory that was expected to be empty.
        path: PathBuf,
    },

    /// The pack references a file that is not present.
    #[error("pack content is missing: {path}")]
    MissingContent {
        /// Missing path, relative to the pack root when possible.
        path: PathBuf,
    },

    /// A file does not match the size or hash the lock declared.
    #[error("integrity check failed for {path}: expected {expected}, got {actual}")]
    IntegrityMismatch {
        /// Offending file.
        path: PathBuf,
        /// Expected digest or size.
        expected: String,
        /// What was actually read.
        actual: String,
    },

    /// A content directory hit one of the shared archive guards.
    #[error("content limit exceeded at {path}: {detail}")]
    LimitExceeded {
        /// File or directory that tripped the guard.
        path: PathBuf,
        /// Which limit and why.
        detail: String,
    },

    /// A symbolic link was found where only plain files and directories belong.
    #[error("symbolic links are not allowed in pack content: {path}")]
    Symlink {
        /// The link that was rejected.
        path: PathBuf,
    },

    /// Two paths collide on a case-insensitive filesystem.
    #[error("path `{path}` collides with `{existing}` when case is ignored")]
    CaseCollision {
        /// Newly seen path.
        path: String,
        /// Path that was already registered.
        existing: String,
    },

    /// The export destination exists and would mix old files with new ones.
    #[error("export destination {path} already exists and is not empty")]
    DestinationNotEmpty {
        /// Destination directory.
        path: PathBuf,
    },

    /// Two generated entries would land on the same archive path.
    #[error("duplicate output path `{path}`")]
    DuplicateOutput {
        /// Colliding archive path.
        path: String,
    },

    /// A URL in the pack embeds a username or password.
    #[error("refusing to export: {field} contains embedded credentials")]
    EmbeddedCredentials {
        /// Field that carried the credentials.
        field: String,
    },

    /// The export would drop or block content.
    #[error("export would not be lossless: {summary}")]
    LossExceeded {
        /// Short aggregate description.
        summary: String,
        /// Full report so the caller can show every entry.
        report: LossReport,
    },

    /// A blocking task panicked or was cancelled.
    #[error("background task failed: {detail}")]
    Task {
        /// Failure reported by the runtime.
        detail: String,
    },
}

impl FormatError {
    /// Short machine code the UI can switch on without parsing `Display`.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Io { .. } => "io",
            Self::Pack(error) => error.code(),
            Self::Security(_) => "security",
            Self::Utils(_) => "utils",
            Self::Unsupported { .. } => "unsupported",
            Self::NotRecognized { .. } => "not_recognized",
            Self::Archive { .. } => "archive",
            Self::InvalidInput { .. } => "invalid_input",
            Self::StagingRequired { .. } => "staging_required",
            Self::StagingNotEmpty { .. } => "staging_not_empty",
            Self::MissingContent { .. } => "missing_content",
            Self::IntegrityMismatch { .. } => "integrity_mismatch",
            Self::LimitExceeded { .. } => "limit_exceeded",
            Self::Symlink { .. } => "symlink",
            Self::CaseCollision { .. } => "case_collision",
            Self::DestinationNotEmpty { .. } => "destination_not_empty",
            Self::DuplicateOutput { .. } => "duplicate_output",
            Self::EmbeddedCredentials { .. } => "embedded_credentials",
            Self::LossExceeded { .. } => "loss_exceeded",
            Self::Task { .. } => "task",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_tokens_roundtrip() {
        for kind in FormatKind::ALL {
            assert_eq!(kind.as_str().parse::<FormatKind>().expect("parse"), *kind);
        }
        assert!("mrpack".parse::<FormatKind>().is_err());
    }

    #[test]
    fn pack_errors_delegate_their_code() {
        let error = FormatError::from(pack_core::PackError::InvalidManifest {
            detail: "x".to_owned(),
        });
        assert_eq!(error.code(), "invalid_manifest");
    }
}
