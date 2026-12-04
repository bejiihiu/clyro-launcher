//! Durable filesystem primitives.
//!
//! Everything that must not half-exist goes through a temp file in the same
//! directory, gets flushed and synced, and is then renamed over the target.
//! Renames within one directory are atomic on every filesystem we care about;
//! the cross-device path falls back to copy-then-rename with the temp file on
//! the destination side.
//!
//! Windows note: `FILE_FLAG_DELETE_ON_CLOSE`/sharing quirks mean another process
//! may briefly hold a directory or file. Removal helpers therefore retry a few
//! times on `PermissionDenied` instead of failing the whole install.

use std::io::{self, Read, Write};
use std::path::Path;
use std::time::Duration;

use crate::error::{Result, UtilsError};

/// Prefix used for every temp file this crate creates.
pub const TEMP_PREFIX: &str = ".clyro-tmp-";

/// How many times a Windows-flavoured removal is retried.
const REMOVE_ATTEMPTS: u32 = 5;

/// The parent directory to use for a path, falling back to the current directory.
fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// Make sure the immediate parent of `path` exists.
fn ensure_parent(path: &Path) -> Result<()> {
    let parent = parent_dir(path);
    if !parent.as_os_str().is_empty() && !parent.exists() {
        std::fs::create_dir_all(parent).map_err(|e| UtilsError::io(parent, e))?;
    }
    Ok(())
}

/// A collision-resistant temp file name with the given prefix.
///
/// The name is not created on disk; it is for callers that need to hand a
/// unique path to an external tool. Internal writes use `tempfile` instead.
pub fn unique_temp_name(prefix: &str) -> String {
    let safe_prefix: String = prefix
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    format!(".{safe_prefix}-{}.tmp", uuid::Uuid::new_v4().simple())
}

/// Create a directory tree, with the path in the error if it fails.
pub fn create_dir_all(path: impl AsRef<Path>) -> Result<()> {
    let path = path.as_ref();
    std::fs::create_dir_all(path).map_err(|e| UtilsError::io(path, e))
}

/// Write `bytes` to `path` atomically.
///
/// The temporary file lives in the target directory, so the final rename never
/// crosses a filesystem boundary. Parent directories are created as needed.
pub fn atomic_write(path: impl AsRef<Path>, bytes: &[u8]) -> Result<()> {
    let path = path.as_ref();
    ensure_parent(path)?;
    let parent = parent_dir(path);

    let mut temp = tempfile::Builder::new()
        .prefix(TEMP_PREFIX)
        .tempfile_in(parent)
        .map_err(|e| UtilsError::io(path, e))?;

    temp.write_all(bytes).map_err(|e| UtilsError::io(path, e))?;
    temp.as_file_mut()
        .flush()
        .map_err(|e| UtilsError::io(path, e))?;
    temp.as_file()
        .sync_all()
        .map_err(|e| UtilsError::io(path, e))?;

    temp.persist(path)
        .map_err(|error| UtilsError::io(path, error.error))?;
    sync_parent(path)
}

/// Move a prepared temp file onto its final name.
///
/// Same-directory renames replace the destination atomically (Rust maps this
/// to `MoveFileExW(MOVEFILE_REPLACE_EXISTING)` on Windows). If the two paths
/// are on different devices the data is copied to a second temp file beside the
/// destination, synced, renamed, and the original temp is removed.
pub fn atomic_replace(temp: impl AsRef<Path>, final_path: impl AsRef<Path>) -> Result<()> {
    let temp = temp.as_ref();
    let final_path = final_path.as_ref();
    ensure_parent(final_path)?;

    match std::fs::rename(temp, final_path) {
        Ok(()) => sync_parent(final_path),
        Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
            copy_atomic(temp, final_path)?;
            remove_file_retry(temp)
        }
        Err(error) => Err(UtilsError::io(final_path, error)),
    }
}

/// Copy a file through a temp file in the destination directory.
///
/// Returns the number of bytes copied. The destination is replaced atomically.
pub fn copy_atomic(source: impl AsRef<Path>, destination: impl AsRef<Path>) -> Result<u64> {
    let source = source.as_ref();
    let destination = destination.as_ref();
    ensure_parent(destination)?;
    let parent = parent_dir(destination);

    let mut input = std::fs::File::open(source).map_err(|e| UtilsError::io(source, e))?;
    let mut temp = tempfile::Builder::new()
        .prefix(TEMP_PREFIX)
        .tempfile_in(parent)
        .map_err(|e| UtilsError::io(destination, e))?;

    let copied = io::copy(&mut input, &mut temp).map_err(|e| UtilsError::io(destination, e))?;
    temp.as_file_mut()
        .flush()
        .map_err(|e| UtilsError::io(destination, e))?;
    temp.as_file()
        .sync_all()
        .map_err(|e| UtilsError::io(destination, e))?;
    temp.persist(destination)
        .map_err(|error| UtilsError::io(destination, error.error))?;
    sync_parent(destination)?;
    Ok(copied)
}

