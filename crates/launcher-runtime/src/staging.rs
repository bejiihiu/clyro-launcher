//! Staging directories that clean themselves up on failure.
//!
//! Installs never write into the final runtime directory. Files land in a
//! `runtime-staging` cache directory (or the legacy `<runtimes>/.staging` when
//! no cache is configured) and only move into place after every check has
//! passed. If anything returns early, the guard removes the staging tree.
//!
//! The cache variant holds a lease for the whole staged lifetime, so a
//! concurrent cleanup pass cannot delete a runtime while it is being verified.
//! The final move is still a rename on the same volume; the cross-volume
//! fallback copies into a sibling directory of the final path and renames that
//! into place, so the destination never appears half-written.

use std::io;
use std::path::{Path, PathBuf};

use launcher_cache::{CacheNamespace, ResourceLease, TempDirGuard};
use launcher_utils::remove_dir_all_retry;
use uuid::Uuid;

use crate::error::RuntimeError;

/// Owned staging directory under the runtimes root or the cache namespace.
pub(crate) struct StagingDir {
    path: PathBuf,
    cache: Option<TempDirGuard>,
    _lease: Option<ResourceLease>,
    keep: bool,
}

impl StagingDir {
    /// Create a fresh staging directory.
    ///
    /// With a cache namespace the directory is a leased `runtime-staging`
    /// resource; without one it keeps the historical `<runtimes>/.staging`
    /// layout.
    pub(crate) fn create(
        runtimes_root: &Path,
        cache: Option<&CacheNamespace>,
    ) -> Result<Self, RuntimeError> {
        if let Some(namespace) = cache {
            let guard = namespace.temp_dir("runtime")?;
            // the lease survives until commit/drop, so cleanup skips this tree
            let lease = guard.lease()?;
            return Ok(Self {
                path: guard.path().to_path_buf(),
                cache: Some(guard),
                _lease: Some(lease),
                keep: false,
            });
        }

        let parent = runtimes_root.join(".staging");
        std::fs::create_dir_all(&parent).map_err(|error| RuntimeError::io(&parent, error))?;
        let path = parent.join(Uuid::new_v4().simple().to_string());
        std::fs::create_dir(&path).map_err(|error| RuntimeError::io(&path, error))?;
        Ok(Self {
            path,
            cache: None,
            _lease: None,
            keep: false,
        })
    }

    /// Staging directory path.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Move this staging tree to its final location, replacing an old one.
    pub(crate) fn commit(self, final_path: &Path) -> Result<(), RuntimeError> {
        let mut this = self;
        move_tree(&this.path, final_path)?;
        this.keep = true;
        // release the lease before the guard so cachegirl can finish the
        // resource bookkeeping immediately
        this._lease.take();
        this.cache.take();
        Ok(())
    }

    /// Move one verified child out of this staging tree.
    ///
    /// Adoptium extracts the JDK into a subdirectory, so the whole staging tree
    /// cannot be renamed. The rest of the tree is still removed on drop.
    pub(crate) fn commit_subdir(
        self,
        source: &Path,
        final_path: &Path,
    ) -> Result<(), RuntimeError> {
        if !source.starts_with(&self.path) {
            return Err(RuntimeError::Staging {
                path: source.to_path_buf(),
                reason: "the source directory is outside the staging tree".to_owned(),
            });
        }
        move_tree(source, final_path)?;
        // the guard still owns the (now partial) staging root; drop removes it
        drop(self);
        Ok(())
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        // release first: a live lease makes cachegirl defer deletion
        self._lease.take();
        if self.cache.is_none() {
            // best effort: a failed cleanup must not mask the real error
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

/// Move a directory into place, with a same-directory copy fallback.
fn move_tree(source: &Path, final_path: &Path) -> Result<(), RuntimeError> {
    if final_path.exists() {
        remove_dir_all_retry(final_path)?;
    }
    if let Some(parent) = final_path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| RuntimeError::io(parent, error))?;
    }
    match std::fs::rename(source, final_path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
            copy_dir(source, final_path)?;
            remove_dir_all_retry(source)?;
            Ok(())
        }
        Err(error) => Err(RuntimeError::Staging {
            path: source.to_path_buf(),
            reason: format!(
                "could not move the verified tree to `{}`: {error}",
                final_path.display()
            ),
        }),
    }
}

