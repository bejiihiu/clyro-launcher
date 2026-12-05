//! Public launcher facade.
//!
//! The only crate the desktop UI is allowed to call. Wraps the instance, storage,
//! download, install, launch, backup, diagnostics and auth layers behind stable
//! types and a typed event stream; long work runs on tokio and reports progress as
//! events, not as callbacks into the UI.
//!
//! # Shape
//!
//! [`Launcher::open`] builds every service, runs startup recovery and starts the
//! event pumps. Commands live on `Launcher` in the per-area modules:
//!
//! - [`instance`] - create/clone/move/delete, install, repair, launch, process control
//! - [`downloads`] - queue control and limits
//! - [`metadata`] - Minecraft, loader and Java catalogs
//! - [`storage`] - roots, GC, integrity, relocation, backups, export/import
//! - [`accounts`] - Microsoft/offline accounts, sessions without tokens
//! - [`diagnostics`] - log tail, metrics, support bundle
//!
//! # Events
//!
//! [`Launcher::subscribe`] returns one [`events::LauncherEvent`] stream that merges
//! the lower crates' typed streams and stamps an operation id on every event. Progress
//! is throttled by [`events::ProgressThrottle`].
//!
//! # Secrets
//!
//! No event, error or DTO exposes an access token, an authorization header or a URL
//! with a signed query string. Tokens stay in `minecraft-auth`'s credential store and
//! reach the game only through the launch plan's redacted argv.
//!
//! # Modpacks
//!
//! [`modpack`] exposes the full pack surface: aggregated catalog search, import
//! detection and review, install, export, update/sync/rollback, publish and fork,
//! plus local validation and a trust report. Providers, format adapters and
//! repository clients are built once by [`Launcher::open`].

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod accounts;
pub mod config;
pub mod content;
pub mod diagnostics;
pub mod downloads;
pub mod error;
pub mod events;
pub mod instance;
pub mod launcher;
pub mod metadata;
pub mod modpack;
pub mod storage;

pub use accounts::{AccountInfo, SessionInfo};
pub use config::{
    ConcurrencyConfig, JavaConfig, LauncherConfig, ModpackConfig, NetworkConfig, NetworkSetting,
    NetworkSettings, NetworkUpdate, ServicesConfig,
};
pub use content::{
    AddContentOutcome, AddContentRequest, AddContentUrlOutcome, AddContentUrlRequest,
    CheckContentUpdatesRequest, ContentCurseForgeRef, ContentItem, ContentKind, ContentTrust,
    ContentUpdateInfo, ContentUpdateStatus, WorldBackupInfo, WorldInfo, WorldRestoreOutcome,
    classify_content,
};
pub use downloads::{DownloadLimits, DownloadRequest};
pub use error::{
    ApiError, ApiErrorCategory, ApiErrorCode, ApiErrorSummary, Recoverability, SuggestedAction,
};
pub use events::{
    AccountEvent, DiagnosticLevel, DownloadEventView, DownloadPriorityView, LauncherEvent,
    MIN_PROGRESS_DELTA, MIN_PROGRESS_INTERVAL, MaintenancePhase, MetadataResource, PackEventView,
    PackStage, ProcessEventView, ProgressThrottle, RuntimeEventView,
};
pub use instance::{
    CloneInstanceRequest, Confirm, CreateInstanceRequest, InstallationInfo, InstallationStage,
    LaunchOptions, MoveInstanceRequest, ProcessLogLine, UpdateInstanceRequest,
};
pub use launcher::{EVENT_BUFFER, Launcher, StartupReport};
pub use metadata::{
    JavaCheckInfo, JavaInstallRequest, JavaRuntimeInfo, JavaSelectionInfo, JavaVendor,
    LoaderCatalog, LoaderVersionInfo,
};
pub use modpack::{
    PackArchiveLimits, PackArchiveSummary, PackConflict, PackCurseForgeAssignment, PackDetection,
    PackDetectionEvidence, PackDetections, PackDistributionWarning, PackExportOptions,
    PackExportResult, PackForkComparison, PackForkOutcome, PackForkRequest, PackFormatLoss,
    PackImportLoss, PackImportReview, PackImportTrust, PackInstallPackRequest, PackInstallResult,
    PackLossEntry, PackProject, PackProjectVersion, PackProviderFailure, PackPublishPreview,
    PackPublishRepository, PackPublishRequest, PackPublished, PackRemoteLink, PackReviewOptions,
    PackRollbackRequest, PackSearchRequest, PackSearchResults, PackSourceTrust, PackSyncRequest,
    PackSyncResult, PackTag, PackTagKind, PackTagRequest, PackTags, PackTrustReport,
    PackUnmatchedDecision, PackUnmatchedFile, PackUnresolvedFile, PackUpdateReview, PackValidation,
    PackVersionDependency, PackVersionFile,
};
pub use storage::{
    AddStorageRootRequest, BackupInfo, BackupRetentionRequest, CreateBackupRequest,
    ExportInstanceRequest, ExportLossInfo, ExportOutcome, ImportExclusionInfo,
    ImportInstanceRequest, ImportOutcome, RelocateRequest, RelocationOutcome, RestoreBackupRequest,
    RestoreOutcome, RestoreTarget, StorageRootInfo, UpdateStorageRootRequest,
};

// Lower-layer types that the UI intentionally passes back to the facade.
pub use launcher_backup::{BackupScope, BackupVerification, ExportMode, RetentionReport};
pub use launcher_core::{
    GameChannel, InstallationId, InstanceId, InstanceManifest, InstanceState, InstanceStatus,
    InstanceSummary, LoaderId, LoaderSpec, MemorySpec, RuntimeSpec, ValidationReport,
    WindowSettings,
};
pub use launcher_db::StorageCategory;
pub use launcher_diagnostics::bundle::BundleReport;
pub use launcher_diagnostics::metrics::MetricsSnapshot;
pub use launcher_download::{DownloadProgress, DownloadState, DownloadStats};
pub use launcher_install::{
    CancelToken, GameRef, InstallEvent, InstallOptions, InstallRequest, InstallSide, LoaderRequest,
    ProcessorConsent, RuntimePreference,
};
pub use launcher_launch::{GcProfile, ProcessId, ProcessRecord};
pub use launcher_metadata::{
    LoaderChannel, VersionId, VersionManifest, VersionSummary, VersionType,
};
pub use launcher_runtime::RuntimeRequirement;
pub use launcher_storage::{
    GcPlan, GcReport, IntegrityReport, RelocationPlan, RetentionPolicy as GcRetentionPolicy,
    StorageRoot,
};
pub use minecraft_auth::DeviceCodePrompt;
