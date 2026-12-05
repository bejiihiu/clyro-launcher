//! Shared primitives used across the launcher.
//!
//! This crate is the bottom of the dependency graph. It owns the things every
//! other crate would otherwise copy-paste:
//!
//! - [`hash`] — typed content hashes and streaming hashers (SHA-256 identity,
//!   SHA-1/SHA-512/MD5 compatibility).
//! - [`fs`] — temp-file-plus-rename writes, syncing, retrying removals.
//! - [`paths`] — the security gate for untrusted relative paths.
//! - [`archive`] — format-agnostic zip-bomb, duplicate and case-collision guards.
//! - [`ids`], [`time`], [`progress`], [`bytes`] — small value types and
//!   formatting used by logs, events and the UI.
//! - [`retry`] — one backoff policy implementation shared by download/metadata.
//! - [`net`] — host classification for SSRF checks on redirect chains.
//! - [`lock`] — advisory cross-process locks.
//! - [`dirs`] — OS data/config/cache roots; no hard-coded `%APPDATA%`.
//! - [`json`] — typed atomic JSON round-trips.
//!
//! Nothing here depends on another launcher crate, and nothing here keeps
//! hidden global state or panics on hostile input.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod archive;
pub mod bytes;
pub mod dirs;
pub mod error;
pub mod fs;
pub mod hash;
pub mod ids;
pub mod json;
pub mod lock;
pub mod net;
pub mod paths;
pub mod progress;
pub mod retry;
pub mod time;

pub use archive::{
    ArchiveGuard, ArchiveLimits, PathTracker, check_entry_name, check_entry_size, check_total_size,
};
pub use bytes::{format_bytes, parse_bytes};
pub use dirs::{
    APPLICATION_NAME, default_cache_dir, default_config_dir, default_data_root, project_dirs,
};
pub use error::{ArchiveError, HashError, PathError, Result, UtilsError};
pub use fs::{
    TEMP_PREFIX, atomic_replace, atomic_write, copy_atomic, create_dir_all, file_size,
    remove_dir_all_retry, remove_file_retry, sync_parent, unique_temp_name,
};
pub use hash::{
    ContentHash, HashAlgorithm, constant_time_eq, constant_time_eq_hex, hash_file, hash_reader,
    verify_file,
};
pub use ids::{OperationId, TraceId};
pub use json::{JsonFormat, atomic_write_json, read_json, write_json};
pub use lock::FileLock;
pub use net::{
    is_link_local_host, is_local_or_private_host, is_loopback_host, redirect_enters_local,
};
pub use paths::{
    MAX_COMPONENT_BYTES, canonicalize_within, case_fold_key, is_within, normalize_relative,
    safe_join, sanitize_file_name, validate_relative_path,
};
pub use progress::{Progress, SpeedEstimator};
pub use retry::{RetryPolicy, is_transient_io_error, retry_async};
pub use time::{
    Timestamp, format_duration, format_timestamp, now_millis, now_unix, parse_timestamp,
};
