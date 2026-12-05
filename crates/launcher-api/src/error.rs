//! Typed facade errors.
//!
//! The UI never parses a message. Every failure exposes a stable [`ApiErrorCode`], a
//! coarse category, a recoverability verdict and one suggested next step. Messages are
//! built from the lower crate's own `Display`, which is already scrubbed of credentials
//! and request URLs with query strings.

use std::collections::BTreeMap;
use std::fmt;

use launcher_utils::OperationId;
use serde::{Deserialize, Serialize};

/// Stable error codes. Add new variants; never rename or repurpose an existing one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ApiErrorCode {
    /// The configuration is malformed or inconsistent.
    ConfigInvalid,
    /// The configuration file could not be read or written.
    ConfigIo,
    /// The requested object does not exist.
    NotFound,
    /// The request itself is invalid.
    InvalidRequest,
    /// The object already exists.
    AlreadyExists,
    /// Another operation currently owns the resource.
    Busy,
    /// The database rejected a write or lost a connection.
    Database,
    /// Local storage, CAS or transaction failure.
    Storage,
    /// Network transfer or metadata fetch failed.
    Network,
    /// The launcher is in offline mode and the operation needs the network.
    Offline,
    /// A request timed out.
    Timeout,
    /// Authentication is required or was rejected.
    Authentication,
    /// The authenticated account is not allowed to do this.
    Authorization,
    /// A Microsoft client id is not configured.
    MicrosoftNotConfigured,
    /// An installation needs explicit processor consent.
    InstallConsentRequired,
    /// An installer processor failed.
    InstallProcessor,
    /// A file did not match its expected size or digest.
    Integrity,
    /// Not enough free disk space.
    DiskFull,
    /// The user cancelled the operation.
    Cancelled,
    /// This build does not implement the feature.
    Unsupported,
    /// The instance is not ready to launch.
    InstanceNotReady,
    /// No compatible Java runtime is registered.
    JavaMissing,
    /// The selected Java runtime is too old or targets another platform.
    JavaIncompatible,
    /// The process is not known to this launcher session.
    ProcessNotFound,
    /// A backup is being restored or is otherwise in use.
    BackupInUse,
    /// A backup archive is invalid or failed verification.
    BackupInvalid,
    /// A pack format could not be detected or read.
    PackFormat,
    /// A pack update or sync still has unresolved conflicts.
    PackConflict,
    /// A pack source or archive failed the trust gate.
    PackTrust,
    /// A pack publish was rejected by the repository host.
    PackPublish,
    /// Diagnostics failed.
    Diagnostics,
    /// An internal invariant was violated.
    Internal,
}

/// Coarse routing category for the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiErrorCategory {
    /// Configuration problem.
    Configuration,
    /// Request/lifecycle problem.
    Request,
    /// Persistence problem.
    Persistence,
    /// Local filesystem problem.
    Storage,
    /// Network or remote service problem.
    Network,
    /// Account problem.
    Account,
    /// Installation problem.
    Install,
    /// Launch/runtime problem.
    Launch,
    /// Maintenance/problem.
    Maintenance,
    /// Bug or invariant.
    Internal,
}

/// What the caller can do about the failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Recoverability {
    /// Retry the same operation; nothing needs to change.
    Retryable,
    /// State can be recovered, but not by repeating the exact call.
    Recoverable,
    /// The user must change something first.
    RequiresUserAction,
    /// Nothing in this process can fix it.
    Fatal,
}

/// One concrete next step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuggestedAction {
    /// Retry after a short delay.
    Retry,
    /// Wait for the other operation to finish.
    WaitForLock,
    /// Pick another id or name.
    ChooseAnotherId,
    /// Open settings and fix the configuration.
    FixConfiguration,
    /// Sign in or refresh the account.
    SignIn,
    /// Install a compatible Java runtime.
    InstallJava,
    /// Repair the instance.
    RepairInstance,
    /// Recreate the instance.
    RecreateInstance,
    /// Refresh the list or detail view.
    RefreshList,
    /// Switch offline mode off.
    GoOnline,
    /// No automatic action is possible.
    None,
}

