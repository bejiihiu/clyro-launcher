//! Three-way pack synchronization.
//!
//! The crate reconciles three states of an instance:
//!
//! - **base** - the release that is currently installed;
//! - **local** - the instance directory as it looks now;
//! - **remote** - the release the user wants to move to.
//!
//! The workflow is: [`snapshot`] both sides, compile a [`policy`], build a
//! [`plan::plan`], show the [`report`], then hand the plan to [`apply::SyncExecutor`].
//! Text conflicts can be resolved with [`merge`] before or during apply.
//!
//! # Guarantees
//!
//! - A plan is deterministic and pure: the same snapshots and policy produce
//!   the same actions in the same order.
//! - `user_data` and `preserve` files are never overwritten automatically unless
//!   the user explicitly configured a strategy for the path.
//! - A remote deletion of a pack-owned file is always backed up first; the
//!   executor records a rollback descriptor that restores it.
//! - Binary content is never merged. It becomes a decision for the user.
//! - No network and no storage dependency lives here. [`apply::ContentFetcher`]
//!   is the seam the download manager and content store implement.
//!
//! ```
//! use pack_sync::policy::SyncPolicy;
//! use pack_sync::snapshot::InstanceSnapshot;
//!
//! let empty = InstanceSnapshot::default();
//! let policy = SyncPolicy::default().compile().expect("policy compiles");
//! assert_eq!(
//!     policy.policy_for("mods/sodium.jar"),
//!     pack_core::FilePolicy::Managed
//! );
//! let _ = &empty;
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod apply;
pub mod error;
pub mod merge;
pub mod plan;
pub mod policy;
pub mod report;
pub mod snapshot;

pub use apply::{
    AppliedAction, Cancellation, ContentFetcher, ExecutionReport, RollbackEntry, RollbackReport,
    RollbackSnapshot, SyncExecutor,
};
pub use error::SyncError;
pub use merge::{
    DEFAULT_MAX_MERGE_BYTES, MergeBlocker, MergeLimits, MergeOutcome, MergeOutput, three_way,
};
pub use pack_core::FilePolicy;
pub use plan::{
    ConflictInfo, ConflictReason, ContentSide, ContentSource, DirectoryMergeSource, DownloadSpec,
    MergePlan, MergeSource, SyncAction, SyncActionKind, SyncPlan, SyncReason, plan,
    plan_with_compiled, plan_with_merge,
};
pub use policy::{
    CompiledExclusions, CompiledPolicy, ExclusionRules, MergeStrategy, PolicyRule, ResolvedPolicy,
    StrategyRule, SyncPolicy,
};
pub use report::{ConflictSummary, PlanSummary, render_markdown, render_summary, summarize};
pub use snapshot::{
    InstanceSnapshot, OverrideScope, SnapshotBuild, SnapshotFile, SnapshotFileKind, SnapshotLimits,
    SnapshotOptions, SnapshotOverride, SnapshotStats, snapshot_directory, snapshot_path,
};
