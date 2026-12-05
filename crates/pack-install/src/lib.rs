//! Modpack installation.
//!
//! Turns a resolved pack and its lockfile into launcher install work, layers the
//! pack's overrides on top and commits the result as one transactional operation.
//! Reuses the launcher downloader and content store instead of its own copies.
//!
//! # Pipeline
//!
//! ```text
//! PackInstallRequest
//!   ├── providers resolve every included artifact to a URL or local file
//!   ├── PackInstallPlan (pure, deterministic, preflighted)
//!   ├── BaseInstaller -> launcher-install engine (base Minecraft + loader)
//!   ├── DownloadManager / CasStore (verify external hashes, compute SHA-256)
//!   ├── finalize_lock (draft only) or validate_lock (final)
//!   ├── StagingRun (materialize into state/pack/staging)
//!   ├── commit + rollback descriptor
//!   └── pack/release/install rows + installed-pack/base-manifest state
//! ```
//!
//! # Boundaries
//!
//! - Minecraft and loader installation stay in `launcher-install`;
//! - transfers stay in `launcher-download`;
//! - content addressing and instance materialization stay in `launcher-storage`;
//! - provider transport stays in the provider crates.
//!
//! A draft lock is never trusted as final: external hashes verify the bytes,
//! SHA-256 is computed from the downloaded file, and only then does
//! [`pack_core::finalize_lock`] produce the installed lock. A final lock is
//! validated and its files are verified instead.
//!
//! Cancellation, a fetch error or a commit conflict restores every file moved
//! before the failure and leaves no installed pack row behind.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod error;
pub mod installer;
pub mod local;
pub mod options;
pub mod plan;
pub mod stage;

pub use error::PackInstallError;
pub use installer::{
    BaseFile, BaseInstallOutcome, BaseInstaller, EngineBaseInstaller, InstalledArtifact,
    InstalledOverride, InstalledPackState, PackBaseManifest, PackInstallEvent, PackInstallOutcome,
    PackInstaller,
};
pub use options::{PackInstallConfirmations, PackInstallOptions};
pub use plan::{
    OverrideRoots, OverrideScope, PLAN_SCHEMA_VERSION, PackInstallPlan, PackInstallRequest,
    PackInstallStep, PackInstallWarning, PackInstallWarningCode, PackSkipReason, PackSources,
    PlannedOverride, PlannedPackArtifact, provider_name, target_set,
};
pub use stage::{PackRollbackDescriptor, PackRollbackEntry, StagingRun, rollback_all_pending};
