//! Artifact provider for user-configured object stores.
//!
//! Three store kinds share one provider id:
//!
//! - `S3` — any S3-compatible endpoint. Resolution only signs a short-lived GET
//!   URL; credentials stay in the OS credential store and never enter a lock.
//! - `Http` — a public (or bearer-protected) static file host. The object key is
//!   validated and appended segment by segment, so it cannot escape the base
//!   path or inject a query/fragment.
//! - `Local` — a directory on this machine. The file is checked, hashed and
//!   returned as a local path, never copied.
//!
//! Resolution never downloads an artifact body. The download manager owns the
//! bytes; this crate only answers "where" and "what is it".

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod config;
mod error;
mod http;
mod local;
mod object;
mod provider;
mod s3;

pub use config::{ArtifactStoreConfig, DEFAULT_PRESIGN_TTL_SECS, StoreConfig};
pub use error::ArtifactStoreError;
pub use object::{MAX_OBJECT_KEY_BYTES, join_object_key, validate_object_key};
pub use pack_resolver::ProvidedArtifact;
pub use provider::{
    ArtifactStoreProvider, HttpArtifact, register_artifact_store, register_default_artifact_store,
};
pub use s3::S3Credentials;

/// Provider id used by the registry.
pub const PROVIDER_ID: &str = "artifact-store";
