//! Packwiz format.
//!
//! Packwiz is a git-friendly TOML project: `pack.toml` points at `index.toml`,
//! the index lists every instance file, and a `*.pw.toml` metafile describes how
//! to fetch one external file. Import maps that shape into the normalized
//! `pack-core` model without touching the network; export writes the same shape
//! from a final lock.
//!
//! Two details drive the whole adapter:
//!
//! - For a `metafile = true` index entry, the index hash is the digest of the
//!   `*.pw.toml` bytes, while the artifact digest is `download.hash`. The
//!   importer verifies the first and maps the second.
//! - Packwiz has no file size field. A remote artifact therefore cannot become a
//!   `Final` lock until the size is known. Our exporter writes an optional
//!   `size` in the download table (packwiz ignores unknown keys) so a round trip
//!   keeps exact sizes; foreign packs without it are imported as drafts and the
//!   downloader fills the size before finalization.
//!
//! ```
//! use pack_format_api::{FormatKind, PackImporter};
//! use pack_format_packwiz::PackwizImporter;
//!
//! let importer = PackwizImporter::new();
//! assert_eq!(importer.format(), FormatKind::Packwiz);
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod detect;
mod export;
mod hash;
mod import;
mod mapping;
mod wire;

use std::path::PathBuf;

use async_trait::async_trait;
use pack_core::PackError;
use pack_format_api::{
    DetectionResult, ExportArtifact, ExportOptions, FormatCapabilities, FormatError, FormatKind,
    ImportInput, NormalizedPack, PackExporter, PackImporter, ResolvedPack,
};
use pack_security::SecurityError;
use thiserror::Error;

/// Main pack document at the project root.
pub const PACK_FILE: &str = "pack.toml";
/// Index document referenced by `pack.toml`.
pub const INDEX_FILE: &str = "index.toml";
/// Suffix of a per-file metadata document.
pub const METAFILE_EXTENSION: &str = ".pw.toml";
/// Required prefix of the `pack-format` version string.
pub const PACK_FORMAT_PREFIX: &str = "packwiz:";
/// Major pack format version this build understands.
pub const SUPPORTED_PACK_MAJOR: u64 = 1;
/// Fallback for packs written before `pack-format` existed.
pub const DEFAULT_PACK_FORMAT: &str = "packwiz:1.0.0";
/// Current pack format written by the exporter.
pub const EXPORT_PACK_FORMAT: &str = "packwiz:1.1.0";

