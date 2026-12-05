//! Backup, restore and instance import/export.
//!
//! Produces and consumes validated archives, keeps backups consistent with the
//! instance manifest and never leaves a half-written instance behind after a
//! failed restore.
//!
//! # Layout
//!
//! ```text
//! backups/
//!   <instance-id>/
//!     <backup-id>.zip
//! ```
//!
//! Each archive is a ZIP with `backup.json` at the root and instance-relative
//! payload paths. A portable export uses `instance-export.json` instead and can
//! reference omitted jars by SHA-256. Both readers go through the shared path,
//! duplicate, symlink and bomb gates before writing anything.
//!
//! # Example
//!
//! ```no_run
//! use std::sync::Arc;
//! use launcher_backup::{BackupManager, BackupRequest, NoopObserver, BackupScope};
//! use launcher_db::Database;
//!
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! let database = Database::open("launcher.db")?;
//! let manager = BackupManager::new(database, "backups", "1.0.0")?;
//! let instance = launcher_core::InstanceManifest::from_json_slice(
//!     &std::fs::read("instances/survival/instance.json")?,
//! )?;
//! let summary = manager
//!     .create(
//!         std::path::Path::new("instances/survival"),
//!         &instance,
//!         BackupRequest { scope: BackupScope::Full, overwrite: false },
//!         Arc::new(NoopObserver),
//!     )
//!     .await?;
//! println!("wrote {}", summary.path.display());
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod archive;
pub mod backup;
pub mod error;
pub mod export;
pub mod import;
pub mod scope;
pub mod world;

pub use archive::{
    ArchiveCreateRequest, ArchiveFile, BACKUP_MANIFEST_FILE, BACKUP_SCHEMA_VERSION, BackupManifest,
    BackupObserver, BackupPhase, BackupProgress, BackupRuntime, BackupVerification, ExtractReport,
    MAX_MANIFEST_BYTES, NoopObserver, VerifyProblem, VerifyProblemKind, create_archive,
    extract_backup, read_backup_manifest, verify_backup,
};
pub use backup::{
    BackupManager, BackupRequest, BackupSummary, DEFAULT_KEEP_LATEST, RestoreDestination,
    RestoreReport, RetentionPlan, RetentionPolicy, RetentionReport, plan_retention,
};
pub use error::{BackupError, Result};
pub use export::{
    ArtifactKind, EXPORT_MANIFEST_FILE, EXPORT_SCHEMA_VERSION, ExportArtifact, ExportLoss,
    ExportMode, ExportReport, ExportRequest, InstanceExport, LossReason, MAX_EXPORT_MANIFEST_BYTES,
    export_instance, read_export_manifest,
};
pub use import::{
    FileClass, ImportExclusion, ImportExclusionReason, ImportKind, ImportReport, ImportRequest,
    detect, import, import_instance,
};
pub use scope::{
    BackupScope, DEFAULT_EXCLUDES, ScopeEstimate, ScopeRules, ScopeSelection, SelectedFile,
    SkipReason, SkippedFile, default_excludes, estimate, select_files,
};
pub use world::{
    WorldRestoreReport, manifest_targets_world, restore_world, validate_world_name,
    world_from_manifest, world_scope,
};
