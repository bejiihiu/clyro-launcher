//! Bare repository cache under a configurable root.
//!
//! Layout: `<root>/packs/<id>/repository`, with `<root>/packs/<id>/.lock`
//! serialising clone/fetch across tasks and processes. The id is the sanitized
//! repository name plus a short SHA-256 of the raw remote URL, so two different
//! remotes with the same last segment never share a cache.
//!
//! The cache is deliberately bare: pack import only needs objects, refs and
//! trees, not a working directory. Publish flows use their own writer
//! repository and never mutate the cache.

use std::io::Cursor;
use std::path::{Path, PathBuf};

use credential_store::CredentialStore;
use launcher_utils::{FileLock, HashAlgorithm, hash_reader, remove_dir_all_retry};

use crate::config::GitConfig;
use crate::error::{GitError, GitErrorCategory, from_git2, redact_detail};
use crate::remote::{LoadedCredentials, RefSelector, RemoteRef};

/// How much history to fetch when a repository is first cloned.
///
/// libgit2 1.9 has no object-filter ("partial clone") support, so a blobless
/// clone is not exposed. Shallow clones are supported and are safe for a
/// branch/tag/HEAD because the requested tree is present; an arbitrary commit
/// forces a full clone instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloneMode {
    /// Full history and all refs. Required when an arbitrary commit is requested.
    Full,
    /// Shallow history. Safe for a branch/tag/HEAD because their trees are present.
    Shallow {
        /// Commits of history to keep.
        depth: u32,
    },
}

/// Clone behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClonePolicy {
    /// Full or shallow.
    pub mode: CloneMode,
    /// If the remote is unreachable but a valid cache exists, keep using it.
    pub allow_offline_reuse: bool,
}

impl Default for ClonePolicy {
    fn default() -> Self {
        Self {
            mode: CloneMode::Full,
            allow_offline_reuse: true,
        }
    }
}

/// Fetch behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FetchPolicy {
    /// If the remote is unreachable but a valid cache exists, report offline reuse.
    pub allow_offline_reuse: bool,
    /// Add a shallow depth to this fetch; `None` keeps the existing depth.
    pub shallow_depth: Option<u32>,
}

impl Default for FetchPolicy {
    fn default() -> Self {
        Self {
            allow_offline_reuse: true,
            shallow_depth: None,
        }
    }
}

/// Result of a fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FetchOutcome {
    /// Whether the remote was contacted and refs were updated.
    pub fetched: bool,
    /// Whether the cached copy was used because the network/auth failed.
    pub offline: bool,
}

/// A validated bare repository in the cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedRepository {
    key: String,
    directory: PathBuf,
    repository: PathBuf,
}

impl CachedRepository {
    /// Cache key (the directory name under `packs/`).
    pub fn key(&self) -> &str {
        &self.key
    }

    /// The `packs/<id>` directory.
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// The bare repository itself.
    pub fn path(&self) -> &Path {
        &self.repository
    }

    /// Open the repository after re-validating it.
    pub fn open(&self) -> Result<git2::Repository, GitError> {
        open_validated(&self.repository)
    }

    /// Whether the clone is shallow.
    pub fn is_shallow(&self) -> bool {
        self.repository.join("shallow").is_file()
    }
}

/// A cache root plus the naming/locking rules for pack repositories.
#[derive(Debug, Clone)]
pub struct RepositoryCache {
    root: PathBuf,
    config: GitConfig,
}