/// Copy a tree into a fresh sibling directory, then rename it into place.
fn copy_dir(source: &Path, final_path: &Path) -> Result<(), RuntimeError> {
    let parent = final_path.parent().unwrap_or_else(|| Path::new("."));
    let staging = parent.join(format!(".clyro-move-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&staging).map_err(|error| RuntimeError::io(&staging, error))?;
    copy_dir_into(source, &staging)?;
    if final_path.exists() {
        remove_dir_all_retry(final_path)?;
    }
    std::fs::rename(&staging, final_path).map_err(|error| {
        let _ = std::fs::remove_dir_all(&staging);
        RuntimeError::Staging {
            path: final_path.to_path_buf(),
            reason: format!("could not publish the copied runtime: {error}"),
        }
    })
}

fn copy_dir_into(source: &Path, destination: &Path) -> Result<(), RuntimeError> {
    for entry in std::fs::read_dir(source).map_err(|error| RuntimeError::io(source, error))? {
        let entry = entry.map_err(|error| RuntimeError::io(source, error))?;
        let file_type = entry
            .file_type()
            .map_err(|error| RuntimeError::io(entry.path(), error))?;
        let target = destination.join(entry.file_name());
        if file_type.is_dir() {
            std::fs::create_dir_all(&target).map_err(|error| RuntimeError::io(&target, error))?;
            copy_dir_into(&entry.path(), &target)?;
        } else if file_type.is_symlink() {
            copy_symlink(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), &target)
                .map_err(|error| RuntimeError::io(&target, error))?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn copy_symlink(source: &Path, target: &Path) -> Result<(), RuntimeError> {
    let link = std::fs::read_link(source).map_err(|error| RuntimeError::io(source, error))?;
    std::os::unix::fs::symlink(link, target).map_err(|error| RuntimeError::io(target, error))
}

#[cfg(windows)]
fn copy_symlink(source: &Path, target: &Path) -> Result<(), RuntimeError> {
    let link = std::fs::read_link(source).map_err(|error| RuntimeError::io(source, error))?;
    std::os::windows::fs::symlink_file(&link, target)
        .or_else(|_| std::os::windows::fs::symlink_dir(&link, target))
        .map_err(|error| RuntimeError::io(target, error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use launcher_cache::{CacheConfig, CachePreset, LauncherCache};

    fn cache(root: &Path) -> LauncherCache {
        LauncherCache::open(CacheConfig {
            root: root.join("cache"),
            ..CacheConfig::default()
        })
        .expect("cache")
    }

    #[test]
    fn cache_staging_is_removed_on_drop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = cache(dir.path());
        let namespace = cache
            .preset(CachePreset::RuntimeStaging)
            .expect("namespace");
        let staging = StagingDir::create(dir.path(), Some(&namespace)).expect("staging");
        let path = staging.path().to_path_buf();
        std::fs::write(path.join("partial.bin"), b"x").expect("write");
        drop(staging);
        assert!(!path.exists(), "failed staging must leave nothing behind");
    }

    #[test]
    fn commit_moves_the_tree_and_clears_staging() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = cache(dir.path());
        let namespace = cache
            .preset(CachePreset::RuntimeStaging)
            .expect("namespace");
        let staging = StagingDir::create(dir.path(), Some(&namespace)).expect("staging");
        let path = staging.path().to_path_buf();
        std::fs::create_dir_all(path.join("bin")).expect("bin");
        std::fs::write(path.join("bin/java"), b"runtime").expect("write");
        let final_path = dir.path().join("runtimes/windows-x64/java-21");
        staging.commit(&final_path).expect("commit");
        assert!(final_path.join("bin/java").is_file());
        assert!(!path.exists());
    }

    #[test]
    fn a_lease_defers_cache_cleanup() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = cache(dir.path());
        let namespace = cache
            .preset(CachePreset::RuntimeStaging)
            .expect("namespace");
        let guard = namespace.temp_dir("leased").expect("temp dir");
        let path = guard.path().to_path_buf();
        let lease = guard.lease().expect("lease");
        drop(guard);
        let _ = cache.cleanup_expired().expect("cleanup");
        assert!(path.exists(), "a live lease must block deletion");
        drop(lease);
        let _ = cache.cleanup_expired().expect("cleanup");
        assert!(!path.exists(), "released resources are reclaimed");
    }
}
