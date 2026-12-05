//! Git-backed content provider.
//!
//! The provider keeps a bare mirror per repository under a cache directory,
//! resolves a full 40-character commit id, reads one blob from that commit,
//! bounds its size, computes SHA-256 and writes the bytes into a
//! content-addressed blob cache. It never runs `git.exe`.
//!
//! Branches, tags and short ids are rejected on purpose: a lock must name bytes,
//! not a moving ref. A cache hit does not fetch; a missing commit triggers one
//! fetch of heads and tags, then the lookup is retried.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod cache;
mod config;
mod error;
mod provider;

pub use config::{DEFAULT_MAX_BLOB_BYTES, GitProviderConfig};
pub use error::GitError;
pub use provider::{GitProvider, PROVIDER_ID, register_git};