impl RepositoryCache {
    /// Create a cache rooted at `root`. The directory is created on first use.
    ///
    /// The transport starts in automatic proxy mode; use
    /// [`Self::with_config`] to hand it an explicit one.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            config: GitConfig::new(),
        }
    }

    /// Create a cache with explicit transport settings.
    pub fn with_config(root: impl Into<PathBuf>, config: GitConfig) -> Self {
        Self {
            root: root.into(),
            config,
        }
    }

    /// Configured root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Transport settings used for clone and fetch.
    pub fn config(&self) -> &GitConfig {
        &self.config
    }

    /// Replaces the transport settings.
    pub fn set_config(&mut self, config: GitConfig) {
        self.config = config;
    }

    /// `packs/<id>` for a remote.
    pub fn pack_directory(&self, remote: &RemoteRef) -> PathBuf {
        self.root.join("packs").join(pack_id(remote))
    }

    /// `packs/<id>/repository` for a remote.
    pub fn repository_path(&self, remote: &RemoteRef) -> PathBuf {
        self.pack_directory(remote).join("repository")
    }

    /// Clone if needed, reusing an existing valid repository.
    ///
    /// A commit selector forces a full clone: a shallow clone may not contain
    /// the requested object, and libgit2 cannot deepen an existing shallow repo.
    pub async fn ensure_cloned(
        &self,
        remote: &RemoteRef,
        store: &dyn CredentialStore,
        policy: ClonePolicy,
    ) -> Result<CachedRepository, GitError> {
        let credentials = remote.load_credentials(store).await?;
        let this = self.clone();
        let remote = remote.clone();
        let policy = if matches!(remote.selector, RefSelector::Commit(_)) {
            ClonePolicy {
                mode: CloneMode::Full,
                ..policy
            }
        } else {
            policy
        };

        tokio::task::spawn_blocking(move || {
            this.ensure_cloned_blocking(&remote, &credentials, policy)
        })
        .await
        .map_err(|error| GitError::Backend {
            category: GitErrorCategory::Io,
            detail: format!("clone worker failed: {error}"),
        })?
    }

    /// Fetch new refs into an existing cache.
    ///
    /// A missing or corrupt cache is rebuilt from the remote. A network or auth
    /// failure falls back to the cached copy when `policy.allow_offline_reuse`
    /// is set, because pack import is allowed to run offline.
    pub async fn fetch(
        &self,
        cached: &CachedRepository,
        remote: &RemoteRef,
        store: &dyn CredentialStore,
        policy: FetchPolicy,
    ) -> Result<FetchOutcome, GitError> {
        let credentials = remote.load_credentials(store).await?;
        let this = self.clone();
        let remote = remote.clone();
        let cached = cached.clone();

        tokio::task::spawn_blocking(move || {
            this.fetch_blocking(&cached, &remote, &credentials, policy)
        })
        .await
        .map_err(|error| GitError::Backend {
            category: GitErrorCategory::Io,
            detail: format!("fetch worker failed: {error}"),
        })?
    }

    fn ensure_cloned_blocking(
        &self,
        remote: &RemoteRef,
        credentials: &LoadedCredentials,
        policy: ClonePolicy,
    ) -> Result<CachedRepository, GitError> {
        let key = pack_id(remote);
        let directory = self.root.join("packs").join(&key);
        launcher_utils::create_dir_all(&directory)?;
        let _lock = FileLock::acquire_exclusive(directory.join(".lock"))?;
        let repository = directory.join("repository");

        if repository.exists() {
            let shallow_but_full_requested =
                matches!(policy.mode, CloneMode::Full) && repository.join("shallow").is_file();
            match open_validated(&repository) {
                Ok(_) if !shallow_but_full_requested => {
                    return Ok(CachedRepository {
                        key,
                        directory,
                        repository,
                    });
                }
                Ok(_) => {
                    tracing::info!(
                        remote = remote.url.display(),
                        "full history requested, replacing a shallow cache"
                    );
                    remove_dir_all_retry(&repository)?;
                }
                Err(error) => {
                    tracing::warn!(
                        remote = remote.url.display(),
                        reason = %error,
                        "cached repository is unusable, re-cloning"
                    );
                    remove_dir_all_retry(&repository)?;
                }
            }
        }

        self.clone_into(&directory, &repository, remote, credentials, policy.mode)?;
        open_validated(&repository)?;
        Ok(CachedRepository {
            key,
            directory,
            repository,
        })
    }

    fn clone_into(
        &self,
        _directory: &Path,
        repository: &Path,
        remote: &RemoteRef,
        credentials: &LoadedCredentials,
        mode: CloneMode,
    ) -> Result<(), GitError> {
        if repository.exists() {
            remove_dir_all_retry(repository)?;
        }

        // Clone straight into the final path. The pack lock serializes writers,
        // and a crash leaves a repository that `open_validated` rejects and the
        // next run re-clones. A temp-dir rename is not worth the Windows sharing
        // pain it causes while libgit2 still has the temp repo open.
        let mut mode = mode;
        if matches!(mode, CloneMode::Shallow { .. }) && remote.url.local_path().is_some() {
            // libgit2's local transport does not implement shallow fetch.
            tracing::debug!(
                remote = remote.url.display(),
                "local transport cannot shallow-clone, using a full clone"
            );
            mode = CloneMode::Full;
        }

        let mut options = git2::FetchOptions::new();
        options.remote_callbacks(callbacks(credentials));
        self.config.apply_fetch(&mut options);
        options.download_tags(git2::AutotagOption::All);
        if let CloneMode::Shallow { depth } = mode {
            if depth == 0 {
                return Err(GitError::Invalid {
                    reason: "shallow clone depth must be at least 1".to_owned(),
                });
            }
            options.depth(depth.min(i32::MAX as u32) as i32);
        }

        let result = git2::build::RepoBuilder::new()
            .bare(true)
            .fetch_options(options)
            .clone(remote.url.raw(), repository);

        if let Err(error) = result {
            let _ = remove_dir_all_retry(repository);
            return Err(from_git2(
                &error,
                remote.url.display(),
                Some(remote.url.raw()),
                !credentials.is_anonymous(),
                &credentials.secrets(),
            ));
        }

        if let Err(error) = open_validated(repository) {
            let _ = remove_dir_all_retry(repository);
            return Err(error);
        }
        Ok(())
    }

    fn fetch_blocking(
        &self,
        cached: &CachedRepository,
        remote: &RemoteRef,
        credentials: &LoadedCredentials,
        policy: FetchPolicy,
    ) -> Result<FetchOutcome, GitError> {
        let _lock = FileLock::acquire_exclusive(cached.directory.join(".lock"))?;

        if !cached.repository.exists() || open_validated(&cached.repository).is_err() {
            tracing::warn!(
                remote = remote.url.display(),
                "cache disappeared or is corrupt, rebuilding before fetch"
            );
            self.clone_into(
                &cached.directory,
                &cached.repository,
                remote,
                credentials,
                CloneMode::Full,
            )?;
            open_validated(&cached.repository)?;
            return Ok(FetchOutcome {
                fetched: true,
                offline: false,
            });
        }

        let repository = open_validated(&cached.repository)?;
        let mut git_remote = match repository.find_remote("origin") {
            Ok(remote) => remote,
            Err(_) => repository
                .remote("origin", remote.url.raw())
                .map_err(|error| {
                    from_git2(
                        &error,
                        remote.url.display(),
                        Some(remote.url.raw()),
                        true,
                        &[],
                    )
                })?,
        };

        let mut options = git2::FetchOptions::new();
        options.remote_callbacks(callbacks(credentials));
        self.config.apply_fetch(&mut options);
        options.download_tags(git2::AutotagOption::All);
        if let Some(depth) = policy.shallow_depth {
            if depth == 0 {
                return Err(GitError::Invalid {
                    reason: "shallow fetch depth must be at least 1".to_owned(),
                });
            }
            options.depth(depth.min(i32::MAX as u32) as i32);
        }

        let refspecs = ["+refs/heads/*:refs/heads/*", "+refs/tags/*:refs/tags/*"];
        match git_remote.fetch(&refspecs, Some(&mut options), None) {
            Ok(()) => Ok(FetchOutcome {
                fetched: true,
                offline: false,
            }),
            Err(error) => {
                let mapped = from_git2(
                    &error,
                    remote.url.display(),
                    Some(remote.url.raw()),
                    !credentials.is_anonymous(),
                    &credentials.secrets(),
                );
                if policy.allow_offline_reuse && is_offline_usable(&mapped) {
                    tracing::warn!(
                        remote = remote.url.display(),
                        reason = %mapped,
                        "fetch failed; using the cached copy offline"
                    );
                    Ok(FetchOutcome {
                        fetched: false,
                        offline: true,
                    })
                } else {
                    Err(mapped)
                }
            }
        }
    }
}

