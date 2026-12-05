//! Typed installation failures.
//!
//! Every error carries enough context for the UI to decide between retrying,
//! repairing, changing a setting or reporting a bug. Network, storage and
//! database sources are boxed so the enum stays small enough to return by value.

use launcher_core::InstanceError;
use launcher_db::DbError;
use launcher_metadata::MetadataError;
use launcher_resolver::ResolverError;
use launcher_storage::StorageError;
use thiserror::Error;

/// Coarse class of an installation failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InstallErrorCategory {
    /// The request itself is malformed or inconsistent.
    Request,
    /// Metadata could not be fetched or parsed.
    Metadata,
    /// Dependency resolution found a blocking conflict.
    Resolver,
    /// Local storage, CAS or transaction failure.
    Storage,
    /// A transfer failed.
    Download,
    /// Database failure.
    Database,
    /// Instance lifecycle/manifest failure.
    Instance,
    /// Not enough free disk space for the plan.
    Disk,
    /// Size or digest mismatch during verification.
    Integrity,
    /// The user cancelled the operation.
    Cancelled,
    /// A loader or step this build does not implement.
    Unsupported,
    /// The user has not consented to running installer processors.
    Consent,
    /// A bug or an invariant that should not happen.
    Internal,
}

impl InstallErrorCategory {
    /// Stable text form for events and logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Request => "request",
            Self::Metadata => "metadata",
            Self::Resolver => "resolver",
            Self::Storage => "storage",
            Self::Download => "download",
            Self::Database => "database",
            Self::Instance => "instance",
            Self::Disk => "disk",
            Self::Integrity => "integrity",
            Self::Cancelled => "cancelled",
            Self::Unsupported => "unsupported",
            Self::Consent => "consent",
            Self::Internal => "internal",
        }
    }
}

impl std::fmt::Display for InstallErrorCategory {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A failed installation attempt.
#[derive(Debug, Error)]
pub enum InstallError {
    /// The request is invalid.
    #[error("invalid install request: {message}")]
    InvalidRequest {
        /// Human-readable reason.
        message: String,
    },

    /// A loader or step is not implemented by this build.
    #[error("unsupported install feature: {feature}")]
    Unsupported {
        /// What the plan needed.
        feature: String,
    },

    /// The plan runs installer processors, but the caller has not consented.
    #[error(
        "installing {loader} requires running {processors} installer processor(s); enable processor execution to continue"
    )]
    ProcessorConsentRequired {
        /// Loader whose installer needs the processors.
        loader: String,
        /// Number of processor steps in the plan.
        processors: usize,
    },

    /// One installer processor failed.
    #[error(transparent)]
    Processor(Box<crate::processor::ProcessorError>),

    /// Metadata could not be resolved.
    #[error(transparent)]
    Metadata(Box<MetadataError>),

    /// Dependency resolution failed.
    #[error(transparent)]
    Resolver(Box<ResolverError>),

    /// Storage or CAS failure.
    #[error(transparent)]
    Storage(Box<StorageError>),

    /// Temporary staging/cache failure.
    #[error(transparent)]
    Cache(Box<launcher_cache::CacheError>),

    /// A download failed.
    #[error("download failed ({category}): {message}")]
    Download {
        /// Coarse category.
        category: InstallErrorCategory,
        /// Human-readable message; never contains credentials.
        message: String,
        /// Whether an explicit retry has a real chance.
        recoverable: bool,
    },

    /// Database failure.
    #[error(transparent)]
    Database(Box<DbError>),

    /// Instance lifecycle failure.
    #[error(transparent)]
    Instance(Box<InstanceError>),

    /// The plan does not fit on disk.
    #[error(
        "not enough disk space for {category}: need {required} bytes, {available} available, reserve {reserve}"
    )]
    InsufficientSpace {
        /// Storage category involved.
        category: String,
        /// Estimated bytes required by the plan.
        required: u64,
        /// Bytes currently available on the target root.
        available: u64,
        /// Free space the configuration wants to keep untouched.
        reserve: u64,
    },

    /// A file exists but does not match its expected digest or size.
    #[error("verification failed for `{artifact}`: expected {expected}, got {actual}")]
    Integrity {
        /// Artifact or relative path.
        artifact: String,
        /// Expected form.
        expected: String,
        /// Actual form.
        actual: String,
    },

    /// The user cancelled the operation.
    #[error("installation was cancelled")]
    Cancelled,
}

impl InstallError {
    /// Build a request error.
    pub fn request(message: impl Into<String>) -> Self {
        Self::InvalidRequest {
            message: message.into(),
        }
    }

    /// Build an unsupported-feature error.
    pub fn unsupported(feature: impl Into<String>) -> Self {
        Self::Unsupported {
            feature: feature.into(),
        }
    }

