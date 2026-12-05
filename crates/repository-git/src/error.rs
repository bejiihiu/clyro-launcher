//! Typed Git failures, with every human-readable detail scrubbed of credentials.
//!
//! The UI switches on [`GitErrorCategory`]; it never parses a message. libgit2
//! error strings are only used as a last-resort detail, after remote URLs have
//! lost their userinfo/query and the live token has been replaced with
//! `[REDACTED]`. An auth failure is deliberately not detailed: there is nothing
//! useful to show and the transport may have tried more than one credential.

use std::io;

use thiserror::Error;

use credential_store::CredentialError;

/// Broad failure class the UI can render without string matching.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GitErrorCategory {
    /// The remote wants credentials and none were configured (or the stored one is gone).
    AuthRequired,
    /// Credentials were offered and refused by the remote.
    AuthDenied,
    /// A ref, object, file or remote does not exist.
    NotFound,
    /// DNS, TCP, TLS, HTTP or an unexpected disconnect.
    Network,
    /// The local repository or cache is damaged.
    Corrupt,
    /// A working tree has uncommitted changes where a clean one is required.
    Dirty,
    /// A push was rejected or a ref update would lose history.
    Conflict,
    /// The caller asked for something this build cannot do.
    Unsupported,
    /// A path in a tree would escape the staging directory.
    UnsafePath,
    /// A file exceeded the configured read/stage limit.
    TooLarge,
    /// The caller supplied an invalid URL, ref or identity.
    Invalid,
    /// A local filesystem operation failed.
    Io,
    /// Anything that did not fit the variants above.
    Backend,
}

impl std::fmt::Display for GitErrorCategory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl GitErrorCategory {
    /// Stable wire/UI spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AuthRequired => "auth_required",
            Self::AuthDenied => "auth_denied",
            Self::NotFound => "not_found",
            Self::Network => "network",
            Self::Corrupt => "corrupt",
            Self::Dirty => "dirty",
            Self::Conflict => "conflict",
            Self::Unsupported => "unsupported",
            Self::UnsafePath => "unsafe_path",
            Self::TooLarge => "too_large",
            Self::Invalid => "invalid",
            Self::Io => "io",
            Self::Backend => "backend",
        }
    }
}

/// Everything `repository-git` can fail with.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum GitError {
    /// No usable credential is available for this remote.
    #[error("authentication is required for {remote}")]
    AuthRequired {
        /// Sanitized remote URL.
        remote: String,
    },

    /// The remote refused the offered credentials.
    #[error("authentication was denied for {remote}")]
    AuthDenied {
        /// Sanitized remote URL.
        remote: String,
    },

    /// A ref, object, file or remote was not found.
    #[error("{what} was not found")]
    NotFound {
        /// What was looked up, already sanitized.
        what: String,
    },

    /// A network operation failed.
    #[error("network failure talking to {remote}")]
    Network {
        /// Sanitized remote URL.
        remote: String,
        /// Scrubbed transport detail.
        detail: String,
    },

    /// The cached repository is damaged and could not be recovered.
    #[error("the git repository is corrupt: {detail}")]
    Corrupt {
        /// Scrubbed detail.
        detail: String,
    },

    /// A working tree was not clean.
    #[error("the working tree is not clean: {detail}")]
    Dirty {
        /// Scrubbed detail.
        detail: String,
    },

    /// A ref update was rejected.
    #[error("the remote rejected the update: {detail}")]
    Conflict {
        /// Scrubbed detail.
        detail: String,
    },

    /// This build cannot perform the requested operation.
    #[error("unsupported git operation: {feature}")]
    Unsupported {
        /// Short, static description of the missing feature.
        feature: &'static str,
    },

    /// A tree entry's path is hostile.
    #[error("unsafe path in git tree: {path}")]
    UnsafePath {
        /// The rejected path, shown escaped.
        path: String,
    },

    /// A file or staged total exceeded the configured limit.
    #[error("{path} is larger than the {limit} byte limit")]
    TooLarge {
        /// The offending path.
        path: String,
        /// Actual size, when known.
        size: u64,
        /// Configured limit.
        limit: u64,
    },

    /// The caller supplied something invalid.
    #[error("invalid git input: {reason}")]
    Invalid {
        /// Why it was rejected. Never contains a secret.
        reason: String,
    },

    /// A local filesystem operation failed.
    #[error("filesystem error at {path}")]
    Io {
        /// The path, shown escaped.
        path: String,
        /// Underlying IO error.
        #[source]
        source: io::Error,
    },

    /// The credential store failed.
    #[error(transparent)]
    Credential {
        /// Credential layer error, already secret-free.
        #[from]
        source: CredentialError,
    },

    /// A shared launcher utility failed.
    #[error(transparent)]
    Utils {
        /// Path/hash/lock error, already secret-free.
        #[from]
        source: launcher_utils::UtilsError,
    },

    /// A libgit2 failure that did not map to a more specific variant.
    #[error("git operation failed ({category}): {detail}")]
    Backend {
        /// Category assigned by the mapper.
        category: GitErrorCategory,
        /// Scrubbed detail.
        detail: String,
    },
}

