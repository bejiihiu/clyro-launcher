//! Blocking Git cache operations.
//!
//! The provider is async, but libgit2 is not. Everything here runs inside
//! `spawn_blocking`, holds one advisory lock per repository, and returns a
//! `CachedBlob` whose path is already on disk.

use std::path::{Path, PathBuf};

use git2::build::RepoBuilder;
use git2::{AutotagOption, ErrorCode, FetchOptions, ObjectType, Oid, Repository};
use launcher_utils::FileLock;
use repository_git::GitConfig;
use sha2::{Digest, Sha256};

use crate::config::GitProviderConfig;
use crate::error::{GitError, backend_message};

/// A blob materialized under the provider cache.
pub(crate) struct CachedBlob {
    /// Path to the cached bytes.
    pub path: PathBuf,
    /// Blob size.
    pub size: u64,
    /// SHA-256 of the cached bytes.
    pub sha256: String,
}

/// Resolves one immutable blob. `expected_sha256` is checked when present.
pub(crate) fn resolve_blob(
    config: &GitProviderConfig,
    repository: &str,
    commit: &str,
    path: &str,
    expected_sha256: Option<&str>,
) -> Result<CachedBlob, GitError> {
    let oid = parse_full_commit(commit)?;
    let repo_digest = hex::encode(Sha256::digest(repository.as_bytes()));
    let repo_dir = config.repos_dir().join(format!("{repo_digest}.git"));
    let lock_path = config.locks_dir().join(format!("{repo_digest}.lock"));
    config.ensure_within_cache(&repo_dir)?;
    config.ensure_within_cache(&lock_path)?;

    for dir in [config.repos_dir(), config.blobs_dir(), config.locks_dir()] {
        launcher_utils::create_dir_all(&dir).map_err(|error| GitError::Io {
            path: dir.clone(),
            source: std::io::Error::other(error.to_string()),
        })?;
    }

    let _lock = FileLock::acquire_exclusive(&lock_path).map_err(|error| GitError::Io {
        path: lock_path.clone(),
        source: std::io::Error::other(error.to_string()),
    })?;

    let repo = open_or_clone(repository, &repo_dir, &config.git)?;
    let commit = find_commit_or_fetch(&repo, repository, oid, commit, &config.git)?;
    let tree = commit.tree().map_err(|error| GitError::Backend {
        repository: repository.to_owned(),
        message: backend_message(&error),
    })?;

    let entry = tree.get_path(Path::new(path)).map_err(|error| {
        if error.code() == ErrorCode::NotFound {
            GitError::PathMissing {
                repository: repository.to_owned(),
                commit: commit.id().to_string(),
                path: path.to_owned(),
            }
        } else {
            GitError::Backend {
                repository: repository.to_owned(),
                message: backend_message(&error),
            }
        }
    })?;

    let object_id = entry.id();
    let odb = repo.odb().map_err(|error| GitError::Backend {
        repository: repository.to_owned(),
        message: backend_message(&error),
    })?;
    let (header_size, object_type) =
        odb.read_header(object_id)
            .map_err(|error| GitError::Backend {
                repository: repository.to_owned(),
                message: backend_message(&error),
            })?;
    if object_type != ObjectType::Blob {
        return Err(GitError::NotABlob {
            path: path.to_owned(),
            commit: commit.id().to_string(),
        });
    }
    let size = header_size as u64;
    if size > config.max_blob_bytes {
        return Err(GitError::TooLarge {
            path: path.to_owned(),
            size,
            limit: config.max_blob_bytes,
        });
    }

    let blob = repo
        .find_blob(object_id)
        .map_err(|error| GitError::Backend {
            repository: repository.to_owned(),
            message: backend_message(&error),
        })?;
    let data = blob.content();
    if data.len() as u64 > config.max_blob_bytes {
        return Err(GitError::TooLarge {
            path: path.to_owned(),
            size: data.len() as u64,
            limit: config.max_blob_bytes,
        });
    }
    let sha256 = hex::encode(Sha256::digest(data));

    if let Some(expected) = expected_sha256
        && !launcher_utils::constant_time_eq_hex(expected, &sha256)
    {
        return Err(GitError::HashMismatch {
            path: path.to_owned(),
            expected: expected.to_owned(),
            actual: sha256.clone(),
        });
    }

    let blob_path = config
        .blobs_dir()
        .join("sha256")
        .join(&sha256[..2])
        .join(&sha256);
    config.ensure_within_cache(&blob_path)?;

    let needs_write = match std::fs::metadata(&blob_path) {
        Ok(metadata) => metadata.len() != size || !metadata.is_file(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(error) => {
            return Err(GitError::Io {
                path: blob_path,
                source: error,
            });
        }
    };
    if needs_write {
        launcher_utils::atomic_write(&blob_path, data).map_err(|error| GitError::Io {
            path: blob_path.clone(),
            source: std::io::Error::other(error.to_string()),
        })?;
    }

    Ok(CachedBlob {
        path: blob_path,
        size,
        sha256,
    })
}

fn parse_full_commit(commit: &str) -> Result<Oid, GitError> {
    if commit.len() != 40 || !commit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(GitError::InvalidCommit {
            commit: commit.to_owned(),
        });
    }
    Oid::from_str(commit).map_err(|_| GitError::InvalidCommit {
        commit: commit.to_owned(),
    })
}