impl ApiErrorCode {
    /// Coarse category for this code.
    pub const fn category(self) -> ApiErrorCategory {
        match self {
            Self::ConfigInvalid | Self::ConfigIo => ApiErrorCategory::Configuration,
            Self::NotFound
            | Self::InvalidRequest
            | Self::AlreadyExists
            | Self::Busy
            | Self::Cancelled
            | Self::Unsupported
            | Self::Offline
            | Self::PackFormat
            | Self::PackConflict
            | Self::PackTrust => ApiErrorCategory::Request,
            Self::Database => ApiErrorCategory::Persistence,
            Self::Storage | Self::DiskFull | Self::Integrity => ApiErrorCategory::Storage,
            Self::Network | Self::Timeout | Self::PackPublish => ApiErrorCategory::Network,
            Self::Authentication | Self::Authorization | Self::MicrosoftNotConfigured => {
                ApiErrorCategory::Account
            }
            Self::InstallConsentRequired | Self::InstallProcessor => ApiErrorCategory::Install,
            Self::InstanceNotReady
            | Self::JavaMissing
            | Self::JavaIncompatible
            | Self::ProcessNotFound => ApiErrorCategory::Launch,
            Self::BackupInUse | Self::BackupInvalid | Self::Diagnostics => {
                ApiErrorCategory::Maintenance
            }
            Self::Internal => ApiErrorCategory::Internal,
        }
    }

    /// Recoverability verdict for this code.
    pub const fn recoverability(self) -> Recoverability {
        match self {
            Self::Network
            | Self::Timeout
            | Self::Database
            | Self::Diagnostics
            | Self::PackPublish => Recoverability::Retryable,
            Self::Storage
            | Self::Busy
            | Self::Integrity
            | Self::InstallProcessor
            | Self::BackupInUse
            | Self::InstanceNotReady
            | Self::Offline => Recoverability::Recoverable,
            Self::ConfigInvalid
            | Self::ConfigIo
            | Self::NotFound
            | Self::InvalidRequest
            | Self::AlreadyExists
            | Self::Authentication
            | Self::Authorization
            | Self::MicrosoftNotConfigured
            | Self::InstallConsentRequired
            | Self::DiskFull
            | Self::Unsupported
            | Self::JavaMissing
            | Self::JavaIncompatible
            | Self::BackupInvalid
            | Self::PackFormat
            | Self::PackConflict
            | Self::PackTrust => Recoverability::RequiresUserAction,
            Self::Cancelled | Self::ProcessNotFound | Self::Internal => Recoverability::Fatal,
        }
    }

    /// One suggested next step for this code.
    pub const fn suggested_action(self) -> SuggestedAction {
        match self {
            Self::ConfigInvalid | Self::ConfigIo => SuggestedAction::FixConfiguration,
            Self::NotFound | Self::ProcessNotFound => SuggestedAction::RefreshList,
            Self::InvalidRequest => SuggestedAction::None,
            Self::AlreadyExists => SuggestedAction::ChooseAnotherId,
            Self::Busy => SuggestedAction::WaitForLock,
            Self::Database | Self::Network | Self::Timeout | Self::PackPublish => {
                SuggestedAction::Retry
            }
            Self::Storage | Self::Integrity => SuggestedAction::RepairInstance,
            Self::Offline => SuggestedAction::GoOnline,
            Self::Authentication | Self::MicrosoftNotConfigured => SuggestedAction::SignIn,
            Self::Authorization => SuggestedAction::None,
            Self::InstallConsentRequired | Self::InstallProcessor => SuggestedAction::None,
            Self::DiskFull => SuggestedAction::FixConfiguration,
            Self::Cancelled => SuggestedAction::None,
            Self::Unsupported => SuggestedAction::None,
            Self::InstanceNotReady => SuggestedAction::RepairInstance,
            Self::JavaMissing | Self::JavaIncompatible => SuggestedAction::InstallJava,
            Self::BackupInUse => SuggestedAction::WaitForLock,
            Self::BackupInvalid | Self::PackConflict | Self::PackTrust => SuggestedAction::None,
            Self::PackFormat => SuggestedAction::RefreshList,
            Self::Diagnostics => SuggestedAction::Retry,
            Self::Internal => SuggestedAction::None,
        }
    }

    /// Stable machine name. Matches the serde spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ConfigInvalid => "config_invalid",
            Self::ConfigIo => "config_io",
            Self::NotFound => "not_found",
            Self::InvalidRequest => "invalid_request",
            Self::AlreadyExists => "already_exists",
            Self::Busy => "busy",
            Self::Database => "database",
            Self::Storage => "storage",
            Self::Network => "network",
            Self::Offline => "offline",
            Self::Timeout => "timeout",
            Self::Authentication => "authentication",
            Self::Authorization => "authorization",
            Self::MicrosoftNotConfigured => "microsoft_not_configured",
            Self::InstallConsentRequired => "install_consent_required",
            Self::InstallProcessor => "install_processor",
            Self::Integrity => "integrity",
            Self::DiskFull => "disk_full",
            Self::Cancelled => "cancelled",
            Self::Unsupported => "unsupported",
            Self::InstanceNotReady => "instance_not_ready",
            Self::JavaMissing => "java_missing",
            Self::JavaIncompatible => "java_incompatible",
            Self::ProcessNotFound => "process_not_found",
            Self::BackupInUse => "backup_in_use",
            Self::BackupInvalid => "backup_invalid",
            Self::PackFormat => "pack_format",
            Self::PackConflict => "pack_conflict",
            Self::PackTrust => "pack_trust",
            Self::PackPublish => "pack_publish",
            Self::Diagnostics => "diagnostics",
            Self::Internal => "internal",
        }
    }
}