/// Typed failures specific to packwiz metadata.
///
/// The shared [`FormatError`] is what the trait returns, but the adapter keeps a
/// richer error internally so a caller or test can tell an unsupported hash from
/// a metadata conflict or a missing size.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum PackwizError {
    /// Packwiz allows md5/murmur2, but the normalized lock has no slot for them.
    #[error(
        "packwiz hash `{algorithm}` for {item} cannot be stored in the lock; only sha256, sha1 and sha512 are lock hashes"
    )]
    UnsupportedHashForLock {
        /// Artifact or document that carried the hash.
        item: String,
        /// The declared packwiz hash-format.
        algorithm: String,
    },

    /// Two declarations disagree about the same file or target.
    #[error("packwiz metadata conflict: {detail}")]
    Conflict {
        /// What conflicted.
        detail: String,
    },

    /// Packwiz records no size and pack-core needs one to build a lock.
    #[error(
        "{item} has no size; add an optional `size` to its download table or provide the file locally"
    )]
    MissingSize {
        /// Artifact that is missing its size.
        item: String,
    },

    /// A document parsed but is not usable packwiz metadata.
    #[error("{file} is not valid packwiz metadata: {detail}")]
    InvalidDocument {
        /// Document name or path.
        file: String,
        /// What is wrong.
        detail: String,
    },

    /// The `pack-format` major version is newer than this build implements.
    #[error("unsupported pack-format `{value}`; this build supports packwiz:1.x")]
    UnsupportedPackFormat {
        /// The value as written.
        value: String,
    },

    /// A required field was absent.
    #[error("packwiz metadata is missing `{field}` in {file}")]
    MissingField {
        /// Document name or path.
        file: String,
        /// Field that was absent.
        field: String,
    },

    /// A URL is malformed or uses a scheme packwiz cannot download.
    #[error("invalid URL in {field}: {detail}")]
    InvalidUrl {
        /// Field that carried the URL.
        field: String,
        /// What is wrong.
        detail: String,
    },

    /// A shared format error bubbled up.
    #[error(transparent)]
    Format(#[from] FormatError),

    /// The normalized model rejected a document.
    #[error(transparent)]
    Pack(#[from] PackError),

    /// The archive gate rejected the input.
    #[error(transparent)]
    Security(#[from] SecurityError),

    /// A shared path or hashing primitive failed.
    #[error(transparent)]
    Utils(#[from] launcher_utils::UtilsError),

    /// `pack-lock` refused to assemble the lock.
    #[error(transparent)]
    Build(#[from] pack_lock::BuildError),

    /// A ZIP reader or writer failed.
    #[error(transparent)]
    Zip(#[from] zip::result::ZipError),

    /// A local file operation failed.
    #[error("i/o error at {path}: {source}")]
    Io {
        /// Path the operation was working on.
        path: PathBuf,
        /// Operating-system error.
        #[source]
        source: std::io::Error,
    },
}

impl From<PackwizError> for FormatError {
    fn from(error: PackwizError) -> Self {
        match error {
            PackwizError::Format(error) => error,
            PackwizError::Pack(error) => FormatError::Pack(error),
            PackwizError::Security(error) => FormatError::Security(error),
            PackwizError::Utils(error) => FormatError::Utils(error),
            PackwizError::Build(error) => match error {
                pack_lock::BuildError::Manifest(error)
                | pack_lock::BuildError::InvalidLock(error) => FormatError::Pack(error),
                other => FormatError::InvalidInput {
                    detail: other.to_string(),
                },
            },
            PackwizError::Zip(error) => FormatError::Archive {
                detail: error.to_string(),
            },
            PackwizError::Io { path, source } => FormatError::Io { path, source },
            PackwizError::UnsupportedHashForLock { item, algorithm } => FormatError::Unsupported {
                format: FormatKind::Packwiz,
                detail: format!(
                    "hash `{algorithm}` for {item} cannot be stored in the lock; only sha256, sha1 and sha512 are lock hashes"
                ),
            },
            PackwizError::UnsupportedPackFormat { value } => FormatError::Unsupported {
                format: FormatKind::Packwiz,
                detail: format!("pack-format `{value}` needs a newer launcher"),
            },
            other @ (PackwizError::Conflict { .. }
            | PackwizError::MissingSize { .. }
            | PackwizError::InvalidDocument { .. }
            | PackwizError::MissingField { .. }
            | PackwizError::InvalidUrl { .. }) => FormatError::InvalidInput {
                detail: other.to_string(),
            },
        }
    }
}

/// Reader for a packwiz project directory or ZIP.
#[derive(Clone, Copy, Debug, Default)]
pub struct PackwizImporter;

impl PackwizImporter {
    /// Builds a packwiz importer.
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl PackImporter for PackwizImporter {
    fn format(&self) -> FormatKind {
        FormatKind::Packwiz
    }

    async fn detect(&self, input: &ImportInput) -> Result<DetectionResult, FormatError> {
        let input = input.clone();
        tokio::task::spawn_blocking(move || detect::detect_blocking(&input))
            .await
            .map_err(|error| FormatError::Task {
                detail: error.to_string(),
            })?
    }

    async fn import(&self, input: &ImportInput) -> Result<NormalizedPack, FormatError> {
        let input = input.clone();
        tokio::task::spawn_blocking(move || import::import_blocking(&input))
            .await
            .map_err(|error| FormatError::Task {
                detail: error.to_string(),
            })?
            .map_err(FormatError::from)
    }
}

/// Writer for a packwiz project directory or ZIP.
#[derive(Clone, Copy, Debug, Default)]
pub struct PackwizExporter;

impl PackwizExporter {
    /// Builds a packwiz exporter.
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl PackExporter for PackwizExporter {
    fn format(&self) -> FormatKind {
        FormatKind::Packwiz
    }

    async fn capabilities(&self) -> FormatCapabilities {
        export::capabilities()
    }

    async fn export(
        &self,
        pack: &ResolvedPack,
        options: ExportOptions,
    ) -> Result<ExportArtifact, FormatError> {
        let pack = pack.clone();
        tokio::task::spawn_blocking(move || export::export_blocking(&pack, options))
            .await
            .map_err(|error| FormatError::Task {
                detail: error.to_string(),
            })?
            .map_err(FormatError::from)
    }
}
