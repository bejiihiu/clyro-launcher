//! Typed processor failures.
//!
//! Every error that can come out of running installer metadata names the processor
//! index it belongs to, so a later repair can point at exactly one entry in
//! `install_profile.json`. Errors from metadata/download/storage stay boxed to
//! keep the enum cheap to return.

use std::io;
use std::path::PathBuf;

use launcher_download::DownloadError;
use launcher_metadata::MetadataError;
use launcher_storage::StorageError;
use thiserror::Error;

/// A processor invocation the policy explicitly refuses.
///
/// This is separate from [`ProcessorError`] because "the user did not consent"
/// is a different kind of answer than "the process failed": the UI should show
/// a consent prompt, not a retry button.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProcessorDenied {
    /// The policy is disabled. This is the default and must be changed explicitly.
    #[error("processor execution is disabled; enable it explicitly before installing this loader")]
    PolicyDisabled,

    /// The processor jar's manifest main class is not on the allowlist.
    #[error("processor `{processor}` main class `{main_class}` is not on the allowlist")]
    MainClassNotAllowed {
        /// Position in the installer's processor array.
        processor: usize,
        /// Main class read from the jar manifest.
        main_class: String,
    },

    /// The policy asked for a working directory outside the staging root.
    #[error("processor working directory `{path}` is outside the staging root")]
    WorkingDirOutsideStaging {
        /// Directory as supplied by the policy.
        path: String,
    },

    /// An environment key in the allowlist is malformed.
    #[error("processor environment key `{key}` is not allowed")]
    EnvironmentKeyRejected {
        /// The rejected key.
        key: String,
    },
}

/// A failed processor run.
#[derive(Debug, Error)]
pub enum ProcessorError {
    /// The policy refused the processor.
    #[error(transparent)]
    Denied(#[from] ProcessorDenied),

    /// The input did not describe a usable run.
    #[error("invalid processor input: {message}")]
    InvalidInput {
        /// Human-readable reason.
        message: String,
    },

    /// The supplied profile is not the one inside the supplied archive.
    #[error("installer profile does not match the archive: {message}")]
    ProfileMismatch {
        /// Human-readable difference.
        message: String,
    },

    /// A template could not be rendered.
    #[error("processor `{processor}` could not resolve `{variable}`: {message}")]
    Variable {
        /// Position in the installer's processor array.
        processor: usize,
        /// Variable or output field that failed.
        variable: String,
        /// Underlying reason.
        message: String,
    },

    /// A rendered path escaped the staging root.
    #[error("processor `{processor}` path `{path}` escapes `{root}`")]
    PathEscape {
        /// Position in the installer's processor array.
        processor: usize,
        /// Rendered path.
        path: String,
        /// Staging root that must contain it.
        root: String,
    },

    /// A processor library download failed.
    #[error("processor `{processor}` could not download `{coordinate}`: {message}")]
    DownloadFailed {
        /// Position in the installer's processor array.
        processor: usize,
        /// Maven coordinate.
        coordinate: String,
        /// Redacted reason.
        message: String,
    },

    /// A processor library is neither embedded nor downloadable from known metadata.
    #[error(
        "processor `{processor}` needs library `{coordinate}`, but it is not embedded and has no download source"
    )]
    MissingLibrary {
        /// Position in the installer's processor array.
        processor: usize,
        /// Maven coordinate.
        coordinate: String,
    },

    /// A library download had no digest to verify against.
    #[error("processor `{processor}` library `{coordinate}` has no verifiable SHA-1")]
    UnverifiableLibrary {
        /// Position in the installer's processor array.
        processor: usize,
        /// Maven coordinate.
        coordinate: String,
    },

    /// A downloaded or embedded library did not match its declared digest.
    #[error(
        "processor `{processor}` library `{coordinate}` failed verification: expected `{expected}`, got `{actual}`"
    )]
    LibraryHashMismatch {
        /// Position in the installer's processor array.
        processor: usize,
        /// Maven coordinate.
        coordinate: String,
        /// Declared digest.
        expected: String,
        /// Actual digest.
        actual: String,
    },

    /// An installer archive entry could not be extracted.
    #[error("installer entry `{entry}` could not be extracted: {message}")]
    InstallerEntry {
        /// Entry name inside the jar.
        entry: String,
        /// Human-readable reason.
        message: String,
    },

    /// The installer archive was not a usable zip.
    #[error("installer archive is invalid: {message}")]
    Archive {
        /// Human-readable reason.
        message: String,
    },

    /// The processor jar has no `Main-Class`.
    #[error("processor `{processor}` jar `{jar}` has no Main-Class manifest attribute")]
    MainClassMissing {
        /// Position in the installer's processor array.
        processor: usize,
        /// Jar path.
        jar: String,
    },

    /// The manifest main class is not a legal Java binary name.
    #[error("processor `{processor}` main class `{main_class}` is invalid")]
    MainClassInvalid {
        /// Position in the installer's processor array.
        processor: usize,
        /// Main class as read.
        main_class: String,
    },

    /// The process could not be spawned or waited for.
    #[error("processor `{processor}` could not run: {message}")]
    Spawn {
        /// Position in the installer's processor array.
        processor: usize,
        /// OS-level reason; never contains arguments.
        message: String,
    },

    /// The process exceeded the policy runtime limit.
    #[error("processor `{processor}` exceeded its {seconds} second runtime limit")]
    Timeout {
        /// Position in the installer's processor array.
        processor: usize,
        /// Limit in whole seconds.
        seconds: u64,
    },

    /// Cancellation was requested.
    #[error("processor run was cancelled")]
    Cancelled {
        /// Processor that was running, when one had started.
        processor: Option<usize>,
    },

    /// The process exited with a non-zero status.
    #[error("processor `{processor}` exited with code {code:?}: {stderr}")]
    ExitFailure {
        /// Position in the installer's processor array.
        processor: usize,
        /// Exit code, when the platform has one.
        code: Option<i32>,
        /// Redacted, bounded stderr tail.
        stderr: String,
    },

    /// A declared output was not created.
    #[error("processor `{processor}` did not create expected output `{path}`")]
    OutputMissing {
        /// Position in the installer's processor array.
        processor: usize,
        /// Expected path.
        path: String,
    },

    /// A declared output did not match its digest.
    #[error(
        "processor `{processor}` output `{path}` failed verification: expected `{expected}`, got `{actual}`"
    )]
    OutputHashMismatch {
        /// Position in the installer's processor array.
        processor: usize,
        /// Output path.
        path: String,
        /// Declared digest.
        expected: String,
        /// Actual digest.
        actual: String,
    },

    /// An output digest template rendered to something that is not a SHA-1.
    #[error("processor `{processor}` declared an invalid output digest `{digest}`")]
    InvalidOutputDigest {
        /// Position in the installer's processor array.
        processor: usize,
        /// Rendered digest.
        digest: String,
    },

    /// The journal could not be read or written.
    #[error("processor journal at `{path}` is unusable: {message}")]
    Journal {
        /// Journal path.
        path: String,
        /// Human-readable reason.
        message: String,
    },

    /// A local filesystem operation failed.
    #[error("processor I/O failed at `{path}`: {source}")]
    Io {
        /// Path involved.
        path: PathBuf,
        /// OS error.
        #[source]
        source: io::Error,
    },

    /// A library download is needed but no download manager was configured.
    #[error("processor needs a library download, but no download manager was configured")]
    DownloaderUnavailable,

    /// Metadata parsing failed.
    #[error(transparent)]
    Metadata(Box<MetadataError>),

    /// A download failed.
    #[error(transparent)]
    Download(Box<DownloadError>),

    /// Storage/CAS failed.
    #[error(transparent)]
    Storage(Box<StorageError>),

    /// A shared launcher utility failed.
    #[error("processor utility failure: {message}")]
    Utility {
        /// Human-readable reason.
        message: String,
    },
}

