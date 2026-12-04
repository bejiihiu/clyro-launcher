//! Backup, restore and instance import/export.
//!
//! Produces and consumes validated archives, keeps backups consistent with the
//! instance manifest and never leaves a half-written instance behind after a
//! failed restore.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