    /// Coarse category.
    pub fn category(&self) -> InstallErrorCategory {
        match self {
            Self::InvalidRequest { .. } => InstallErrorCategory::Request,
            Self::Unsupported { .. } => InstallErrorCategory::Unsupported,
            Self::ProcessorConsentRequired { .. } => InstallErrorCategory::Consent,
            Self::Processor(error) => match error.as_ref() {
                crate::processor::ProcessorError::Denied(_) => InstallErrorCategory::Consent,
                crate::processor::ProcessorError::Cancelled { .. } => {
                    InstallErrorCategory::Cancelled
                }
                crate::processor::ProcessorError::OutputMissing { .. }
                | crate::processor::ProcessorError::OutputHashMismatch { .. }
                | crate::processor::ProcessorError::InvalidOutputDigest { .. }
                | crate::processor::ProcessorError::LibraryHashMismatch { .. } => {
                    InstallErrorCategory::Integrity
                }
                crate::processor::ProcessorError::Variable { .. }
                | crate::processor::ProcessorError::PathEscape { .. }
                | crate::processor::ProcessorError::InvalidInput { .. }
                | crate::processor::ProcessorError::MissingLibrary { .. }
                | crate::processor::ProcessorError::UnverifiableLibrary { .. }
                | crate::processor::ProcessorError::DownloaderUnavailable => {
                    InstallErrorCategory::Request
                }
                crate::processor::ProcessorError::ProfileMismatch { .. }
                | crate::processor::ProcessorError::MainClassMissing { .. }
                | crate::processor::ProcessorError::MainClassInvalid { .. }
                | crate::processor::ProcessorError::Archive { .. } => {
                    InstallErrorCategory::Metadata
                }
                crate::processor::ProcessorError::DownloadFailed { .. }
                | crate::processor::ProcessorError::Download(_) => InstallErrorCategory::Download,
                crate::processor::ProcessorError::Io { .. }
                | crate::processor::ProcessorError::InstallerEntry { .. }
                | crate::processor::ProcessorError::Storage(_) => InstallErrorCategory::Storage,
                crate::processor::ProcessorError::Journal { .. }
                | crate::processor::ProcessorError::Metadata(_)
                | crate::processor::ProcessorError::Utility { .. } => {
                    InstallErrorCategory::Internal
                }
                crate::processor::ProcessorError::Spawn { .. }
                | crate::processor::ProcessorError::Timeout { .. }
                | crate::processor::ProcessorError::ExitFailure { .. } => {
                    InstallErrorCategory::Internal
                }
            },
            Self::Metadata(_) => InstallErrorCategory::Metadata,
            Self::Resolver(_) => InstallErrorCategory::Resolver,
            Self::Storage(_) | Self::Cache(_) => InstallErrorCategory::Storage,
            Self::Download { category, .. } => *category,
            Self::Database(_) => InstallErrorCategory::Database,
            Self::Instance(_) => InstallErrorCategory::Instance,
            Self::InsufficientSpace { .. } => InstallErrorCategory::Disk,
            Self::Integrity { .. } => InstallErrorCategory::Integrity,
            Self::Cancelled => InstallErrorCategory::Cancelled,
        }
    }

    /// Whether retrying the same request has a real chance to succeed.
    pub fn is_recoverable(&self) -> bool {
        match self {
            Self::InvalidRequest { .. } | Self::Unsupported { .. } | Self::Resolver(_) => false,
            Self::ProcessorConsentRequired { .. } => false,
            Self::Processor(error) => error.is_recoverable(),
            Self::Metadata(_)
            | Self::Storage(_)
            | Self::Cache(_)
            | Self::Database(_)
            | Self::Instance(_)
            | Self::InsufficientSpace { .. }
            | Self::Integrity { .. }
            | Self::Cancelled => true,
            Self::Download { recoverable, .. } => *recoverable,
        }
    }
}

impl From<MetadataError> for InstallError {
    fn from(error: MetadataError) -> Self {
        Self::Metadata(Box::new(error))
    }
}

impl From<ResolverError> for InstallError {
    fn from(error: ResolverError) -> Self {
        Self::Resolver(Box::new(error))
    }
}

impl From<StorageError> for InstallError {
    fn from(error: StorageError) -> Self {
        Self::Storage(Box::new(error))
    }
}

impl From<DbError> for InstallError {
    fn from(error: DbError) -> Self {
        Self::Database(Box::new(error))
    }
}

impl From<InstanceError> for InstallError {
    fn from(error: InstanceError) -> Self {
        Self::Instance(Box::new(error))
    }
}

impl From<launcher_utils::UtilsError> for InstallError {
    fn from(error: launcher_utils::UtilsError) -> Self {
        Self::Storage(Box::new(StorageError::from(error)))
    }
}

impl From<launcher_cache::CacheError> for InstallError {
    fn from(error: launcher_cache::CacheError) -> Self {
        Self::Cache(Box::new(error))
    }
}

impl From<crate::processor::ProcessorError> for InstallError {
    fn from(error: crate::processor::ProcessorError) -> Self {
        Self::Processor(Box::new(error))
    }
}

impl From<launcher_download::DownloadError> for InstallError {
    fn from(error: launcher_download::DownloadError) -> Self {
        let category = match error.category() {
            launcher_download::ErrorCategory::InvalidInput => InstallErrorCategory::Request,
            launcher_download::ErrorCategory::Network => InstallErrorCategory::Download,
            launcher_download::ErrorCategory::Timeout => InstallErrorCategory::Download,
            launcher_download::ErrorCategory::Authorization => InstallErrorCategory::Download,
            launcher_download::ErrorCategory::NotFound => InstallErrorCategory::Download,
            launcher_download::ErrorCategory::RateLimited => InstallErrorCategory::Download,
            launcher_download::ErrorCategory::Server => InstallErrorCategory::Download,
            launcher_download::ErrorCategory::Busy => InstallErrorCategory::Download,
            launcher_download::ErrorCategory::Redirect => InstallErrorCategory::Download,
            launcher_download::ErrorCategory::Disk => InstallErrorCategory::Disk,
            launcher_download::ErrorCategory::Integrity => InstallErrorCategory::Integrity,
            launcher_download::ErrorCategory::Cancelled => InstallErrorCategory::Cancelled,
            launcher_download::ErrorCategory::Storage => InstallErrorCategory::Storage,
            launcher_download::ErrorCategory::Internal => InstallErrorCategory::Internal,
        };
        if category == InstallErrorCategory::Cancelled {
            return Self::Cancelled;
        }
        Self::Download {
            category,
            message: error.to_string(),
            recoverable: error.is_retryable(),
        }
    }
}
