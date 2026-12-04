//! Diffing for pack releases, pack content and installed instances.
//!
//! The crate answers three questions:
//!
//! - [`diff_releases`] — what changed between two published releases, including
//!   breaking changes and distribution warnings;
//! - [`diff_paths`] / [`diff_bytes`] — what changed inside one file, with a line
//!   level view for text and a hash/size view for everything else;
//! - [`diff_instance`] — which of the three sync states (base, local, remote) a
//!   file belongs to.
//!
//! [`render`] turns any of those into stable Markdown or a compact UI line.
//!
//! # Reuse
//!
//! The lock-level comparison is [`pack_lock::diff_locks`]: artifacts, runtime,
//! override paths and pack identity are already modelled and tested there.
//! This crate adds the release snapshot around the lock, manifest and release
//! metadata, file content previews, breaking-change classification and rendering.
//!
//! # Determinism
//!
//! Every collection is ordered: artifacts and sources by id, overrides by scope
//! then path, results by path. No map iteration order leaks into the output and no
//! timestamps are recorded, so the same input always renders the same bytes.
//!
//! ```
//! use pack_diff::{ContentLimits, diff_bytes};
//!
//! let diff = diff_bytes(b"a = 1\n", b"a = 2\n", &ContentLimits::default());
//! assert!(!diff.is_equal());
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod content;
mod error;
pub mod instance;
pub mod release;
pub mod render;

pub use content::{
    BinaryDiffView, ContentDiff, ContentLimits, DiffLine, DiffLineKind, SkipReason, SkippedDiff,
    TextDiffView, TextHunk, diff_bytes, diff_paths, redact_line,
};
pub use error::DiffError;
pub use instance::{
    FileChangeKind, FileClassification, FileFingerprint, InstanceCounts, InstanceDiff,
    InstanceFile, InstanceSnapshot, diff_instance, side_narrows,
};
pub use release::{
    BreakingChange, DistributionWarning, MetadataDiff, MetadataField, OverrideContentChange,
    OverrideFile, ReleaseDiff, ReleaseInfo, ReleaseSnapshot, ReleaseSummary, diff_releases,
    side_label, source_label,
};
pub use render::{
    render_instance_markdown, render_instance_summary, render_release_markdown,
    render_release_summary,
};

// Re-export the lock diff vocabulary so callers do not need a second import line
// just to name a field of [`ReleaseDiff`].
pub use pack_lock::diff::{
    ArtifactDiff, ArtifactField, ArtifactSnapshot, ArtifactUpdate, OverrideDiff, OverrideField,
    OverrideScope, OverrideSnapshot, OverrideUpdate, PackChange, PackField, RuntimeChange,
    RuntimeField,
};
