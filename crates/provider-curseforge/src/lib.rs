//! CurseForge content provider.
//!
//! Resolves CurseForge projects and files through the official API. The API key
//! is user-provided at runtime and read from the credential store, never compiled
//! in or logged. Download distribution rules are enforced before a URL is
//! returned: `allowModDistribution` must be exactly `true`, and a missing
//! `downloadUrl` is resolved through the dedicated endpoint instead of being
//! guessed.
//!
//! ```no_run
//! use std::sync::Arc;
//! use credential_store::KeyringStore;
//! use provider_curseforge::{CurseForgeClient, CurseForgeProvider};
//!
//! # async fn example() -> Result<(), provider_curseforge::CurseForgeError> {
//! let credentials = Arc::new(KeyringStore::with_default_service());
//! let provider = CurseForgeProvider::new(CurseForgeClient::with_defaults(credentials)?)?;
//! let project = provider.client().project("jei").await?;
//! # let _ = project;
//! # Ok(())
//! # }
//! ```
//!
//! Numeric platform ids are discovered through `/games` and `/categories`
//! instead of being hardcoded. A caller that already knows them can put them in
//! [`CurseForgeConfig`] and skip discovery.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod client;
pub mod error;
pub mod models;
pub mod provider;

pub use client::{
    ClassIds, CurseForgeClient, CurseForgeConfig, DEFAULT_BASE_URL, FileFilters, FileResults,
    SearchPage, SearchResults, USER_AGENT,
};
pub use error::CurseForgeError;
pub use models::{
    ApiResponse, Category, FileDependency, FileHash, FileIndex, Game, Mod, ModAuthor, ModFile,
    ModLinks, Paginated, Pagination, SearchSort, SortOrder, loader_from_id, loader_to_id,
};
pub use provider::{CurseForgeProvider, register_curseforge, register_default_curseforge};
