//! Installation engine.
//!
//! Turns a resolved installation into a plan, downloads and verifies artifacts,
//! extracts natives, runs loader processors under an explicit policy and commits
//! the result transactionally. Loader-specific behaviour lives in adapters.
//!
//! # Pipeline
//!
//! ```text
//! InstallRequest
//!   ├── resolve Mojang metadata (game version + asset index)
//!   ├── adapter.resolve (vanilla today, loaders through the registry)
//!   ├── resolver (classpath, natives, assets)
//!   ├── adapter.plan  -> serializable InstallPlan
//!   ├── disk preflight
//!   ├── download/verify/extract steps (resumable, cancellable)
//!   └── storage transaction -> one immutable generation -> ready
//! ```
//!
//! The plan is the contract between planning and execution. It is persisted in
//! `installations.plan_json` and every step has its own `installation_steps`
//! row, so a restart can recover, resume or roll back without resolving metadata
//! again. Verified files are never fetched twice.
//!
//! # Example
//!
//! ```no_run
//! use std::sync::Arc;
//! use launcher_db::Database;
//! use launcher_download::{DownloadManager, DownloadManagerConfig};
//! use launcher_install::{InstallEngine, InstallRequest, LoaderRegistry};
//! use launcher_metadata::{MojangConfig, MojangMetadata};
//! use launcher_storage::LocalStorage;
//!
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! let database = Database::open("launcher.db")?;
//! let storage = LocalStorage::open("data", database.clone()).await?;
//! let metadata = Arc::new(MojangMetadata::new(database.clone(), MojangConfig::default())?);
//! let downloads = DownloadManager::open(DownloadManagerConfig::default(), database.clone()).await?;
//! let instances = launcher_core::InstanceManager::new(database.clone(), "data");
//!
//! let engine = InstallEngine::new(
//!     storage,
//!     downloads,
//!     metadata,
//!     instances,
//!     LoaderRegistry::default(),
//! );
//! let _ = engine;
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod adapter;
pub mod assets;
pub mod engine;
pub mod error;
pub mod events;
pub mod fabric;
pub mod forge;
mod loader_profile;
pub mod neoforge;
pub mod plan;
pub mod processor;
pub mod quilt;
pub mod request;
pub mod vanilla;

pub use adapter::{
    InstallerContext, LoaderAdapter, LoaderOverlayDocument, LoaderRegistry, PlanContext,
    ResolvedLoader,
};
pub use assets::{PlanAssetLayout, PlannedAssetRef, PlannedAssets};
pub use engine::{
    DEFAULT_RESERVE_BYTES, InstallEngine, InstallOutcome, InstallationRecovery, RecoveryActionKind,
};
pub use error::{InstallError, InstallErrorCategory};
pub use events::{CancelToken, InstallEvent};
pub use fabric::FabricAdapter;
pub use forge::ForgeAdapter;
pub use neoforge::NeoForgeAdapter;
pub use plan::{
    ArtifactRole, ExtractSpec, GameRef, InstallPlan, InstallStep, InstalledState, LoaderRef,
    PlanCategory, PlanExecution, PlanPriority, PlannedArtifact, PlannedEmbeddedLibrary,
    PlannedHash, PlannedInstaller, PlannedLogging, PlannedProfile, PlannedRuntime, PlannedSidecar,
    ProcessorConsent, ProfileKind, ProfileRef, RuntimeLogging, RuntimeProfile,
};
pub use processor::{
    DEFAULT_MAX_OUTPUT_BYTES, DEFAULT_MAX_RUNTIME, DEFAULT_PROCESSOR_REPOSITORIES, ProcessOutcome,
    ProcessRequest, ProcessRunner, ProcessText, ProcessorDenied, ProcessorEngine, ProcessorError,
    ProcessorInput, ProcessorPolicy, ProcessorReport, ProcessorReportOutput, ProcessorStep,
    ProcessorStepStatus, SystemProcessRunner,
};
pub use quilt::QuiltAdapter;
pub use request::{InstallOptions, InstallRequest, InstallSide, LoaderRequest, RuntimePreference};
pub use vanilla::VanillaAdapter;
