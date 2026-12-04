//! Placing immutable CAS objects into instance directories.
//!
//! Hard links are the cheap path: the object store owns the only writable
//! handle and every instance sees the same bytes without a second copy. They
//! are only used for files that are never modified afterwards; user data
//! (configs, worlds, mods the user edits) must go through a normal copy.
//!
//! Cross-volume roots and filesystems without hard links fall back to an
//! atomic copy. Reflink (copy-on-write) is attempted where the platform
//! supports it, but it is never required.

use std::io;
use std::path::Path;

use launcher_utils::{copy_atomic, remove_file_retry};
use reflink_copy::{ReflinkSupport, check_reflink_support, reflink_or_copy};

use crate::error::StorageError;

/// How a CAS object should be made available at a destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LinkPolicy {
    /// Hard link when possible, reflink or copy otherwise.
    Auto,
    /// Prefer a hard link, fall back to copy when the filesystem refuses.
    HardLink,
    /// Always copy, never share the inode.
    Copy,
    /// Prefer a reflink, fall back to copy.
    Reflink,
}

/// What actually happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LinkMethod {
    /// The destination shares the source inode.
    HardLink,
    /// The destination is a copy-on-write clone.
    Reflink,
    /// The bytes were copied.
    Copy,
}

/// Link or copy an immutable object into `destination`.
///
/// `source` must be a file in the content-addressed store. Do not call this
/// with an instance-owned file: a hard link would let the game modify the
/// shared object for every other instance.
pub fn link_into(
    source: impl AsRef<Path>,
    destination: impl AsRef<Path>,
    policy: LinkPolicy,
) -> Result<LinkMethod, StorageError> {
    let source = source.as_ref();
    let destination = destination.as_ref();
    if source.as_os_str().is_empty() || destination.as_os_str().is_empty() {
        return Err(StorageError::InvalidPath {
            path: format!("{} -> {}", source.display(), destination.display()),
            reason: "source and destination must be non-empty".to_owned(),
        });
    }

    let metadata = std::fs::metadata(source).map_err(|error| StorageError::io(source, error))?;
    if !metadata.is_file() {
        return Err(StorageError::InvalidPath {
            path: source.display().to_string(),
            reason: "link source is not a regular file".to_owned(),
        });
    }

    ensure_parent(destination)?;

    match policy {
        LinkPolicy::Copy => copy(source, destination),
        LinkPolicy::HardLink | LinkPolicy::Auto => {
            if same_volume(source, destination) {
                match hard_link(source, destination) {
                    Ok(()) => return Ok(LinkMethod::HardLink),
                    Err(_) if policy == LinkPolicy::HardLink => {
                        // same volume but the filesystem still said no (permissions,
                        // FAT/exFAT, a directory in the way). copy is the safe answer.
                        return copy(source, destination);
                    }
                    Err(_) => {}
                }
            }
            reflink_or_copy_fallback(source, destination)
        }
        LinkPolicy::Reflink => reflink_or_copy_fallback(source, destination),
    }
}

/// Remove a link or file, refusing to delete a directory tree.
pub fn unlink(path: impl AsRef<Path>) -> Result<(), StorageError> {
    let path = path.as_ref();
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.is_dir() && !metadata.file_type().is_symlink() {
                return Err(StorageError::InvalidPath {
                    path: path.display().to_string(),
                    reason: "refusing to unlink a directory".to_owned(),
                });
            }
            remove_file_retry(path).map_err(StorageError::from)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(StorageError::io(path, error)),
    }
}

fn copy(source: &Path, destination: &Path) -> Result<LinkMethod, StorageError> {
    copy_atomic(source, destination).map_err(StorageError::from)?;
    Ok(LinkMethod::Copy)
}

fn hard_link(source: &Path, destination: &Path) -> io::Result<()> {
    remove_existing(destination)?;
    std::fs::hard_link(source, destination)
}

fn remove_existing(destination: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(destination) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => Err(
            io::Error::new(io::ErrorKind::IsADirectory, "destination is a directory"),
        ),
        Ok(_) => std::fs::remove_file(destination),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn reflink_or_copy_fallback(source: &Path, destination: &Path) -> Result<LinkMethod, StorageError> {
    if let Err(error) = remove_existing(destination) {
        return Err(StorageError::io(destination, error));
    }
    match reflink_or_copy(source, destination) {
        Ok(None) => Ok(LinkMethod::Reflink),
        Ok(Some(_)) => Ok(LinkMethod::Copy),
        Err(_) => copy(source, destination),
    }
}

fn ensure_parent(path: &Path) -> Result<(), StorageError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|error| StorageError::io(parent, error))?;
    }
    Ok(())
}

