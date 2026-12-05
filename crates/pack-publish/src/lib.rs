//! Publishing an installed instance as a modpack.
//!
//! The pipeline is deliberately split into stages that can fail independently:
//!
//! 1. [`scan`] walks the game directory with bounds, excludes personal data and
//!    symlinks, classifies each path and computes SHA-256/SHA-1.
//! 2. [`matching`] (the `match` module) finds the provider that owns each file by
//!    SHA-1, accepts explicit CurseForge ids, and records what still needs a user
//!    decision.
//! 3. [`plan`] turns that into a `PackManifest` and a Final or Draft `PackLock`.
//!    A preview is always produced; a broken lock never is.
//! 4. [`layout`] builds the deterministic repository tree and re-verifies every
//!    byte it writes.
//! 5. [`publish`] commits the tree through a [`repository_api::RepositoryProvider`],
//!    creates an annotated `v<semver>` tag, a release and a channel pointer.
//! 6. [`fork`] clones an upstream, compares locks through `pack-lock`/`pack-diff`
//!    and applies selected upstream changes.
//!
//! No HTTP client is linked here. Provider calls go through the small lookup traits
//! in [`matching`], and repository calls go through `repository-api`, so tests use
//! doubles only at those external boundaries.
//!
//! ```no_run
//! use std::sync::Arc;
//! use pack_publish::{MatchOptions, PlanOptions, PublishIdentity, build_plan, match_files, scan_game_dir, ScanOptions};
//!
//! # async fn example() -> Result<(), pack_publish::PublishError> {
//! let scan = scan_game_dir("C:/instances/demo/game", &ScanOptions::default())?;
//! let matches = match_files(&scan, &MatchOptions::default()).await?;
//! let identity = PublishIdentity::new(
//!     "com.example.demo".parse().expect("id"),
//!     "Demo",
//!     semver::Version::new(1, 0, 0),
//!     pack_core::GameRef::minecraft("1.21.1"),
//! );
//! let plan = build_plan(&scan, &matches, &PlanOptions::new(identity))?;
//! let _ = plan.preview.unmatched;
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod error;
pub mod fork;
pub mod layout;
pub mod plan;
pub mod publish;
pub mod scan;

#[path = "match.rs"]
pub mod matching;

pub use error::{PublishError, PublishResult};
pub use fork::{
    ForkComparison, ForkRecord, UpstreamSnapshot, UpstreamSource, clone_upstream, compare_fork,
};
pub use layout::{
    DEFAULT_MAX_REPOSITORY_FILE_BYTES, DEFAULT_MAX_REPOSITORY_TOTAL_BYTES, LayoutOptions,
    LayoutTree, ReleaseDescriptor, build_layout, build_layout_with_prune, contains_secret,
    is_managed_layout_path, plan_deletions,
};
pub use matching::{
    CurseForgeAssignment, CurseForgeFileInfo, CurseForgeLookup, FileOrigin, MatchOptions,
    MatchReport, MatchWarning, MatchWarningKind, MatchedFile, ModrinthLookup, ProviderFileMeta,
    UnmatchedDecision, UnmatchedFile, UnmatchedReason, match_files,
};
pub use plan::{
    DEFAULT_MAX_EMBEDDED_TOTAL_BYTES, DistributionWarning, Payload, PayloadKind, PlanOptions,
    PreviewFile, PreviewScope, PublishIdentity, PublishPlan, PublishPreview, UnresolvedArtifact,
    build_plan,
};
pub use publish::{PublishOptions, Publisher, ReleaseSpec, RepositoryCreator, default_tag};
pub use scan::{
    DEFAULT_LARGE_FILE_BYTES, DEFAULT_MAX_ENTRIES, DEFAULT_MAX_FILE_BYTES, PublishSide,
    ScanCategory, ScanLimits, ScanOptions, ScanReport, ScanSelection, ScanWarning, ScanWarningKind,
    ScannedFile, SkipReason, SkippedEntry, classify_path, scan_game_dir,
};