impl GitError {
    /// The UI-facing category.
    pub fn category(&self) -> GitErrorCategory {
        match self {
            Self::AuthRequired { .. } => GitErrorCategory::AuthRequired,
            Self::AuthDenied { .. } => GitErrorCategory::AuthDenied,
            Self::NotFound { .. } => GitErrorCategory::NotFound,
            Self::Network { .. } => GitErrorCategory::Network,
            Self::Corrupt { .. } => GitErrorCategory::Corrupt,
            Self::Dirty { .. } => GitErrorCategory::Dirty,
            Self::Conflict { .. } => GitErrorCategory::Conflict,
            Self::Unsupported { .. } => GitErrorCategory::Unsupported,
            Self::UnsafePath { .. } => GitErrorCategory::UnsafePath,
            Self::TooLarge { .. } => GitErrorCategory::TooLarge,
            Self::Invalid { .. } => GitErrorCategory::Invalid,
            Self::Io { .. } | Self::Utils { .. } => GitErrorCategory::Io,
            Self::Credential { .. } => GitErrorCategory::AuthRequired,
            Self::Backend { category, .. } => *category,
        }
    }

    /// Whether retrying after the user fixes credentials could succeed.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self.category(),
            GitErrorCategory::AuthRequired | GitErrorCategory::Network | GitErrorCategory::Conflict
        )
    }

    /// Convenience constructor for local IO failures.
    pub fn io(path: impl AsRef<std::path::Path>, source: io::Error) -> Self {
        Self::Io {
            path: path.as_ref().display().to_string(),
            source,
        }
    }
}

/// Map a libgit2 error to the typed taxonomy.
///
/// `had_credentials` separates "the remote asked and we had nothing to offer"
/// from "we offered something and it was refused". `secrets` and the raw remote
/// URL are scrubbed out of the detail before it can reach a log or the UI.
pub(crate) fn from_git2(
    error: &git2::Error,
    safe_remote: &str,
    raw_remote: Option<&str>,
    had_credentials: bool,
    secrets: &[&str],
) -> GitError {
    let detail = redact_detail(error.message(), secrets, raw_remote, Some(safe_remote));
    classify(
        error.code(),
        error.class(),
        detail,
        safe_remote,
        had_credentials,
    )
}

/// The code/class half of [`from_git2`], split out so the auth mapping can be
/// tested without forging a libgit2 error.
fn classify(
    code: git2::ErrorCode,
    class: git2::ErrorClass,
    detail: String,
    safe_remote: &str,
    had_credentials: bool,
) -> GitError {
    let remote = safe_remote.to_owned();

    match code {
        git2::ErrorCode::Auth => {
            if had_credentials {
                GitError::AuthDenied { remote }
            } else {
                GitError::AuthRequired { remote }
            }
        }
        git2::ErrorCode::NotFound => GitError::NotFound {
            what: format!("git object on {remote}"),
        },
        git2::ErrorCode::Eof | git2::ErrorCode::Certificate | git2::ErrorCode::Timeout => {
            GitError::Network { remote, detail }
        }
        git2::ErrorCode::Conflict
        | git2::ErrorCode::MergeConflict
        | git2::ErrorCode::NotFastForward
        | git2::ErrorCode::Unmerged
        | git2::ErrorCode::Locked
        | git2::ErrorCode::Modified => GitError::Conflict { detail },
        git2::ErrorCode::Uncommitted | git2::ErrorCode::IndexDirty => GitError::Dirty { detail },
        git2::ErrorCode::HashsumMismatch | git2::ErrorCode::Owner => GitError::Corrupt { detail },
        git2::ErrorCode::BareRepo => GitError::Unsupported {
            feature: "this operation is not allowed on a bare repository",
        },
        git2::ErrorCode::Invalid | git2::ErrorCode::InvalidSpec => {
            GitError::Invalid { reason: detail }
        }
        _ => match class {
            git2::ErrorClass::Net | git2::ErrorClass::Http | git2::ErrorClass::Ssl => {
                GitError::Network { remote, detail }
            }
            git2::ErrorClass::Ssh => GitError::Network { remote, detail },
            git2::ErrorClass::Odb
            | git2::ErrorClass::Object
            | git2::ErrorClass::Repository
            | git2::ErrorClass::Tree
            | git2::ErrorClass::Indexer
            | git2::ErrorClass::Sha1 => GitError::Corrupt { detail },
            git2::ErrorClass::Checkout | git2::ErrorClass::Merge => GitError::Conflict { detail },
            _ if is_transport_text(&detail) => GitError::Network { remote, detail },
            _ => GitError::Backend {
                category: GitErrorCategory::Backend,
                detail,
            },
        },
    }
}