fn is_offline_usable(error: &GitError) -> bool {
    matches!(
        error.category(),
        GitErrorCategory::Network | GitErrorCategory::AuthRequired | GitErrorCategory::AuthDenied
    )
}

/// Stable cache directory name: readable prefix + 12 hex chars of SHA-256(URL).
pub fn pack_id(remote: &RemoteRef) -> String {
    let name = launcher_utils::sanitize_file_name(&remote.url.name_hint());
    let name = name.chars().take(48).collect::<String>();
    let digest = hash_reader(
        HashAlgorithm::Sha256,
        Cursor::new(remote.url.raw().as_bytes()),
    )
    .unwrap_or_else(|_| "000000000000".to_owned());
    let prefix = digest.get(..12).unwrap_or("000000000000");
    format!("{name}-{prefix}")
}

/// Open a repository and check the few invariants that a half-written clone
/// breaks. `Repository::open` alone accepts some damaged layouts.
fn open_validated(path: &Path) -> Result<git2::Repository, GitError> {
    if !path.join("objects").is_dir() {
        return Err(GitError::Corrupt {
            detail: format!("{} has no objects directory", path.display()),
        });
    }
    let repository = git2::Repository::open(path).map_err(|error| GitError::Corrupt {
        detail: redact_detail(error.message(), &[], None, None),
    })?;
    if !repository.is_bare() {
        return Err(GitError::Corrupt {
            detail: format!("{} is not a bare repository", path.display()),
        });
    }
    repository
        .find_reference("HEAD")
        .map_err(|error| GitError::Corrupt {
            detail: redact_detail(error.message(), &[], None, None),
        })?;
    repository.odb().map_err(|error| GitError::Corrupt {
        detail: redact_detail(error.message(), &[], None, None),
    })?;
    Ok(repository)
}