fn same_volume(source: &Path, destination: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let source_meta = match std::fs::metadata(source) {
            Ok(metadata) => metadata,
            Err(_) => return true,
        };
        let destination_meta = match std::fs::metadata(destination).or_else(|_| {
            destination
                .parent()
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
                .and_then(std::fs::metadata)
        }) {
            Ok(metadata) => metadata,
            Err(_) => return true,
        };
        source_meta.dev() == destination_meta.dev()
    }

    #[cfg(windows)]
    {
        // std's volume serial is behind an unstable feature, so compare the
        // drive/UNC prefix instead. Unknown/new paths just let hard_link decide.
        use std::path::Component;

        fn prefix(path: &Path) -> Option<String> {
            match path.components().next()? {
                Component::Prefix(prefix) => {
                    Some(prefix.as_os_str().to_string_lossy().into_owned())
                }
                _ => None,
            }
        }

        match (prefix(source), prefix(destination)) {
            (Some(left), Some(right)) => left.eq_ignore_ascii_case(&right),
            _ => true,
        }
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = (source, destination);
        true
    }
}

/// Whether the platform reports reflink support for a pair of paths.
///
/// Exposed for diagnostics; a `false` result only means the launcher will copy.
pub fn reflink_supported(source: impl AsRef<Path>, destination: impl AsRef<Path>) -> bool {
    matches!(
        check_reflink_support(source.as_ref(), destination.as_ref()),
        Ok(ReflinkSupport::Supported)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_volume_hard_link_shares_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("object.bin");
        let destination = dir.path().join("instance/mods/object.bin");
        std::fs::write(&source, b"immutable bytes").expect("write");

        let method = link_into(&source, &destination, LinkPolicy::HardLink).expect("link");
        assert_eq!(method, LinkMethod::HardLink);
        assert_eq!(
            std::fs::read(&destination).expect("read"),
            b"immutable bytes"
        );

        // a hard link keeps the bytes alive after the object name disappears
        std::fs::remove_file(&source).expect("remove source");
        assert_eq!(
            std::fs::read(&destination).expect("read"),
            b"immutable bytes"
        );
    }

    #[test]
    fn auto_prefers_a_hard_link_on_one_volume() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("object.bin");
        let destination = dir.path().join("out/object.bin");
        std::fs::write(&source, b"abc").expect("write");

        let method = link_into(&source, &destination, LinkPolicy::Auto).expect("auto");
        assert_eq!(method, LinkMethod::HardLink);
    }

    #[test]
    fn copy_policy_never_shares_the_inode() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("object.bin");
        let destination = dir.path().join("out/object.bin");
        std::fs::write(&source, b"abc").expect("write");

        let method = link_into(&source, &destination, LinkPolicy::Copy).expect("copy");
        assert_eq!(method, LinkMethod::Copy);
        std::fs::write(&destination, b"changed").expect("write destination");
        assert_eq!(std::fs::read(&source).expect("read"), b"abc");
    }

    #[test]
    fn reflink_policy_falls_back_to_a_real_copy() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("object.bin");
        let destination = dir.path().join("out/object.bin");
        std::fs::write(&source, b"abc").expect("write");

        let method = link_into(&source, &destination, LinkPolicy::Reflink).expect("reflink");
        assert!(matches!(method, LinkMethod::Copy | LinkMethod::Reflink));
        assert_eq!(std::fs::read(&destination).expect("read"), b"abc");
    }

    #[test]
    fn unlink_is_idempotent_and_refuses_directories() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("file.bin");
        std::fs::write(&file, b"x").expect("write");
        unlink(&file).expect("first unlink");
        unlink(&file).expect("second unlink");

        let directory = dir.path().join("dir");
        std::fs::create_dir(&directory).expect("mkdir");
        assert!(unlink(&directory).is_err());
    }

    #[test]
    fn link_source_must_be_a_regular_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let error = link_into(dir.path(), dir.path().join("out"), LinkPolicy::Copy)
            .expect_err("directory source");
        assert!(matches!(error, StorageError::InvalidPath { .. }));
    }
}