impl fmt::Display for ApiErrorCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A facade failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    /// Stable code the UI branches on.
    pub code: ApiErrorCode,
    /// Coarse routing category.
    pub category: ApiErrorCategory,
    /// Human-readable, already scrubbed message.
    pub message: String,
    /// Operation that produced the failure, when the caller had one.
    pub operation: Option<OperationId>,
    /// Whether a retry or another flow has a chance.
    pub recoverability: Recoverability,
    /// Suggested next step.
    pub action: SuggestedAction,
    /// Extra non-secret context (instance id, installation id, field name).
    pub context: BTreeMap<String, String>,
}

impl ApiError {
    /// Build an error and fill the derived fields from the code.
    pub fn new(code: ApiErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            category: code.category(),
            message: scrub_text(message.into()),
            operation: None,
            recoverability: code.recoverability(),
            action: code.suggested_action(),
            context: BTreeMap::new(),
        }
    }

    /// Attach the operation id.
    #[must_use]
    pub fn with_operation(mut self, operation: OperationId) -> Self {
        self.operation = Some(operation);
        self
    }

    /// Attach one context key.
    #[must_use]
    pub fn with_context(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.context.insert(key.into(), value.into());
        self
    }

    /// Override the suggested action.
    #[must_use]
    pub const fn with_action(mut self, action: SuggestedAction) -> Self {
        self.action = action;
        self
    }

    /// Shorthand for a configuration failure.
    pub fn config(message: impl Into<String>) -> Self {
        Self::new(ApiErrorCode::ConfigInvalid, message)
    }

    /// Shorthand for an invalid request.
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ApiErrorCode::InvalidRequest, message)
    }

    /// Shorthand for an unsupported capability.
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(ApiErrorCode::Unsupported, message)
    }

    /// Shorthand for a missing object.
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ApiErrorCode::NotFound, message)
    }

    /// Shorthand for an integrity failure.
    pub fn integrity(message: impl Into<String>) -> Self {
        Self::new(ApiErrorCode::Integrity, message)
    }

    /// Shorthand for an internal invariant.
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ApiErrorCode::Internal, message)
    }

    /// Serializable summary for events. Drops the message body? No: the message is
    /// user-facing and scrubbed at the lower boundary, so it is safe to publish.
    pub fn summary(&self) -> ApiErrorSummary {
        ApiErrorSummary {
            code: self.code,
            category: self.category,
            message: self.message.clone(),
            recoverability: self.recoverability,
            action: self.action,
        }
    }
}

/// Strip query strings and URL userinfo from any http(s) URL embedded in a message.
///
/// Lower crates already avoid signed URLs in transfer errors, but a metadata or
/// installer message can still quote a repository URL that carried a token. A
/// provider token can also sit in the userinfo (`https://token@host`), so both
/// the query and the `user:password@` part are dropped. Neither is useful to the
/// user, so removing them is both safe and honest.
pub(crate) fn scrub_text(mut text: String) -> String {
    let mut out = String::with_capacity(text.len());
    while let Some(index) = text.find("http://").or_else(|| text.find("https://")) {
        let (before, rest) = text.split_at(index);
        out.push_str(before);
        let end = rest
            .find([' ', '\n', '\r', '\t', ')', ']', '"', '\''])
            .unwrap_or(rest.len());
        let url = &rest[..end];
        let url = url.split('?').next().unwrap_or(url);
        out.push_str(&strip_url_userinfo(url));
        text = rest[end..].to_owned();
    }
    out.push_str(&text);
    out
}

