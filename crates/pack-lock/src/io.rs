//! Reading and writing `pack.lock.json`.
//!
//! Reads go through `pack-core` so migrations and capability gates apply; writes
//! go through `launcher-utils` atomic replace so a crash never leaves a truncated
//! lock. There is no network access and no hidden path logic here: the caller owns
//! the path.

use std::path::{Path, PathBuf};

use pack_core::PackError;
use pack_core::model::lock::PackLock;
use thiserror::Error;

/// Why a lock file could not be read or written.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum LockIoError {
    /// Filesystem failure, including the path that failed.
    #[error("pack lock file `{path}`: {source}")]
    Io {
        /// File being accessed.
        path: PathBuf,
        /// Underlying filesystem error.
        #[source]
        source: launcher_utils::UtilsError,
    },

    /// The file is not valid UTF-8.
    #[error("pack lock file `{path}` is not valid UTF-8: {source}")]
    Utf8 {
        /// File being read.
        path: PathBuf,
        /// Decoding error.
        #[source]
        source: std::string::FromUtf8Error,
    },

    /// The document failed to parse, migrate or validate.
    #[error("pack lock file `{path}` is invalid: {source}")]
    Format {
        /// File being read or written.
        path: PathBuf,
        /// Parser or validator error.
        #[source]
        source: PackError,
    },
}

/// Reads `path`, applies `pack-core` migrations and validates the result.
///
/// Validation rejects a lock whose arrays are not in canonical order, so a file
/// that was hand-reordered is reported instead of silently normalized.
pub fn read_lock(path: impl AsRef<Path>) -> Result<PackLock, LockIoError> {
    let path = path.as_ref();
    let bytes = launcher_utils::fs::read(path).map_err(|source| LockIoError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let text = String::from_utf8(bytes).map_err(|source| LockIoError::Utf8 {
        path: path.to_path_buf(),
        source,
    })?;
    let parsed = pack_core::io::parse_lock(&text).map_err(|source| LockIoError::Format {
        path: path.to_path_buf(),
        source,
    })?;
    pack_core::validation::validate_lock(&parsed.lock).map_err(|source| LockIoError::Format {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(parsed.lock)
}

/// Validates `lock`, serializes it in canonical pretty JSON and writes it
/// atomically to `path`.
///
/// The input lock is not modified; sorting happens on a clone. Parent directories
/// are created by the shared atomic-write helper.
pub fn write_lock(path: impl AsRef<Path>, lock: &PackLock) -> Result<(), LockIoError> {
    let path = path.as_ref();
    pack_core::validation::validate_lock(lock).map_err(|source| LockIoError::Format {
        path: path.to_path_buf(),
        source,
    })?;
    let text = pack_core::io::serialize_lock(lock).map_err(|source| LockIoError::Format {
        path: path.to_path_buf(),
        source,
    })?;
    launcher_utils::fs::atomic_write(path, text.as_bytes()).map_err(|source| LockIoError::Io {
        path: path.to_path_buf(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LockBuilder;
    use crate::test_support::{artifact, lock_with, manifest, runtime, sha};

    fn temp_path(name: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(name);
        (dir, path)
    }

    #[test]
    fn atomic_write_then_reopen_roundtrips() {
        let (dir, path) = temp_path("pack.lock.json");
        let lock = LockBuilder::new(manifest())
            .runtime(runtime())
            .artifact(artifact("beta", "mods/beta.jar", &sha(2)))
            .artifact(artifact("alpha", "mods/alpha.jar", &sha(1)))
            .build()
            .expect("build");

        write_lock(&path, &lock).expect("write");
        let text = std::fs::read_to_string(&path).expect("read text");
        assert!(text.ends_with('\n'));
        assert!(text.contains("\"schemaVersion\": 1"));
        assert!(text.find("\"alpha\"").expect("alpha") < text.find("\"beta\"").expect("beta"));

        let reopened = read_lock(&path).expect("read");
        assert_eq!(reopened, lock);

        write_lock(&path, &reopened).expect("rewrite");
        assert_eq!(read_lock(&path).expect("re-read"), lock);

        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .expect("read dir")
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(launcher_utils::TEMP_PREFIX)
            })
            .collect();
        assert!(leftovers.is_empty(), "atomic write left temp files");
    }

    #[test]
    fn write_replaces_the_previous_document() {
        let (_dir, path) = temp_path("pack.lock.json");
        let first = lock_with(vec![artifact("alpha", "mods/alpha.jar", &sha(1))]);
        let second = lock_with(vec![
            artifact("alpha", "mods/alpha.jar", &sha(1)),
            artifact("beta", "mods/beta.jar", &sha(2)),
        ]);

        write_lock(&path, &first).expect("first write");
        write_lock(&path, &second).expect("second write");
        assert_eq!(read_lock(&path).expect("read"), second);
    }

    #[test]
    fn write_rejects_a_non_canonical_lock() {
        let (_dir, path) = temp_path("pack.lock.json");
        let mut lock = lock_with(vec![
            artifact("beta", "mods/beta.jar", &sha(2)),
            artifact("alpha", "mods/alpha.jar", &sha(1)),
        ]);
        lock.artifacts.reverse();
        let error = write_lock(&path, &lock).expect_err("order");
        assert!(matches!(error, LockIoError::Format { .. }));
        assert!(!path.exists());
    }

    #[test]
    fn read_rejects_broken_json_with_the_path() {
        let (_dir, path) = temp_path("pack.lock.json");
        std::fs::write(&path, b"{not json").expect("seed");
        let error = read_lock(&path).expect_err("json");
        match error {
            LockIoError::Format { path: reported, .. } => assert_eq!(reported, path),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn read_rejects_invalid_utf8() {
        let (_dir, path) = temp_path("pack.lock.json");
        std::fs::write(&path, [0xff, 0xfe, 0xfd]).expect("seed");
        assert!(matches!(
            read_lock(&path).expect_err("utf8"),
            LockIoError::Utf8 { .. }
        ));
    }
}