impl ProcessorError {
    /// Whether retrying the same run has a real chance.
    pub const fn is_recoverable(&self) -> bool {
        match self {
            Self::Denied(_)
            | Self::InvalidInput { .. }
            | Self::ProfileMismatch { .. }
            | Self::Variable { .. }
            | Self::PathEscape { .. }
            | Self::MissingLibrary { .. }
            | Self::UnverifiableLibrary { .. }
            | Self::MainClassMissing { .. }
            | Self::MainClassInvalid { .. }
            | Self::InvalidOutputDigest { .. }
            | Self::DownloaderUnavailable => false,
            Self::LibraryHashMismatch { .. }
            | Self::DownloadFailed { .. }
            | Self::InstallerEntry { .. }
            | Self::Archive { .. }
            | Self::Spawn { .. }
            | Self::Timeout { .. }
            | Self::Cancelled { .. }
            | Self::ExitFailure { .. }
            | Self::OutputMissing { .. }
            | Self::OutputHashMismatch { .. }
            | Self::Journal { .. }
            | Self::Io { .. }
            | Self::Metadata(_)
            | Self::Download(_)
            | Self::Storage(_)
            | Self::Utility { .. } => true,
        }
    }
}

impl From<MetadataError> for ProcessorError {
    fn from(error: MetadataError) -> Self {
        Self::Metadata(Box::new(error))
    }
}

impl From<DownloadError> for ProcessorError {
    fn from(error: DownloadError) -> Self {
        Self::Download(Box::new(error))
    }
}

impl From<StorageError> for ProcessorError {
    fn from(error: StorageError) -> Self {
        Self::Storage(Box::new(error))
    }
}

impl From<launcher_utils::UtilsError> for ProcessorError {
    fn from(error: launcher_utils::UtilsError) -> Self {
        Self::Utility {
            message: error.to_string(),
        }
    }
}

/// Small helper that keeps the path next to the OS error.
pub(crate) fn io_error(path: impl Into<PathBuf>, source: io::Error) -> ProcessorError {
    ProcessorError::Io {
        path: path.into(),
        source,
    }
}
