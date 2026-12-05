//! Typed Git-provider failures.
//!
//! Messages name the repository, commit and path, never a credential. A
//! repository URL with userinfo is rejected at config time, and transport text
//! is stripped of query strings before it reaches Display.

use std::io;
use std::path::PathBuf;

use pack_resolver::ProviderError;
use thiserror::Error;

/// Why a Git blob could not be resolved.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum GitError {
    /// The provider configuration is unusable.
    #[error("git provider configuration is invalid: {detail}")]
    InvalidConfig {
        /// What is wrong.
        detail: String,
    },

    /// The source named a branch, tag or short id instead of a full commit.
    #[error("`{commit}` is not a full immutable commit id")]
    InvalidCommit {
        /// Rejected value.
        commit: String,
    },

    /// The source path is not a safe repository-relative path.
    #[error("`{path}` is not a safe repository path: {reason}")]
    InvalidPath {
        /// Rejected path.
        path: String,
        /// Why it was rejected.
        reason: String,
    },

    /// The commit does not exist after a fetch.
    #[error("commit `{commit}` was not found in `{repository}`")]
    CommitNotFound {
        /// Repository URL or path.
        repository: String,
        /// Full commit id.
        commit: String,
    },

    /// The path does not exist in that commit.
    #[error("`{path}` does not exist at commit `{commit}` in `{repository}`")]
    PathMissing {
        /// Repository URL or path.
        repository: String,
        /// Full commit id.
        commit: String,
        /// Repository-relative path.
        path: String,
    },

    /// The path points at a tree, submodule or other non-blob object.
    #[error("`{path}` at commit `{commit}` is not a blob")]
    NotABlob {
        /// Repository-relative path.
        path: String,
        /// Full commit id.
        commit: String,
    },

    /// The blob is larger than the configured limit.
    #[error("`{path}` is {size} bytes, above the {limit} byte blob limit")]
    TooLarge {
        /// Repository-relative path.
        path: String,
        /// Actual blob size.
        size: u64,
        /// Configured maximum.
        limit: u64,
    },

    /// The computed SHA-256 does not match the expected one.
    #[error("`{path}` has SHA-256 `{actual}`, expected `{expected}`")]
    HashMismatch {
        /// Repository-relative path.
        path: String,
        /// Expected digest.
        expected: String,
        /// Computed digest.
        actual: String,
    },

    /// Clone or fetch failed.
    #[error("could not fetch `{repository}`: {message}")]
    Fetch {
        /// Repository URL or path.
        repository: String,
        /// Redacted transport message.
        message: String,
    },

    /// A repository, object or cache file could not be read or written.
    #[error("git cache I/O failed at `{path}`: {source}")]
    Io {
        /// Path that failed.
        path: PathBuf,
        /// Underlying OS error.
        #[source]
        source: io::Error,
    },

    /// libgit2 rejected an operation for a non-transport reason.
    #[error("git operation on `{repository}` failed: {message}")]
    Backend {
        /// Repository URL or path.
        repository: String,
        /// Redacted backend message.
        message: String,
    },
}

impl GitError {
    /// Stable machine code for events and the UI.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidConfig { .. } => "git_invalid_config",
            Self::InvalidCommit { .. } => "git_invalid_commit",
            Self::InvalidPath { .. } => "git_invalid_path",
            Self::CommitNotFound { .. } => "git_commit_not_found",
            Self::PathMissing { .. } => "git_path_missing",
            Self::NotABlob { .. } => "git_not_a_blob",
            Self::TooLarge { .. } => "git_blob_too_large",
            Self::HashMismatch { .. } => "git_hash_mismatch",
            Self::Fetch { .. } => "git_fetch_failed",
            Self::Io { .. } => "git_io",
            Self::Backend { .. } => "git_backend",
        }
    }
}

impl From<GitError> for ProviderError {
    fn from(error: GitError) -> Self {
        let provider = super::PROVIDER_ID.to_owned();
        match error {
            GitError::InvalidConfig { detail } => ProviderError::InvalidResponse {
                provider,
                message: detail,
            },
            GitError::InvalidCommit { commit } => ProviderError::InvalidResponse {
                provider,
                message: format!("`{commit}` is not a full immutable commit id"),
            },
            GitError::InvalidPath { path, reason } => ProviderError::InvalidResponse {
                provider,
                message: format!("invalid git path `{path}`: {reason}"),
            },
            GitError::CommitNotFound { repository, commit } => ProviderError::NotFound {
                provider: format!("{provider}:{repository}"),
                kind: "commit",
                id: commit,
            },
            GitError::PathMissing { path, .. } => ProviderError::NotFound {
                provider,
                kind: "path",
                id: path,
            },
            GitError::NotABlob { path, .. } => ProviderError::InvalidResponse {
                provider,
                message: format!("`{path}` is not a blob"),
            },
            GitError::TooLarge { path, size, limit } => ProviderError::InvalidResponse {
                provider,
                message: format!("`{path}` is {size} bytes, above the {limit} byte limit"),
            },
            GitError::HashMismatch {
                path,
                expected,
                actual,
            } => ProviderError::InvalidResponse {
                provider,
                message: format!("`{path}` has SHA-256 `{actual}`, expected `{expected}`"),
            },
            GitError::Fetch {
                repository,
                message,
            } => ProviderError::Network {
                provider: format!("{provider}:{repository}"),
                message,
            },
            GitError::Io { path, source } => ProviderError::Network {
                provider,
                message: format!("{}: {source}", path.display()),
            },
            GitError::Backend {
                repository,
                message,
            } => ProviderError::Network {
                provider: format!("{provider}:{repository}"),
                message,
            },
        }
    }
}

pub(crate) fn backend_message(error: &git2::Error) -> String {
    let text = error.message().to_owned();
    match text.split_once('?') {
        Some((head, _)) => format!("{head} (query redacted)"),
        None => text,
    }
}