/// Drop `user:password@` from an embedded URL's authority.
///
/// Deliberately textual: a URL that fails to parse must not be an excuse to echo
/// the credentials it contains.
fn strip_url_userinfo(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    let authority_end = rest.find(['/', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let Some((_, host)) = authority.rsplit_once('@') else {
        return url.to_owned();
    };
    format!("{scheme}://{host}{}", &rest[authority_end..])
}

impl fmt::Display for ApiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for ApiError {}

/// Serializable error information carried by [`crate::LauncherEvent::Error`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiErrorSummary {
    /// Stable code.
    pub code: ApiErrorCode,
    /// Coarse category.
    pub category: ApiErrorCategory,
    /// User-facing message.
    pub message: String,
    /// Recoverability verdict.
    pub recoverability: Recoverability,
    /// Suggested next step.
    pub action: SuggestedAction,
}

impl From<launcher_db::DbError> for ApiError {
    fn from(error: launcher_db::DbError) -> Self {
        Self::new(ApiErrorCode::Database, error.to_string())
    }
}

impl From<launcher_storage::StorageError> for ApiError {
    fn from(error: launcher_storage::StorageError) -> Self {
        use launcher_storage::ErrorCategory;
        let code = match error.category() {
            ErrorCategory::Validation => ApiErrorCode::InvalidRequest,
            ErrorCategory::NotFound => ApiErrorCode::NotFound,
            ErrorCategory::Conflict | ErrorCategory::Locked => ApiErrorCode::Busy,
            ErrorCategory::Persistence => ApiErrorCode::Database,
            ErrorCategory::Filesystem => ApiErrorCode::Storage,
            ErrorCategory::Integrity => ApiErrorCode::Integrity,
            ErrorCategory::InsufficientSpace => ApiErrorCode::DiskFull,
            ErrorCategory::Unsupported => ApiErrorCode::Unsupported,
        };
        Self::new(code, error.to_string())
    }
}

impl From<launcher_download::TransportError> for ApiError {
    fn from(error: launcher_download::TransportError) -> Self {
        Self::new(ApiErrorCode::Network, error.to_string())
    }
}

impl From<launcher_download::DownloadError> for ApiError {
    fn from(error: launcher_download::DownloadError) -> Self {
        let code = match error.category() {
            launcher_download::ErrorCategory::InvalidInput => ApiErrorCode::InvalidRequest,
            launcher_download::ErrorCategory::Network
            | launcher_download::ErrorCategory::Redirect => ApiErrorCode::Network,
            launcher_download::ErrorCategory::Timeout => ApiErrorCode::Timeout,
            launcher_download::ErrorCategory::Authorization => ApiErrorCode::Authorization,
            launcher_download::ErrorCategory::NotFound => ApiErrorCode::NotFound,
            launcher_download::ErrorCategory::RateLimited
            | launcher_download::ErrorCategory::Busy => ApiErrorCode::Busy,
            launcher_download::ErrorCategory::Server => ApiErrorCode::Network,
            launcher_download::ErrorCategory::Disk => ApiErrorCode::DiskFull,
            launcher_download::ErrorCategory::Integrity => ApiErrorCode::Integrity,
            launcher_download::ErrorCategory::Cancelled => ApiErrorCode::Cancelled,
            launcher_download::ErrorCategory::Storage => ApiErrorCode::Storage,
            launcher_download::ErrorCategory::Internal => ApiErrorCode::Internal,
        };
        Self::new(code, error.to_string())
    }
}

impl From<launcher_metadata::MetadataError> for ApiError {
    fn from(error: launcher_metadata::MetadataError) -> Self {
        use launcher_metadata::MetadataError;
        let code = match error {
            MetadataError::UnknownVersion { .. } | MetadataError::UnknownGameVersion { .. } => {
                ApiErrorCode::NotFound
            }
            MetadataError::Network { .. }
            | MetadataError::Client { .. }
            | MetadataError::HttpStatus { .. }
            | MetadataError::RateLimited { .. } => ApiErrorCode::Network,
            MetadataError::Offline { .. } => ApiErrorCode::Offline,
            MetadataError::Schema { .. }
            | MetadataError::Parse { .. }
            | MetadataError::BodyNotUtf8 { .. }
            | MetadataError::BodyTooLarge { .. }
            | MetadataError::InvalidUrl { .. }
            | MetadataError::InvalidVersionId { .. }
            | MetadataError::AssetPath { .. }
            | MetadataError::InvalidAssetHash { .. }
            | MetadataError::InvalidIndexId { .. }
            | MetadataError::UnknownAsset { .. } => ApiErrorCode::InvalidRequest,
            MetadataError::Unsupported { .. } => ApiErrorCode::Unsupported,
            MetadataError::Cache { .. }
            | MetadataError::Zip { .. }
            | MetadataError::Archive { .. } => ApiErrorCode::Storage,
            MetadataError::NotFound { .. } => ApiErrorCode::NotFound,
            _ => ApiErrorCode::Network,
        };
        Self::new(code, error.to_string())
    }
}

impl From<launcher_resolver::ResolverError> for ApiError {
    fn from(error: launcher_resolver::ResolverError) -> Self {
        use launcher_resolver::ResolverError;
        let code = match &error {
            ResolverError::Coordinate { .. }
            | ResolverError::InvalidUrl { .. }
            | ResolverError::UnsupportedUrl { .. }
            | ResolverError::InvalidPath { .. }
            | ResolverError::Hash { .. }
            | ResolverError::MissingParent { .. }
            | ResolverError::Cycle { .. }
            | ResolverError::OverlayParentMismatch { .. }
            | ResolverError::InvalidStructure { .. } => ApiErrorCode::InvalidRequest,
            ResolverError::Asset { .. } => ApiErrorCode::Integrity,
            _ => ApiErrorCode::Integrity,
        };
        Self::new(code, error.to_string())
    }
}

impl From<launcher_install::InstallError> for ApiError {
    fn from(error: launcher_install::InstallError) -> Self {
        use launcher_install::{InstallError, InstallErrorCategory};
        let code = match &error {
            InstallError::ProcessorConsentRequired { .. } => ApiErrorCode::InstallConsentRequired,
            InstallError::Unsupported { .. } => ApiErrorCode::Unsupported,
            InstallError::InsufficientSpace { .. } => ApiErrorCode::DiskFull,
            InstallError::Integrity { .. } => ApiErrorCode::Integrity,
            InstallError::Cancelled => ApiErrorCode::Cancelled,
            InstallError::Processor(_) => ApiErrorCode::InstallProcessor,
            _ => match error.category() {
                InstallErrorCategory::Request => ApiErrorCode::InvalidRequest,
                InstallErrorCategory::Metadata => ApiErrorCode::Network,
                InstallErrorCategory::Resolver => ApiErrorCode::Integrity,
                InstallErrorCategory::Storage => ApiErrorCode::Storage,
                InstallErrorCategory::Download => ApiErrorCode::Network,
                InstallErrorCategory::Database => ApiErrorCode::Database,
                InstallErrorCategory::Instance => ApiErrorCode::InvalidRequest,
                InstallErrorCategory::Disk => ApiErrorCode::DiskFull,
                InstallErrorCategory::Integrity => ApiErrorCode::Integrity,
                InstallErrorCategory::Cancelled => ApiErrorCode::Cancelled,
                InstallErrorCategory::Unsupported => ApiErrorCode::Unsupported,
                InstallErrorCategory::Consent => ApiErrorCode::InstallConsentRequired,
                InstallErrorCategory::Internal => ApiErrorCode::Internal,
            },
        };
        Self::new(code, error.to_string())
    }
}

impl From<launcher_runtime::RuntimeError> for ApiError {
    fn from(error: launcher_runtime::RuntimeError) -> Self {
        use launcher_runtime::RuntimeError;
        let code = match &error {
            RuntimeError::UnsupportedPlatform { .. } => ApiErrorCode::JavaIncompatible,
            RuntimeError::NoCompatibleRuntime { .. } | RuntimeError::RuntimeNotFound { .. } => {
                ApiErrorCode::JavaMissing
            }
            RuntimeError::InvalidRuntime { .. } | RuntimeError::InvalidVersion { .. } => {
                ApiErrorCode::JavaIncompatible
            }
            RuntimeError::Selection { .. } => ApiErrorCode::JavaIncompatible,
            _ => ApiErrorCode::Network,
        };
        Self::new(code, error.to_string())
    }
}

impl From<launcher_launch::LaunchError> for ApiError {
    fn from(error: launcher_launch::LaunchError) -> Self {
        use launcher_launch::LaunchError;
        let code = match &error {
            LaunchError::NotReady { .. } => ApiErrorCode::InstanceNotReady,
            LaunchError::RuntimeTooOld { .. } | LaunchError::Runtime(_) => {
                ApiErrorCode::JavaIncompatible
            }
            LaunchError::ProcessNotFound { .. } => ApiErrorCode::ProcessNotFound,
            LaunchError::MissingFile { .. } => ApiErrorCode::Integrity,
            LaunchError::Cancelled => ApiErrorCode::Cancelled,
            LaunchError::BlockingConflict { .. } | LaunchError::UnsafeLibraryPath { .. } => {
                ApiErrorCode::Integrity
            }
            LaunchError::Storage(_) | LaunchError::Io { .. } => ApiErrorCode::Storage,
            LaunchError::Internal { .. } => ApiErrorCode::Internal,
            _ => ApiErrorCode::InvalidRequest,
        };
        Self::new(code, error.to_string())
    }
}

impl From<launcher_backup::BackupError> for ApiError {
    fn from(error: launcher_backup::BackupError) -> Self {
        let code = match error {
            launcher_backup::BackupError::BackupNotFound { .. } => ApiErrorCode::NotFound,
            launcher_backup::BackupError::BackupInUse { .. } => ApiErrorCode::BackupInUse,
            launcher_backup::BackupError::InvalidArchive { .. }
            | launcher_backup::BackupError::UnsafeEntry { .. }
            | launcher_backup::BackupError::ReservedEntry { .. } => ApiErrorCode::BackupInvalid,
            launcher_backup::BackupError::UnrecognizedImport { .. } => ApiErrorCode::InvalidRequest,
            launcher_backup::BackupError::TargetExists { .. } => ApiErrorCode::AlreadyExists,
            _ => ApiErrorCode::Storage,
        };
        Self::new(code, error.to_string())
    }
}

impl From<launcher_diagnostics::DiagnosticsError> for ApiError {
    fn from(error: launcher_diagnostics::DiagnosticsError) -> Self {
        Self::new(ApiErrorCode::Diagnostics, error.to_string())
    }
}

impl From<minecraft_auth::AuthError> for ApiError {
    fn from(error: minecraft_auth::AuthError) -> Self {
        use minecraft_auth::AuthError;
        let code = match &error {
            AuthError::AccountNotFound(_) => ApiErrorCode::NotFound,
            AuthError::ProviderNotFound(_) => ApiErrorCode::MicrosoftNotConfigured,
            AuthError::ProviderUnsupported(_) => ApiErrorCode::Unsupported,
            AuthError::Configuration(_) => ApiErrorCode::ConfigInvalid,
            AuthError::InvalidCredentials | AuthError::TokenExpired => ApiErrorCode::Authentication,
            AuthError::EntitlementMissing => ApiErrorCode::Authorization,
            AuthError::Network(_) => ApiErrorCode::Network,
            AuthError::Storage(_) => ApiErrorCode::Storage,
            AuthError::InvalidProfile(_) => ApiErrorCode::InvalidRequest,
            _ => ApiErrorCode::Authentication,
        };
        Self::new(code, error.to_string())
    }
}

impl From<launcher_utils::UtilsError> for ApiError {
    fn from(error: launcher_utils::UtilsError) -> Self {
        let code = match error {
            launcher_utils::UtilsError::Path { .. } => ApiErrorCode::InvalidRequest,
            launcher_utils::UtilsError::Io { .. } => ApiErrorCode::Storage,
            launcher_utils::UtilsError::Lock { .. } => ApiErrorCode::Busy,
            _ => ApiErrorCode::Internal,
        };
        Self::new(code, error.to_string())
    }
}

impl From<launcher_core::InstanceError> for ApiError {
    fn from(error: launcher_core::InstanceError) -> Self {
        use launcher_core::InstanceError;
        let code = match &error {
            InstanceError::NotFound { .. } => ApiErrorCode::NotFound,
            InstanceError::AlreadyExists { .. } => ApiErrorCode::AlreadyExists,
            InstanceError::Busy { .. } => ApiErrorCode::Busy,
            InstanceError::InvalidId(_)
            | InstanceError::InvalidName(_)
            | InstanceError::InvalidRequest(_)
            | InstanceError::Manifest { .. }
            | InstanceError::State { .. }
            | InstanceError::UnsafePath { .. }
            | InstanceError::InvalidSettings(_) => ApiErrorCode::InvalidRequest,
            InstanceError::Database(_) => ApiErrorCode::Database,
            InstanceError::Corrupt { .. } => ApiErrorCode::Integrity,
            InstanceError::Io { .. } | InstanceError::Utils(_) => ApiErrorCode::Storage,
            _ => ApiErrorCode::Internal,
        };
        Self::new(code, error.to_string())
    }
}

impl From<launcher_core::IdError> for ApiError {
    fn from(error: launcher_core::IdError) -> Self {
        Self::new(ApiErrorCode::InvalidRequest, error.to_string())
    }
}

impl From<std::io::Error> for ApiError {
    fn from(error: std::io::Error) -> Self {
        Self::new(ApiErrorCode::Storage, error.to_string())
    }
}

impl From<serde_json::Error> for ApiError {
    fn from(error: serde_json::Error) -> Self {
        Self::new(ApiErrorCode::InvalidRequest, error.to_string())
    }
}

impl From<tokio::task::JoinError> for ApiError {
    fn from(error: tokio::task::JoinError) -> Self {
        Self::new(ApiErrorCode::Internal, error.to_string())
    }
}

impl From<pack_workflow::WorkflowError> for ApiError {
    fn from(error: pack_workflow::WorkflowError) -> Self {
        use pack_workflow::WorkflowError;
        let code = match &error {
            WorkflowError::AmbiguousFormat { .. }
            | WorkflowError::UnrecognizedFormat { .. }
            | WorkflowError::UnregisteredFormat { .. } => ApiErrorCode::PackFormat,
            WorkflowError::StagingRequired { .. }
            | WorkflowError::InvalidInput { .. }
            | WorkflowError::PackMismatch { .. }
            | WorkflowError::InconsistentRemote { .. }
            | WorkflowError::LockDigestMismatch { .. }
            | WorkflowError::DraftRelease { .. } => ApiErrorCode::InvalidRequest,
            WorkflowError::MissingPackLink { .. } | WorkflowError::MissingInstalledState { .. } => {
                ApiErrorCode::NotFound
            }
            WorkflowError::ConflictsPending { .. } => ApiErrorCode::PackConflict,
            WorkflowError::StalePlan { .. } => ApiErrorCode::Busy,
            WorkflowError::NoRollback { .. } => ApiErrorCode::NotFound,
            WorkflowError::Cancelled => ApiErrorCode::Cancelled,
            WorkflowError::RuntimeChangeRequiresReinstall { .. } => ApiErrorCode::InvalidRequest,
            WorkflowError::MissingContent { .. } => ApiErrorCode::Integrity,
            WorkflowError::LockVerify { .. } => ApiErrorCode::Integrity,
            WorkflowError::Io { .. } => ApiErrorCode::Storage,
            WorkflowError::Json(_) | WorkflowError::Lock(_) => ApiErrorCode::InvalidRequest,
            WorkflowError::Pack(_) | WorkflowError::Format(_) => ApiErrorCode::PackFormat,
            WorkflowError::Install(error) => match error {
                pack_install::PackInstallError::Cancelled => ApiErrorCode::Cancelled,
                pack_install::PackInstallError::InsufficientDiskSpace { .. } => {
                    ApiErrorCode::DiskFull
                }
                pack_install::PackInstallError::DistributionDenied { .. }
                | pack_install::PackInstallError::LossRejected { .. } => ApiErrorCode::PackConflict,
                pack_install::PackInstallError::MissingProvider { .. }
                | pack_install::PackInstallError::Provider(_)
                | pack_install::PackInstallError::Download(_)
                | pack_install::PackInstallError::DownloadTaskFailed { .. } => {
                    ApiErrorCode::Network
                }
                pack_install::PackInstallError::Storage(_)
                | pack_install::PackInstallError::Io { .. } => ApiErrorCode::Storage,
                pack_install::PackInstallError::Database(_) => ApiErrorCode::Database,
                pack_install::PackInstallError::Instance(_) => ApiErrorCode::InvalidRequest,
                pack_install::PackInstallError::Install(_) => ApiErrorCode::InstallProcessor,
                pack_install::PackInstallError::Pack(_)
                | pack_install::PackInstallError::InvalidLock { .. } => ApiErrorCode::Integrity,
                pack_install::PackInstallError::Json(_) => ApiErrorCode::InvalidRequest,
                _ => ApiErrorCode::InvalidRequest,
            },
            WorkflowError::Instance(_) => ApiErrorCode::InvalidRequest,
            WorkflowError::Provider(_) | WorkflowError::Registry(_) => ApiErrorCode::Network,
            WorkflowError::Repository(_) => ApiErrorCode::PackPublish,
            WorkflowError::Git(_) => ApiErrorCode::Network,
            WorkflowError::Download(_) => ApiErrorCode::Network,
            WorkflowError::Storage(_) => ApiErrorCode::Storage,
            WorkflowError::Database(_) => ApiErrorCode::Database,
            WorkflowError::Sync(_) => ApiErrorCode::PackConflict,
            WorkflowError::Diff(_) => ApiErrorCode::Internal,
            WorkflowError::Utils(_) => ApiErrorCode::Storage,
            WorkflowError::Boundary { .. } => ApiErrorCode::Internal,
            _ => ApiErrorCode::Internal,
        };
        Self::new(code, error.to_string())
    }
}

impl From<pack_publish::PublishError> for ApiError {
    fn from(error: pack_publish::PublishError) -> Self {
        use pack_publish::PublishError;
        let code = match &error {
            PublishError::RepositoryNotFound { .. } => ApiErrorCode::NotFound,
            PublishError::BranchMissing { .. } => ApiErrorCode::NotFound,
            PublishError::StaleBase { .. } => ApiErrorCode::PackPublish,
            PublishError::Repository(_) => ApiErrorCode::PackPublish,
            PublishError::Provider { .. } => ApiErrorCode::Network,
            PublishError::Config { .. }
            | PublishError::UnsafePath { .. }
            | PublishError::TooManyEntries { .. }
            | PublishError::Encode { .. } => ApiErrorCode::InvalidRequest,
            PublishError::Unmatched { .. }
            | PublishError::ConsentRequired { .. }
            | PublishError::NotReady { .. } => ApiErrorCode::PackConflict,
            PublishError::FileTooLarge { .. }
            | PublishError::TotalTooLarge { .. }
            | PublishError::EmbeddedTooLarge { .. } => ApiErrorCode::DiskFull,
            PublishError::SecretDetected { .. } => ApiErrorCode::PackTrust,
            PublishError::ProviderMismatch { .. } => ApiErrorCode::Integrity,
            PublishError::Io { .. } => ApiErrorCode::Storage,
            PublishError::Git(_) => ApiErrorCode::Network,
            PublishError::Pack(_) => ApiErrorCode::PackFormat,
            PublishError::Lock(_) => ApiErrorCode::Integrity,
            _ => ApiErrorCode::Internal,
        };
        Self::new(code, error.to_string())
    }
}

impl From<repository_api::RepositoryError> for ApiError {
    fn from(error: repository_api::RepositoryError) -> Self {
        use repository_api::RepositoryError;
        let code = match &error {
            RepositoryError::AuthRequired { .. } => ApiErrorCode::Authentication,
            RepositoryError::AuthDenied { .. } => ApiErrorCode::Authorization,
            RepositoryError::NotFound { .. } => ApiErrorCode::NotFound,
            RepositoryError::RateLimited { .. } => ApiErrorCode::Busy,
            RepositoryError::Conflict { .. } => ApiErrorCode::PackPublish,
            RepositoryError::Validation { .. } => ApiErrorCode::InvalidRequest,
            RepositoryError::Network { .. } => ApiErrorCode::Network,
            RepositoryError::Parse { .. } => ApiErrorCode::Internal,
            RepositoryError::Unsupported { .. } => ApiErrorCode::Unsupported,
            _ => ApiErrorCode::Network,
        };
        Self::new(code, error.to_string())
    }
}

impl From<pack_resolver::ProviderError> for ApiError {
    fn from(error: pack_resolver::ProviderError) -> Self {
        use pack_resolver::ProviderError;
        let code = match &error {
            ProviderError::AuthRequired { .. } => ApiErrorCode::Authentication,
            ProviderError::RateLimited { .. } => ApiErrorCode::Busy,
            ProviderError::NotFound { .. } => ApiErrorCode::NotFound,
            ProviderError::DistributionDenied { .. } => ApiErrorCode::PackTrust,
            ProviderError::Network { .. } | ProviderError::InvalidResponse { .. } => {
                ApiErrorCode::Network
            }
            ProviderError::Unsupported { .. } => ApiErrorCode::Unsupported,
            _ => ApiErrorCode::Network,
        };
        Self::new(code, error.to_string())
    }
}

impl From<pack_security::SecurityError> for ApiError {
    fn from(error: pack_security::SecurityError) -> Self {
        use pack_security::SecurityError;
        let code = match &error {
            SecurityError::ArchiveRejected { .. }
            | SecurityError::Trust(_)
            | SecurityError::Signature(_) => ApiErrorCode::PackTrust,
            SecurityError::SizeMismatch { .. } | SecurityError::EntryRead { .. } => {
                ApiErrorCode::Integrity
            }
            SecurityError::NotAFile { .. } | SecurityError::Io { .. } => ApiErrorCode::Storage,
            SecurityError::Zip { .. } => ApiErrorCode::PackFormat,
            SecurityError::Cancelled => ApiErrorCode::Cancelled,
            SecurityError::Path(_) => ApiErrorCode::InvalidRequest,
        };
        Self::new(code, error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_messages_drop_url_queries() {
        let error = ApiError::new(
            ApiErrorCode::Network,
            "fetch https://example.com/file?token=secret failed",
        );
        assert!(!error.message.contains("token"));
        assert!(error.message.contains("https://example.com/file"));
    }

    #[test]
    fn error_messages_drop_url_userinfo() {
        let error = ApiError::new(
            ApiErrorCode::Network,
            "fetch https://alice:s3cr3t-token@example.com/file failed",
        );
        assert!(!error.message.contains("alice"), "{}", error.message);
        assert!(!error.message.contains("s3cr3t-token"), "{}", error.message);
        assert!(
            error.message.contains("https://example.com/file"),
            "{}",
            error.message
        );
    }

    #[test]
    fn error_messages_drop_userinfo_from_a_malformed_url() {
        let error = ApiError::new(
            ApiErrorCode::Network,
            "proxy https://alice:s3cr3t-token@[::1 failed",
        );
        assert!(!error.message.contains("alice"), "{}", error.message);
        assert!(!error.message.contains("s3cr3t-token"), "{}", error.message);
        assert!(error.message.contains("https://[::1"), "{}", error.message);
    }

    #[test]
    fn scrub_keeps_ordinary_text() {
        assert_eq!(scrub_text("plain message".to_owned()), "plain message");
    }
}
