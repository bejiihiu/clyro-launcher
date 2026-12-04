//! Pack lockfile engine.
//!
//! `pack.lock.json` is the exact, reproducible form of a pack: every artifact, its
//! destination, size, hashes and source, plus the runtime it was resolved against.
//! This crate builds that document, verifies it against the manifest that produced
//! it, fingerprints it, writes it atomically and diffs two versions.
//!
//! The semantic rules live in `pack-core`; this crate owns the workflow:
//!
//! - [`LockBuilder`] sorts a resolved set into canonical order and refuses to emit
//!   a lock that `pack-core` would reject;
//! - [`verify_lock`] returns a structured report instead of a boolean;
//! - [`digest`] wraps canonical hashing, release stamping and content comparison;
//! - [`io`] is the only place that touches the filesystem, and it always writes
//!   through the shared atomic replacement helper;
//! - [`diff_locks`] produces deterministic changelog-ready changes.
//!
//! No provider, HTTP client or network dependency is linked here.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod builder;
pub mod diff;
pub mod digest;
pub mod io;
pub mod verify;

#[cfg(test)]
mod test_support;

pub use builder::{BuildError, LockBuilder};
pub use diff::{
    ArtifactDiff, ArtifactField, ArtifactSnapshot, ArtifactUpdate, LockDiff, OverrideDiff,
    OverrideField, OverrideScope, OverrideSnapshot, OverrideUpdate, PackChange, PackField,
    ReleaseDiff, ReleaseField, RuntimeChange, RuntimeField, diff_locks,
};
pub use digest::{
    ArtifactChange, ArtifactRef, LockChangeSummary, LockComparison, LockDigest, RuntimeDelta,
    compare as compare_locks, compute as compute_digest, stamp_release as stamp_lock_release,
    verify as verify_digest,
};
pub use io::{LockIoError, read_lock, write_lock};
pub use verify::{LockIssue, LockIssueCode, LockSeverity, LockVerification, verify_lock};
