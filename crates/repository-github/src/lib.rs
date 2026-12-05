//! GitHub repository integration.
//!
//! Reads releases and repository metadata through the GitHub REST API and
//! publishes a whole pack as one atomic commit, an optional tag and an optional
//! release with assets.
//!
//! ```no_run
//! use std::sync::Arc;
//! use credential_store::{CredentialStore, KeyringStore};
//! use repository_api::{CommitAuthor, FileChange, PublishRequest, RepositoryProvider, RepositoryRef};
//! use repository_github::{GitHubClient, GitHubConfig};
//!
//! # async fn example() -> Result<(), repository_api::RepositoryError> {
//! let store: Arc<dyn CredentialStore> = Arc::new(KeyringStore::with_default_service());
//! let client = GitHubClient::new(GitHubConfig::default(), store)?;
//!
//! let repository = RepositoryRef::github("bejiihiu", "clyro-pack")?;
//! let mut request = PublishRequest::new(
//!     repository,
//!     "main",
//!     "publish pack 1.2.0",
//!     CommitAuthor::new("Clyro Publisher", "publisher@example.com"),
//! );
//! request.files.push(FileChange::new("pack.toml", b"name = \"pack\"\n".to_vec()));
//! let published = client.publish(&request).await?;
//! # let _ = published;
//! # Ok(())
//! # }
//! ```
//!
//! Reads work without a token for public repositories. Writes need a token in
//! the credential store (`api_key:github`, or an OAuth token when
//! [`GitHubAuth::OAuth`] is configured).

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod client;
mod models;
pub mod provider;

pub use client::{
    API_VERSION, DEFAULT_API_BASE, DEFAULT_UPLOAD_BASE, GitHubAuth, GitHubClient, GitHubConfig,
    USER_AGENT,
};
pub use provider::CreateRepositoryRequest;
