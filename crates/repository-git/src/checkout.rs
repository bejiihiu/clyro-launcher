//! Materialize a commit into a staging directory for pack import.
//!
//! This is not `Repository::checkout`: that writes a working tree and follows
//! gitlink/symlink semantics we do not want here. The walk below validates every
//! entry name, rejects symbolic links and submodules outright, bounds the total
//! bytes and writes with `launcher_utils::atomic_write`, so a failed import
//! leaves complete files, never half-written ones.
//!
//! A pre-existing staging directory must be empty. That makes the "no clobber"
//! rule explicit and keeps a hostile symlink in a reused directory from
//! redirecting a write.

use std::path::{Path, PathBuf};

use launcher_utils::{
    atomic_write, canonicalize_within, create_dir_all, safe_join, validate_relative_path,
};

use crate::cache::CachedRepository;
use crate::error::{GitError, from_git2_local};
use crate::read::{CommitId, resolve};
use crate::remote::RefSelector;

/// Bounds for a checkout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckoutLimits {
    /// Maximum size of one file.
    pub max_file_bytes: u64,
    /// Maximum sum of all file sizes.
    pub max_total_bytes: u64,
    /// Maximum number of tree entries visited.
    pub max_entries: usize,
}

impl Default for CheckoutLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: 512 * 1024 * 1024,
            max_total_bytes: 4 * 1024 * 1024 * 1024,
            max_entries: 100_000,
        }
    }
}

/// What was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckoutReport {
    /// Files written.
    pub files: usize,
    /// Directories created (including empty trees).
    pub directories: usize,
    /// Total bytes written.
    pub bytes: u64,
}

/// Resolve a branch/tag/commit selector and check it out.
pub fn checkout_selector(
    repo: &CachedRepository,
    selector: &RefSelector,
    destination: impl AsRef<Path>,
    limits: CheckoutLimits,
) -> Result<CheckoutReport, GitError> {
    let commit = resolve(repo, selector)?;
    checkout(repo, &commit, destination, limits)
}

/// Check out `commit` into `destination`.
pub fn checkout(
    repo: &CachedRepository,
    commit: &CommitId,
    destination: impl AsRef<Path>,
    limits: CheckoutLimits,
) -> Result<CheckoutReport, GitError> {
    let destination = destination.as_ref();
    prepare_destination(destination)?;

    let repository = repo.open()?;
    let oid = git2::Oid::from_str(commit.as_str()).map_err(|_| GitError::Invalid {
        reason: format!("`{commit}` is not an object id this libgit2 build understands"),
    })?;
    let commit_object = repository
        .find_commit(oid)
        .map_err(|_| GitError::NotFound {
            what: format!("commit {}", commit.short()),
        })?;
    let tree = commit_object
        .tree()
        .map_err(|error| from_git2_local(&error, "the commit tree"))?;

    let mut report = CheckoutReport {
        files: 0,
        directories: 0,
        bytes: 0,
    };
    let mut entries = 0usize;
    materialize(
        &repository,
        &tree,
        Path::new(""),
        destination,
        limits,
        &mut entries,
        &mut report,
    )?;
    Ok(report)
}

fn prepare_destination(destination: &Path) -> Result<(), GitError> {
    match std::fs::symlink_metadata(destination) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(GitError::UnsafePath {
                    path: destination.display().to_string(),
                });
            }
            if !metadata.is_dir() {
                return Err(GitError::Invalid {
                    reason: format!("{} exists and is not a directory", destination.display()),
                });
            }
            let mut entries =
                std::fs::read_dir(destination).map_err(|error| GitError::io(destination, error))?;
            if entries.next().is_some() {
                return Err(GitError::Dirty {
                    detail: format!("{} is not empty", destination.display()),
                });
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            create_dir_all(destination)?;
            Ok(())
        }
        Err(error) => Err(GitError::io(destination, error)),
    }
}

#[allow(clippy::too_many_arguments)]
fn materialize(
    repository: &git2::Repository,
    tree: &git2::Tree<'_>,
    prefix: &Path,
    destination: &Path,
    limits: CheckoutLimits,
    entries: &mut usize,
    report: &mut CheckoutReport,
) -> Result<(), GitError> {
    for entry in tree {
        *entries += 1;
        if *entries > limits.max_entries {
            return Err(GitError::TooLarge {
                path: prefix.display().to_string(),
                size: *entries as u64,
                limit: limits.max_entries as u64,
            });
        }

        let name = entry.name().map_err(|_| GitError::UnsafePath {
            path: format!("{}<non-utf8 entry>", prefix.display()),
        })?;
        let relative = prefix.join(name);
        validate_relative_path(&relative).map_err(|_| GitError::UnsafePath {
            path: relative.display().to_string(),
        })?;

        match entry.kind() {
            Some(git2::ObjectType::Tree) => {
                prepare_directory(destination, &relative)?;
                report.directories += 1;
                let subtree = repository
                    .find_tree(entry.id())
                    .map_err(|error| from_git2_local(&error, "a subtree"))?;
                materialize(
                    repository,
                    &subtree,
                    &relative,
                    destination,
                    limits,
                    entries,
                    report,
                )?;
            }
            Some(git2::ObjectType::Blob) => {
                if entry.filemode() == i32::from(git2::FileMode::Link) {
                    return Err(GitError::Unsupported {
                        feature: "checking out a symbolic link from a pack repository",
                    });
                }
                let blob = repository
                    .find_blob(entry.id())
                    .map_err(|error| from_git2_local(&error, "a tree blob"))?;
                let size = blob.size() as u64;
                if size > limits.max_file_bytes {
                    return Err(GitError::TooLarge {
                        path: relative.display().to_string(),
                        size,
                        limit: limits.max_file_bytes,
                    });
                }
                if report.bytes.saturating_add(size) > limits.max_total_bytes {
                    return Err(GitError::TooLarge {
                        path: relative.display().to_string(),
                        size: report.bytes.saturating_add(size),
                        limit: limits.max_total_bytes,
                    });
                }

                let target = checked_target(destination, &relative)?;
                if let Some(parent) = target.parent() {
                    create_dir_all(parent)?;
                }
                atomic_write(&target, blob.content())?;
                set_executable(&target, entry.filemode())?;
                report.files += 1;
                report.bytes += size;
            }
            Some(git2::ObjectType::Commit) => {
                return Err(GitError::Unsupported {
                    feature: "checking out a submodule gitlink from a pack repository",
                });
            }
            _ => {
                return Err(GitError::Unsupported {
                    feature: "an unknown tree entry kind",
                });
            }
        }
    }
    Ok(())
}

fn prepare_directory(destination: &Path, relative: &Path) -> Result<PathBuf, GitError> {
    let target = checked_target(destination, relative)?;
    create_dir_all(&target)?;
    Ok(target)
}

fn checked_target(destination: &Path, relative: &Path) -> Result<PathBuf, GitError> {
    let joined = safe_join(destination, relative).map_err(|_| GitError::UnsafePath {
        path: relative.display().to_string(),
    })?;
    canonicalize_within(destination, &joined).map_err(|_| GitError::UnsafePath {
        path: relative.display().to_string(),
    })
}

#[cfg(unix)]
fn set_executable(path: &Path, mode: i32) -> Result<(), GitError> {
    use std::os::unix::fs::PermissionsExt;

    if mode == i32::from(git2::FileMode::BlobExecutable) {
        let mut permissions = std::fs::metadata(path)
            .map_err(|error| GitError::io(path, error))?
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(path, permissions).map_err(|error| GitError::io(path, error))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn set_executable(_path: &Path, _mode: i32) -> Result<(), GitError> {
    Ok(())
}