/// libgit2 sometimes reports transport failures as a generic error whose text
/// is the only clue. WinHTTP localizes the tail, so match the stable English
/// prefix libgit2 writes.
fn is_transport_text(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("failed to send request")
        || lower.contains("failed to connect")
        || lower.contains("could not resolve host")
        || lower.contains("connection refused")
        || lower.contains("connection timed out")
}

/// A local-repository error: everything here is on disk, so `NotFound` is the
/// only interesting special case.
pub(crate) fn from_git2_local(error: &git2::Error, what: &str) -> GitError {
    if error.code() == git2::ErrorCode::NotFound {
        return GitError::NotFound {
            what: what.to_owned(),
        };
    }
    GitError::Backend {
        category: GitErrorCategory::Corrupt,
        detail: redact_detail(error.message(), &[], None, None),
    }
}

/// Remove credentials from an arbitrary transport string.
///
/// This is intentionally blunt: known secret values are replaced, full remote
/// URLs are swapped for their sanitized form, URL userinfo is dropped and a URL
/// query string is cut off. Error text is diagnostic only, so losing a query is
/// acceptable.
pub(crate) fn redact_detail(
    detail: &str,
    secrets: &[&str],
    raw_remote: Option<&str>,
    safe_remote: Option<&str>,
) -> String {
    let mut text = detail.to_owned();

    if let (Some(raw), Some(safe)) = (raw_remote, safe_remote)
        && !raw.is_empty()
    {
        text = text.replace(raw, safe);
    }

    for secret in secrets {
        if !secret.is_empty() {
            text = text.replace(secret, "[REDACTED]");
        }
    }

    strip_url_userinfo_and_query(&text)
}

/// Drop `user:password@` and `?query` from every URL-looking token.
fn strip_url_userinfo_and_query(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;

    while let Some(offset) = text[cursor..].find("://") {
        let scheme_end = cursor + offset + 3;
        out.push_str(&text[cursor..scheme_end]);

        let authority_end = text[scheme_end..]
            .find(|c: char| {
                c == '/' || c == '?' || c == '#' || c.is_whitespace() || c == '"' || c == '\''
            })
            .map(|position| scheme_end + position)
            .unwrap_or(text.len());
        let authority = &text[scheme_end..authority_end];
        match authority.rfind('@') {
            Some(at) => out.push_str(&authority[at + 1..]),
            None => out.push_str(authority),
        }

        let token_end = text[authority_end..]
            .find(|c: char| c.is_whitespace() || c == '"' || c == '\'')
            .map(|position| authority_end + position)
            .unwrap_or(text.len());
        let token = &text[authority_end..token_end];
        out.push_str(token.split(['?', '#']).next().unwrap_or(token));
        cursor = token_end;
    }

    out.push_str(&text[cursor..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn category_strings_are_stable() {
        assert_eq!(GitErrorCategory::AuthRequired.as_str(), "auth_required");
        assert_eq!(GitErrorCategory::Conflict.as_str(), "conflict");
    }

    #[test]
    fn auth_error_depends_on_whether_we_offered_credentials() {
        let required = classify(
            git2::ErrorCode::Auth,
            git2::ErrorClass::Net,
            "authentication required".to_owned(),
            "https://example.com/r.git",
            false,
        );
        assert_eq!(required.category(), GitErrorCategory::AuthRequired);
        assert!(required.to_string().contains("https://example.com/r.git"));

        let denied = classify(
            git2::ErrorCode::Auth,
            git2::ErrorClass::Net,
            "authentication required".to_owned(),
            "https://example.com/r.git",
            true,
        );
        assert_eq!(denied.category(), GitErrorCategory::AuthDenied);
    }

    #[test]
    fn not_fast_forward_maps_to_conflict() {
        let error = classify(
            git2::ErrorCode::NotFastForward,
            git2::ErrorClass::Reference,
            "non-fast-forward".to_owned(),
            "https://example.com/r.git",
            true,
        );
        assert_eq!(error.category(), GitErrorCategory::Conflict);
    }

    #[test]
    fn userinfo_and_query_are_stripped() {
        let raw = "https://alice:s3cr3t@example.com/r.git?token=s3cr3t";
        let cleaned = strip_url_userinfo_and_query(raw);
        assert_eq!(cleaned, "https://example.com/r.git");
        assert!(!cleaned.contains("s3cr3t"));
        assert!(!cleaned.contains("alice"));
    }

    #[test]
    fn known_secret_is_replaced_even_without_a_url() {
        let cleaned = redact_detail(
            "failed for token abc123 while opening repo",
            &["abc123"],
            None,
            None,
        );
        assert_eq!(cleaned, "failed for token [REDACTED] while opening repo");
    }

    #[test]
    fn raw_remote_is_swapped_for_the_safe_form() {
        let cleaned = redact_detail(
            "could not connect to https://user:pw@example.com/r.git",
            &[],
            Some("https://user:pw@example.com/r.git"),
            Some("https://example.com/r.git"),
        );
        assert!(cleaned.contains("https://example.com/r.git"));
        assert!(!cleaned.contains("pw"));
    }
}
