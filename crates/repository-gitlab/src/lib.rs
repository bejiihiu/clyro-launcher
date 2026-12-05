//! GitLab repository integration.
//!
//! Reads project metadata, releases and files through the GitLab API v4 and
//! publishes a whole pack as one commit, an optional tag and an optional release
//! with uploaded assets.
//!
//! ```no_run
//! use std::sync::Arc;
//! use credential_store::{CredentialStore, KeyringStore};
//! use repository_api::{CommitAuthor, FileChange, PublishRequest, RepositoryProvider, RepositoryRef};
//! use repository_gitlab::{GitLabClient, GitLabConfig};
//!
//! # async fn example() -> Result<(), repository_api::RepositoryError> {
//! let store: Arc<dyn CredentialStore> = Arc::new(KeyringStore::with_default_service());
//! let client = GitLabClient::new(GitLabConfig::default(), store)?;
//!
//! let repository = RepositoryRef::gitlab("group/subgroup", "clyro-pack")?;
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
//! Reads work without a token for public projects. Writes need a token in the
//! credential store (`api_key:gitlab` as `PRIVATE-TOKEN`, or an OAuth token when
//! [`GitLabAuth::OAuth`] is configured).
//!
//! Two GitLab facts shape the provider: a release has no prerelease flag (the tag
//! convention carries it), and a release asset link has no size (a linked asset
//! read back from GitLab reports 0).

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod client;
mod models;
pub mod provider;

pub use client::{DEFAULT_API_BASE, GitLabAuth, GitLabClient, GitLabConfig, USER_AGENT};
