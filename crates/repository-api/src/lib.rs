//! Repository provider contracts shared by hosting integrations.
//!
//! A repository provider creates commits, tags and releases for a remote Git
//! host. Transport details stay in the provider crates; this crate owns the
//! neutral request/response types, the validation gates every provider must run
//! before touching the network, and the typed error taxonomy.
//!
//! # Publish model
//!
//! A publish is one commit with all file changes (writes and explicit deletions)
//! plus optional tag and release. That is why [`PublishRequest`] carries the
//! whole file set at once: a pack is `pack.toml`, `pack.lock.json` and a tree of
//! overrides, and a reader must never see half of it. Providers implement this
//! with a multi-file commit primitive (GitHub Git Data API, GitLab commits
//! `actions`), not with one file-write request per file.
//!
//! # Channels
//!
//! [`ReleaseSelector::Channel`] resolves through a channel pointer file stored
//! in the repository. The file is [`.clyro/channels.json`](CHANNEL_POINTER_PATH)
//! on the default branch and maps a channel name to one immutable tag:
//!
//! ```json
//! { "stable": "v1.2.0", "beta": "v1.3.0-beta.1" }
//! ```
//!
//! A missing file or a missing channel is a [`RepositoryError::NotFound`], never
//! a silent fallback to "the latest release".

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod channel;
pub mod error;
pub mod types;
pub mod validate;

pub use channel::{CHANNEL_POINTER_PATH, ChannelPointers};
pub use error::{RepositoryError, RepositoryResult};
pub use pack_core::ReleaseChannel;
pub use types::{
    BranchInfo, CommitAuthor, FileChange, FileContent, PackReleaseInfo, PublishRequest,
    PublishedRelease, ReleaseAsset, ReleaseAssetInfo, ReleaseRequest, ReleaseSelector,
    RepositoryInfo, RepositoryProviderKind, RepositoryRef, TagInfo, TagRequest,
};
pub use validate::{
    repository_path_from_path, validate_branch_name, validate_deletion_path, validate_owner,
    validate_repository_name, validate_repository_path, validate_tag_name,
};

use async_trait::async_trait;

/// Everything a hosting integration must provide.
///
/// The trait is object-safe on purpose: the UI and the pack layer hold
/// `Arc<dyn RepositoryProvider>` and pick the implementation from
/// [`RepositoryRef::provider`]. Implementations must be cheap to clone-free
/// share, so they own their connection pool internally.
#[async_trait]
pub trait RepositoryProvider: Send + Sync {
    /// Which host family this implementation speaks.
    fn provider(&self) -> RepositoryProviderKind;

    /// Repository metadata: default branch, visibility, description, web URL.
    async fn inspect(&self, repository: &RepositoryRef) -> RepositoryResult<RepositoryInfo>;

    /// Branches, newest first as the host returns them.
    async fn branches(&self, repository: &RepositoryRef) -> RepositoryResult<Vec<BranchInfo>>;

    /// Tags, newest first as the host returns them.
    async fn tags(&self, repository: &RepositoryRef) -> RepositoryResult<Vec<TagInfo>>;

    /// One release, resolved by the selector.
    async fn fetch_release(
        &self,
        repository: &RepositoryRef,
        selector: ReleaseSelector,
    ) -> RepositoryResult<PackReleaseInfo>;

    /// One atomic commit, with optional tag and release.
    async fn publish(&self, request: &PublishRequest) -> RepositoryResult<PublishedRelease>;

    /// File bytes at a branch, tag or commit. `reference = None` means the
    /// default branch.
    async fn read_file(
        &self,
        repository: &RepositoryRef,
        path: &str,
        reference: Option<&str>,
    ) -> RepositoryResult<FileContent>;
}
