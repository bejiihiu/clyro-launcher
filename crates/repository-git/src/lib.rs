//! Git repository layer.
//!
//! Clone, fetch, inspect and publish Git repositories through libgit2. The
//! crate deliberately never spawns `git`: production behaviour must not depend
//! on a system binary, its config or its credential helpers.
//!
//! # Pieces
//!
//! - [`remote`] describes a URL, a branch/tag/commit selector and where the
//!   credential comes from. [`RemoteUrl`] keeps the raw transport string and a
//!   sanitized form for logs, so userinfo and query strings never leak.
//! - [`cache`] owns bare repositories under `packs/<id>/repository`, locks them
//!   across processes, validates them on open and re-clones a damaged cache.
//! - [`config`] carries transport settings (an explicit HTTP proxy or automatic
//!   mode) for clone, fetch and push.
//! - [`read`] resolves refs, lists branches/tags, reads a bounded file and tree,
//!   walks history and verifies full SHA-1/SHA-256 commit ids.
//! - [`mod@write`] stages files, creates commits and annotated/lightweight tags,
//!   and pushes fast-forward-only by default.
//! - [`mod@checkout`] materializes a commit into an empty staging directory while
//!   rejecting path traversal and symlinks.
//! - [`error`] is the typed taxonomy the UI switches on.
//!
//! # Security
//!
//! Tree entry names, staged paths and checkout targets are validated with the
//! shared path gate. Credentials live in [`credential_store`] and only reach
//! libgit2 through a callback that calls `Secret::expose`; no error, log or
//! `Debug` output contains the token.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod cache;
pub mod checkout;
pub mod config;
pub mod error;
pub mod read;
pub mod remote;
pub mod write;

pub use cache::{
    CachedRepository, CloneMode, ClonePolicy, FetchOutcome, FetchPolicy, RepositoryCache, pack_id,
};
pub use checkout::{CheckoutLimits, CheckoutReport, checkout, checkout_selector};
pub use config::{GitConfig, MAX_PROXY_URL_BYTES, validate_proxy_url};
pub use error::{GitError, GitErrorCategory};
pub use read::{
    BranchInfo, CommitId, CommitIdentity, CommitInfo, FileContent, TagInfo, TreeEntry,
    TreeEntryKind, TreeLimits, list_branches, list_tags, list_tree, log, read_file_at, resolve,
    verify_commit,
};
pub use remote::{AuthSource, LoadedAuth, LoadedCredentials, RefSelector, RemoteRef, RemoteUrl};
pub use write::{PushRefSpec, PushReport, RepositoryWriter, StageLimits, TagMode, TagSpec};
