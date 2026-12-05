//! End-to-end modpack workflows.
//!
//! This crate is the orchestration layer above the pack island:
//!
//! - [`registry`] probes every format adapter, keeps the evidence and refuses to
//!   guess when two formats tie;
//! - [`import`] produces a review (cost, unresolved provider files, loss and
//!   trust) and installs through `pack-install`;
//! - [`remote`] resolves a channel pointer to an immutable tag/commit and reads
//!   `pack.toml` / `pack.lock.json` from it;
//! - [`update`] compares the installed base, the local directory and the remote
//!   release, then applies the three-way plan transactionally;
//! - [`fetcher`] is the real `pack-sync` content seam: provider registry plus
//!   download manager plus CAS;
//! - [`source`] acquires a pack from a path, an HTTP(S) URL or a Git repository
//!   and hands the result to the same review/install flow.
//!
//! Format parsing, HTTP transports, installation and sync execution stay in
//! their own crates. The workflow only composes them.
//!
//! ```no_run
//! use pack_workflow::registry::ImporterRegistry;
//!
//! # async fn run(input: pack_format_api::ImportInput) -> Result<(), pack_workflow::WorkflowError> {
//! let registry = ImporterRegistry::new();
//! let imported = registry.import_best(&input).await?;
//! # let _ = imported;
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod error;
pub mod fetcher;
pub mod import;
pub mod registry;
pub mod remote;
pub mod source;
pub mod update;

pub use error::WorkflowError;
pub use fetcher::ProviderContentFetcher;
pub use import::{
    ImportLoss, ImportProvenance, ImportReview, ImportTrust, ImportWorkflow, InstallTarget,
    RemoteProvenance, ReviewOptions, UnresolvedProviderFile, needs_providers,
};
pub use registry::{BestImport, FormatRegistry, ImporterRegistry};
pub use remote::{GitPackRemote, PackRemote, RemoteSelector, RepositoryRemote, ResolvedRemote};
pub use source::{
    CleanupGuard, GitSelector, ImportSource, MAX_SOURCE_BYTES, PreparedImport, SourceKind,
    SourceProvenance, SourceReview,
};
pub use update::{
    PackHistoryEntry, PackStateHistory, RollbackOptions, UpdateCheckRequest, UpdateOutcome,
    UpdatePlan, UpdateReview, UpdateWorkflow, installed_state_path, pack_state_dir,
};
