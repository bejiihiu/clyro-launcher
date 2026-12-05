//! Modrinth content provider.
//!
//! Resolves projects, versions and download URLs through the Modrinth API v2,
//! respects its rate limits and maps catalogue metadata into the
//! format-neutral [`pack_resolver::ContentProvider`] contract.
//!
//! ```no_run
//! use provider_modrinth::{ModrinthClient, ModrinthProvider};
//!
//! # async fn example() -> Result<(), provider_modrinth::ModrinthError> {
//! let provider = ModrinthProvider::new(ModrinthClient::with_defaults()?)?;
//! let project = provider.client().project("sodium").await?;
//! # let _ = project;
//! # Ok(())
//! # }
//! ```
//!
//! Reads need no token. Writes (creating a version) live in [`publish`] and read
//! a personal access token from the credential store only when the caller calls
//! the explicit publish method.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod client;
pub mod error;
pub mod models;
pub mod provider;
pub mod publish;
pub mod tags;

pub use client::{
    DEFAULT_BASE_URL, ModrinthClient, ModrinthConfig, SearchIndex, SearchPage, USER_AGENT,
    VersionFilters,
};
pub use error::ModrinthError;
pub use models::{
    Category, Dependency, Environment, FileHashes, GameVersion, License, Loader, Project,
    SearchHit, SearchResult, Version, VersionFile,
};
pub use provider::{ModrinthProvider, register_default_modrinth, register_modrinth};
pub use publish::{PublishClient, PublishFile, PublishVersionRequest};
