//! Typed failures for scanning, matching, planning, layout and publishing.
//!
//! Every variant is safe to render: paths are instance/repository relative where
//! possible, and repository errors never carry credentials.

use std::io;
use std::path::PathBuf;

use thiserror::Error;

/// Result alias used across the crate.
pub type PublishResult<T> = Result<T, PublishError>;

/// Everything that can go wrong while turning an instance into a published pack.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum PublishError {
    /// A filesystem read or write failed.
    #[error("i/o error at `{path}`: {source}")]
    Io {
        /// Path that failed. It is a local path, never a URL with credentials.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: io::Error,
    },

    /// A path from an instance, provider or repository failed the shared path gate.
    #[error("unsafe path `{path}`: {detail}")]
    UnsafePath {
        /// Rejected path.
        path: String,
        /// Why the gate refused it.
        detail: String,
    },

    /// The scan hit its entry budget before finishing.
    #[error("the instance tree is larger than the {limit} entry scan limit")]
    TooManyEntries {
        /// Configured limit.
        limit: usize,
    },

    /// One file is larger than the scan or embed allowance.
    #[error("`{path}` is {size} bytes, over the {limit} byte limit")]
    FileTooLarge {
        /// Instance-relative path.
        path: String,
        /// Observed size.
        size: u64,
        /// Configured limit.
        limit: u64,
    },

    /// The whole generated file set is over the repository budget.
    #[error("the repository file set is {size} bytes, over the {limit} byte limit")]
    TotalTooLarge {
        /// Proposed total.
        size: u64,
        /// Configured limit.
        limit: u64,
    },

    /// A pack manifest or lock document is invalid.
    #[error("pack document error: {0}")]
    Pack(#[from] pack_core::PackError),

    /// Assembling or validating a lock failed.
    #[error("could not build the pack lock: {0}")]
    Lock(#[from] pack_lock::BuildError),

    /// A provider answered with an error or malformed metadata.
    #[error("provider `{provider}` failed: {message}")]
    Provider {
        /// Provider id (`modrinth`, `curseforge`).
        provider: &'static str,
        /// Already-scrubbed message.
        message: String,
    },

    /// Provider metadata does not describe the local bytes.
    #[error("provider metadata disagrees with `{path}`: {detail}")]
    ProviderMismatch {
        /// Instance-relative path.
        path: String,
        /// Which field disagreed.
        detail: String,
    },

    /// No source was chosen for a file that would otherwise be published.
    #[error("`{path}` has no provider match and no publish decision")]
    Unmatched {
        /// Instance-relative path.
        path: String,
    },

    /// Embedding bytes needs an explicit redistribution decision.
    #[error("publishing the bytes of `{path}` needs explicit redistribution consent")]
    ConsentRequired {
        /// Instance-relative path.
        path: String,
    },

    /// An embedded file is too large for a git repository.
    #[error("`{path}` is too large to embed in git ({size} bytes, limit {limit})")]
    EmbeddedTooLarge {
        /// Instance-relative path.
        path: String,
        /// Observed size.
        size: u64,
        /// Configured limit.
        limit: u64,
    },

    /// A file about to be written to the repository looks like it holds a secret.
    #[error("refusing to publish `{path}`: {detail}")]
    SecretDetected {
        /// Repository-relative path.
        path: String,
        /// Matched pattern family, never the secret itself.
        detail: String,
    },

    /// The plan is a review/draft and cannot be published as a release.
    #[error("the pack plan is not ready to publish: {detail}")]
    NotReady {
        /// What is still missing.
        detail: String,
    },

    /// The local git cache or remote failed.
    #[error("git error: {0}")]
    Git(#[from] repository_git::GitError),

    /// A repository host request failed.
    #[error("repository error: {0}")]
    Repository(#[from] repository_api::RepositoryError),

    /// The target repository does not exist and no creator was supplied.
    #[error("repository `{repository}` does not exist and no creator was supplied")]
    RepositoryNotFound {
        /// `owner/name`.
        repository: String,
    },

    /// The requested branch is not present in the repository.
    #[error("branch `{branch}` does not exist in `{repository}`")]
    BranchMissing {
        /// Repository identifier.
        repository: String,
        /// Requested branch.
        branch: String,
    },

    /// The remote moved since the caller read the base commit.
    #[error("the base commit is stale; refresh the branch head and retry: {detail}")]
    StaleBase {
        /// Host-provided detail, already scrubbed.
        detail: String,
    },

    /// Any other host conflict.
    #[error("repository conflict: {detail}")]
    Conflict {
        /// Host-provided detail, already scrubbed.
        detail: String,
    },

    /// A selective fork apply would make two artifacts write the same target.
    #[error("selected upstream content conflicts at `{path}`: {detail}")]
    SelectionConflict {
        /// Instance-relative target.
        path: String,
        /// Which existing artifact already owns it.
        detail: String,
    },

    /// A caller-supplied option is inconsistent.
    #[error("invalid publish configuration: {detail}")]
    Config {
        /// What is wrong.
        detail: String,
    },

    /// Encoding a generated document failed.
    #[error("could not encode `{what}`: {detail}")]
    Encode {
        /// Document name.
        what: &'static str,
        /// Encoder detail.
        detail: String,
    },
}

impl PublishError {
    /// Stable machine code for the UI and structured logs.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Io { .. } => "io",
            Self::UnsafePath { .. } => "unsafe_path",
            Self::TooManyEntries { .. } => "too_many_entries",
            Self::FileTooLarge { .. } => "file_too_large",
            Self::TotalTooLarge { .. } => "total_too_large",
            Self::Pack(_) => "pack",
            Self::Lock(_) => "lock",
            Self::Provider { .. } => "provider",
            Self::ProviderMismatch { .. } => "provider_mismatch",
            Self::Unmatched { .. } => "unmatched",
            Self::ConsentRequired { .. } => "consent_required",
            Self::EmbeddedTooLarge { .. } => "embedded_too_large",
            Self::SecretDetected { .. } => "secret_detected",
            Self::NotReady { .. } => "not_ready",
            Self::Git(_) => "git",
            Self::Repository(_) => "repository",
            Self::RepositoryNotFound { .. } => "repository_not_found",
            Self::BranchMissing { .. } => "branch_missing",
            Self::StaleBase { .. } => "stale_base",
            Self::Conflict { .. } => "conflict",
            Self::SelectionConflict { .. } => "selection_conflict",
            Self::Config { .. } => "config",
            Self::Encode { .. } => "encode",
        }
    }
}

/// Maps a `launcher_utils` failure into an I/O error at a known path.
pub(crate) fn io_at(path: &std::path::Path, error: launcher_utils::UtilsError) -> PublishError {
    PublishError::Io {
        path: path.to_path_buf(),
        source: io::Error::other(error.to_string()),
    }
}
