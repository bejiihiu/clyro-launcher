//! Embedded database layer.
//!
//! Owns the SQLite schema, forward-only versioned migrations and the repository types used
//! by storage, downloads, the installation engine, diagnostics and the API facade. No other
//! crate talks to SQLite directly.
//!
//! # Shape
//!
//! [`Database`] is a cheap-to-clone handle around one connection. Async code calls
//! [`Database::call`] or [`Database::transaction`]; both hop to the blocking pool with an
//! owned mutex guard, so a lock is never held across an `.await`. WAL, `foreign_keys=ON`,
//! a 5 s busy timeout and `synchronous=NORMAL` are set on every connection.
//!
//! # Schema
//!
//! | area | tables |
//! |---|---|
//! | instances | `instances`, `instance_installations`, `instance_settings` |
//! | storage | `artifacts`, `artifact_references`, `artifact_verifications`, `storage_roots`, `storage_migrations` |
//! | downloads | `download_tasks`, `download_sessions` |
//! | runtimes | `runtimes`, `runtime_references` |
//! | install journal | `installations`, `installation_steps`, `installation_transactions` |
//! | maintenance | `metadata_cache`, `gc_jobs`, `backup_jobs` |
//! | modpacks | `packs`, `pack_releases`, `pack_installs`, `pack_sync_states`, `pack_repositories` |
//! | migrations | `schema_migrations` |
//!
//! Rules baked into the DDL: TEXT ids, INTEGER Unix timestamps, JSON only as opaque TEXT
//! payloads, no binary blobs, `STRICT` tables, real foreign keys with explicit cascade
//! actions, unique `(hash_algorithm, hash)` on artifacts, unique reference tuples and a
//! partial unique index that allows one running GC job at a time.
//!
//! # Migrations
//!
//! Migrations live in `migrations/*.sql`, are compiled into the binary and applied by a
//! small runner that records `(version, name, checksum, applied_at)` in `schema_migrations`.
//! Every run is one `IMMEDIATE` transaction. Re-opening an up-to-date file is a no-op; a
//! checksum mismatch (edited released migration) or a file from a newer build is rejected
//! instead of being executed.
//!
//! # Example
//!
//! ```no_run
//! use launcher_db::{Database, InstanceRecord, InstanceState};
//!
//! # async fn run() -> Result<(), launcher_db::DbError> {
//! let db = Database::open("launcher.db")?;
//! let instances = db.instances();
//!
//! instances
//!     .insert(&InstanceRecord {
//!         id: "survival".to_owned(),
//!         name: "Survival".to_owned(),
//!         game_version: "1.21.1".to_owned(),
//!         game_channel: "release".to_owned(),
//!         loader_id: Some("fabric".to_owned()),
//!         loader_version: Some("0.16.9".to_owned()),
//!         state: InstanceState::Created,
//!         generation: 0,
//!         created_at: 0,
//!         updated_at: 0,
//!         last_played_at: None,
//!     })
//!     .await?;
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod database;
mod error;
mod migrate;
mod model;
mod repo;

pub use database::Database;
pub use error::DbError;
pub use migrate::{AppliedMigration, supported_version};

pub use model::{
    ArtifactRecord, ArtifactReferenceRecord, ArtifactVerificationRecord, BackupJobRecord,
    BackupKind, DownloadPriority, DownloadSessionRecord, DownloadSessionState, DownloadState,
    DownloadTaskRecord, FilePolicy, GcJobKind, GcJobRecord, InstallationRecord, InstallationState,
    InstallationStepKind, InstallationStepRecord, InstallationStepState,
    InstallationTransactionRecord, InstallationTransactionState, InstanceInstallationRecord,
    InstanceRecord, InstanceSettingRecord, InstanceState, JobState, MetadataCacheRecord,
    PackChannel, PackInstallMode, PackInstallRecord, PackInstallState, PackRecord,
    PackReleaseRecord, PackRepositoryRecord, PackSourceType, PackSyncStateRecord,
    RepositoryProviderKind, RuntimeImageType, RuntimeRecord, RuntimeReferenceRecord, RuntimeSource,
    StorageCategory, StorageMigrationRecord, StorageMigrationState, StorageRootRecord, SyncState,
    VerificationStatus,
};

pub use repo::{
    ArtifactReferences, ArtifactVerifications, Artifacts, BackupJobs, DownloadSessions,
    DownloadTasks, GcJobs, InstallationSteps, InstallationTransactions, Installations,
    InstanceInstallations, InstanceSettings, Instances, MetadataCache, PackInstalls, PackReleases,
    PackRepositories, PackSyncStates, Packs, RuntimeReferences, Runtimes, StorageMigrations,
    StorageRoots,
};
