//! Provider configuration.

use std::path::{Component, Path, PathBuf};

use repository_git::GitConfig;

use crate::error::GitError;

/// Default per-blob safety bound.
pub const DEFAULT_MAX_BLOB_BYTES: u64 = 256 * 1024 * 1024;

/// Where the Git cache lives and how large one blob may be.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitProviderConfig {
    /// Root for bare mirrors and the content-addressed blob cache.
    pub cache_dir: PathBuf,
    /// Largest blob the provider will materialize.
    pub max_blob_bytes: u64,
    /// Transport settings for the bare mirrors (explicit proxy or automatic).
    ///
    /// The default is automatic, so the provider keeps libgit2's platform
    /// behaviour. A launcher-wide proxy is forwarded through
    /// [`GitProviderConfig::with_git_config`].
    pub git: GitConfig,
}

impl GitProviderConfig {
    /// Builds a config with the default blob limit and automatic transport.
    pub fn new(cache_dir: impl Into<PathBuf>) -> Self {
        Self {
            cache_dir: cache_dir.into(),
            max_blob_bytes: DEFAULT_MAX_BLOB_BYTES,
            git: GitConfig::new(),
        }
    }

    /// Overrides the blob limit.
    pub fn with_max_blob_bytes(mut self, limit: u64) -> Self {
        self.max_blob_bytes = limit;
        self
    }

    /// Replaces the transport settings used for clone and fetch.
    #[must_use]
    pub fn with_git_config(mut self, git: GitConfig) -> Self {
        self.git = git;
        self
    }

    /// Validates the cache root and the limit.
    pub fn validate(&self) -> Result<(), GitError> {
        if self.cache_dir.as_os_str().is_empty() {
            return Err(GitError::InvalidConfig {
                detail: "cacheDir must not be empty".to_owned(),
            });
        }
        if !self.cache_dir.is_absolute() {
            return Err(GitError::InvalidConfig {
                detail: "cacheDir must be an absolute path".to_owned(),
            });
        }
        for component in self.cache_dir.components() {
            if matches!(component, Component::ParentDir) {
                return Err(GitError::InvalidConfig {
                    detail: "cacheDir must not contain `..`".to_owned(),
                });
            }
        }
        if self.max_blob_bytes == 0 {
            return Err(GitError::InvalidConfig {
                detail: "maxBlobBytes must be greater than zero".to_owned(),
            });
        }
        if self.max_blob_bytes > pack_core::model::hashes::MAX_ARTIFACT_SIZE {
            return Err(GitError::InvalidConfig {
                detail: format!(
                    "maxBlobBytes must not exceed {}",
                    pack_core::model::hashes::MAX_ARTIFACT_SIZE
                ),
            });
        }
        Ok(())
    }

    /// Root for bare repository mirrors.
    pub(crate) fn repos_dir(&self) -> PathBuf {
        self.cache_dir.join("repos")
    }

    /// Root for the content-addressed blob cache.
    pub(crate) fn blobs_dir(&self) -> PathBuf {
        self.cache_dir.join("blobs")
    }

    /// Root for per-repository locks.
    pub(crate) fn locks_dir(&self) -> PathBuf {
        self.cache_dir.join("locks")
    }

    /// Rejects `..` so a caller can never point the cache outside its root.
    pub(crate) fn ensure_within_cache(&self, path: &Path) -> Result<(), GitError> {
        if path.starts_with(&self.cache_dir) {
            Ok(())
        } else {
            Err(GitError::InvalidConfig {
                detail: "cache path escaped the configured root".to_owned(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_defaults_to_automatic() {
        let config = GitProviderConfig::new(std::env::temp_dir().join("git-provider-cache"));
        assert!(config.git.is_automatic());
        assert_eq!(config.git.proxy_endpoint(), None);
    }

    #[test]
    fn debug_shows_the_redacted_proxy_only() {
        let git = GitConfig::with_proxy("http://127.0.0.1:3128").expect("valid proxy");
        let config = GitProviderConfig::new(std::env::temp_dir().join("git-provider-cache"))
            .with_git_config(git);

        let rendered = format!("{config:?}");
        assert!(rendered.contains("http://127.0.0.1:3128"), "{rendered}");
        assert!(!rendered.contains("127.0.0.1:3128/"), "{rendered}");
    }
}