fn open_or_clone(
    repository: &str,
    repo_dir: &Path,
    git: &GitConfig,
) -> Result<Repository, GitError> {
    match Repository::open(repo_dir) {
        Ok(repo) if repo.is_bare() => Ok(repo),
        Ok(_) => Err(GitError::InvalidConfig {
            detail: format!(
                "cache entry `{}` is not a bare repository",
                repo_dir.display()
            ),
        }),
        Err(_) => {
            if repo_dir.exists() {
                // a half-written cache entry is disposable; never let it wedge
                // every future resolve of this repository
                let _ = launcher_utils::remove_dir_all_retry(repo_dir);
            }
            let mut options = FetchOptions::new();
            git.apply_fetch(&mut options);
            RepoBuilder::new()
                .bare(true)
                .fetch_options(options)
                .clone(repository, repo_dir)
                .map_err(|error| GitError::Fetch {
                    repository: repository.to_owned(),
                    message: backend_message(&error),
                })
        }
    }
}

fn find_commit_or_fetch<'repo>(
    repo: &'repo Repository,
    repository: &str,
    oid: Oid,
    commit_text: &str,
    git: &GitConfig,
) -> Result<git2::Commit<'repo>, GitError> {
    match repo.find_commit(oid) {
        Ok(commit) => Ok(commit),
        Err(error) if error.code() == ErrorCode::NotFound => {
            fetch_all(repo, repository, git)?;
            repo.find_commit(oid).map_err(|error| {
                if error.code() == ErrorCode::NotFound {
                    GitError::CommitNotFound {
                        repository: repository.to_owned(),
                        commit: commit_text.to_owned(),
                    }
                } else {
                    GitError::Backend {
                        repository: repository.to_owned(),
                        message: backend_message(&error),
                    }
                }
            })
        }
        Err(error) => Err(GitError::Backend {
            repository: repository.to_owned(),
            message: backend_message(&error),
        }),
    }
}

fn fetch_all(repo: &Repository, repository: &str, git: &GitConfig) -> Result<(), GitError> {
    let mut remote = match repo.find_remote("origin") {
        Ok(remote) => remote,
        Err(_) => repo
            .remote("origin", repository)
            .map_err(|error| GitError::Fetch {
                repository: repository.to_owned(),
                message: backend_message(&error),
            })?,
    };
    let mut options = FetchOptions::new();
    git.apply_fetch(&mut options);
    options.download_tags(AutotagOption::All);
    remote
        .fetch(
            &["+refs/heads/*:refs/heads/*", "+refs/tags/*:refs/tags/*"],
            Some(&mut options),
            None,
        )
        .map_err(|error| GitError::Fetch {
            repository: repository.to_owned(),
            message: backend_message(&error),
        })
}