/// Remove a file, tolerating the transient sharing violations Windows throws.
///
/// A missing file is success: removal is idempotent by design.
pub fn remove_file_retry(path: impl AsRef<Path>) -> Result<()> {
    let path = path.as_ref();
    let mut attempt = 1;
    loop {
        match std::fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) if is_transient_remove_error(&error) && attempt < REMOVE_ATTEMPTS => {
                std::thread::sleep(Duration::from_millis(10 * u64::from(attempt)));
                attempt += 1;
            }
            Err(error) => return Err(UtilsError::io(path, error)),
        }
    }
}

/// Remove a directory tree, with the same idempotent/retry behaviour as
/// [`remove_file_retry`].
pub fn remove_dir_all_retry(path: impl AsRef<Path>) -> Result<()> {
    let path = path.as_ref();
    let mut attempt = 1;
    loop {
        match std::fs::remove_dir_all(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) if is_transient_remove_error(&error) && attempt < REMOVE_ATTEMPTS => {
                std::thread::sleep(Duration::from_millis(10 * u64::from(attempt)));
                attempt += 1;
            }
            Err(error) => return Err(UtilsError::io(path, error)),
        }
    }
}

fn is_transient_remove_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::Interrupted
    )
}

/// Flush a directory entry so a rename survives a power cut.
///
/// Windows has no directory fsync in the standard library, so this is a no-op
/// there; NTFS journals the rename itself.
pub fn sync_parent(path: impl AsRef<Path>) -> Result<()> {
    let path = path.as_ref();
    let parent = parent_dir(path);
    sync_dir(parent).map_err(|e| UtilsError::io(parent, e))
}

#[cfg(unix)]
fn sync_dir(path: &Path) -> io::Result<()> {
    let directory = std::fs::File::open(path)?;
    directory.sync_all()
}

#[cfg(not(unix))]
fn sync_dir(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// Read a whole file, with the path attached to any error.
pub fn read(path: impl AsRef<Path>) -> Result<Vec<u8>> {
    let path = path.as_ref();
    std::fs::read(path).map_err(|e| UtilsError::io(path, e))
}

/// Read a file into a caller-provided buffer, with the path attached.
pub fn read_to_end(path: impl AsRef<Path>, buffer: &mut Vec<u8>) -> Result<u64> {
    let path = path.as_ref();
    let mut file = std::fs::File::open(path).map_err(|e| UtilsError::io(path, e))?;
    let before = buffer.len() as u64;
    file.read_to_end(buffer)
        .map_err(|e| UtilsError::io(path, e))?;
    Ok(buffer.len() as u64 - before)
}

/// Size of a regular file in bytes.
pub fn file_size(path: impl AsRef<Path>) -> Result<u64> {
    let path = path.as_ref();
    std::fs::metadata(path)
        .map(|meta| meta.len())
        .map_err(|e| UtilsError::io(path, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_creates_parents_and_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/deep/file.txt");
        atomic_write(&path, b"first").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"first");
        atomic_write(&path, b"second").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
    }

    #[test]
    fn atomic_replace_replaces_existing_destination() {
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join("payload.tmp");
        let final_path = dir.path().join("payload.bin");
        std::fs::write(&temp, b"new").unwrap();
        std::fs::write(&final_path, b"old").unwrap();
        atomic_replace(&temp, &final_path).unwrap();
        assert_eq!(std::fs::read(&final_path).unwrap(), b"new");
        assert!(!temp.exists());
    }

    #[test]
    fn copy_atomic_copies_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.bin");
        let destination = dir.path().join("out/copy.bin");
        std::fs::write(&source, b"copy me").unwrap();
        let copied = copy_atomic(&source, &destination).unwrap();
        assert_eq!(copied, 7);
        assert_eq!(std::fs::read(&destination).unwrap(), b"copy me");
    }

    #[test]
    fn removal_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("gone.txt");
        remove_file_retry(&file).unwrap();
        std::fs::write(&file, b"x").unwrap();
        remove_file_retry(&file).unwrap();
        assert!(!file.exists());

        let tree = dir.path().join("tree/sub");
        create_dir_all(&tree).unwrap();
        std::fs::write(tree.join("f"), b"x").unwrap();
        remove_dir_all_retry(dir.path().join("tree")).unwrap();
        remove_dir_all_retry(dir.path().join("tree")).unwrap();
        assert!(!dir.path().join("tree").exists());
    }

    #[test]
    fn temp_names_are_unique_and_safe() {
        let a = unique_temp_name("mods/list");
        let b = unique_temp_name("mods/list");
        assert_ne!(a, b);
        assert!(a.starts_with(".mods-list-"));
        assert!(a.ends_with(".tmp"));
        assert!(!a.contains('/'));
        assert!(!a.contains('\\'));
    }

    #[test]
    fn sync_parent_does_not_blow_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        std::fs::write(&path, b"x").unwrap();
        sync_parent(&path).unwrap();
    }

    #[test]
    fn file_size_and_read_helpers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data");
        std::fs::write(&path, b"12345").unwrap();
        assert_eq!(file_size(&path).unwrap(), 5);
        assert_eq!(read(&path).unwrap(), b"12345");

        let mut buf = Vec::new();
        let n = read_to_end(&path, &mut buf).unwrap();
        assert_eq!(n, 5);
        assert_eq!(buf, b"12345");
    }
}