/// libgit2 credential callback. The closure only reads the already-loaded
/// secret; it never formats it.
fn callbacks<'a>(credentials: &'a LoadedCredentials) -> git2::RemoteCallbacks<'a> {
    let mut callbacks = git2::RemoteCallbacks::new();
    callbacks.credentials(move |_url, username_from_url, allowed| {
        use crate::remote::LoadedAuth;

        let username = credentials
            .username()
            .or(username_from_url)
            .unwrap_or("git");

        match credentials.auth() {
            LoadedAuth::None => Err(git2::Error::from_str(
                "authentication required but no credential source was configured",
            )),
            LoadedAuth::UserPass(secret) => {
                let _ = allowed;
                git2::Cred::userpass_plaintext(username, secret.expose())
            }
            LoadedAuth::SshAgent => git2::Cred::ssh_key_from_agent(username),
        }
    });
    callbacks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_id_is_readable_and_stable() {
        let a = RemoteRef::new("https://example.com/team/my-pack.git").unwrap();
        let b = RemoteRef::new("https://example.com/other/my-pack.git").unwrap();
        let id_a = pack_id(&a);
        let id_b = pack_id(&b);
        assert!(id_a.starts_with("my-pack-"));
        assert_ne!(id_a, id_b);
        assert_eq!(id_a, pack_id(&a));
        assert!(!id_a.contains('/'));
    }

    #[test]
    fn pack_id_hides_userinfo() {
        let remote =
            RemoteRef::new("https://alice:s3cr3t@example.com/team/my-pack.git?x=1").unwrap();
        let id = pack_id(&remote);
        assert!(!id.contains("s3cr3t"));
        assert!(!id.contains("alice"));
        assert!(id.starts_with("my-pack-"));
    }
}
