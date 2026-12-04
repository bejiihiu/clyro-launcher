//! Safe directory scanning for override trees and repository files.
//!
//! The same guards an archive goes through apply to a directory a user points at:
//! entry count, total and per-file size, depth, path validation, symlink rejection
//! and case-collision detection. Files are hashed as they are indexed, so a caller
//! never has to re-read the tree to build a lock entry.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use launcher_utils::{HashAlgorithm, case_fold_key, hash_file, safe_join, validate_relative_path};
use pack_security::ArchiveLimits;
use tracing::trace;

use crate::error::FormatError;
use crate::model::{OverrideTree, PackFile};

/// Indexes every regular file under `root`, sorted by path.
///
/// Rejects symlinks, special files, paths that fail the shared relative-path gate,
/// duplicate or case-colliding names, and anything over the archive limits.
pub fn read_override_tree(
    root: &Path,
    limits: &ArchiveLimits,
) -> Result<OverrideTree, FormatError> {
    let metadata = fs::symlink_metadata(root).map_err(|source| io_error(root, source))?;
    if metadata.file_type().is_symlink() {
        return Err(FormatError::Symlink {
            path: root.to_path_buf(),
        });
    }
    if !metadata.is_dir() {
        return Err(FormatError::InvalidInput {
            detail: format!("{} is not a directory", root.display()),
        });
    }

    let mut walk = Walk {
        root,
        limits,
        entries: 0,
        total_bytes: 0,
        seen: BTreeMap::new(),
        files: Vec::new(),
        components: Vec::new(),
    };
    walk.visit(root, 1)?;

    let mut files = walk.files;
    files.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(OverrideTree {
        root: root.to_path_buf(),
        files,
    })
}

/// Async wrapper for callers that are already on a tokio runtime.
pub async fn read_override_tree_async(
    root: PathBuf,
    limits: ArchiveLimits,
) -> Result<OverrideTree, FormatError> {
    tokio::task::spawn_blocking(move || read_override_tree(&root, &limits))
        .await
        .map_err(|error| FormatError::Task {
            detail: error.to_string(),
        })?
}

struct Walk<'a> {
    root: &'a Path,
    limits: &'a ArchiveLimits,
    entries: usize,
    total_bytes: u64,
    seen: BTreeMap<String, String>,
    files: Vec<PackFile>,
    components: Vec<String>,
}

impl Walk<'_> {
    fn visit(&mut self, directory: &Path, depth: usize) -> Result<(), FormatError> {
        let entries = fs::read_dir(directory).map_err(|source| io_error(directory, source))?;
        for entry in entries {
            let entry = entry.map_err(|source| io_error(directory, source))?;
            self.entries += 1;
            if self.entries > self.limits.max_entries {
                return Err(FormatError::LimitExceeded {
                    path: entry.path(),
                    detail: format!("more than {} entries", self.limits.max_entries),
                });
            }

            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                return Err(FormatError::InvalidInput {
                    detail: format!(
                        "{} contains a name that is not valid UTF-8",
                        directory.display()
                    ),
                });
            };
            let file_type = entry
                .file_type()
                .map_err(|source| io_error(&entry.path(), source))?;
            if file_type.is_symlink() {
                return Err(FormatError::Symlink { path: entry.path() });
            }

            self.components.push(name.to_owned());
            let result = if file_type.is_dir() {
                if depth >= self.limits.max_depth {
                    Err(FormatError::LimitExceeded {
                        path: entry.path(),
                        detail: format!("deeper than {} levels", self.limits.max_depth),
                    })
                } else {
                    self.visit(&entry.path(), depth + 1)
                }
            } else if file_type.is_file() {
                self.push_file(&entry.path())
            } else {
                Err(FormatError::InvalidInput {
                    detail: format!(
                        "{} is not a regular file or directory",
                        entry.path().display()
                    ),
                })
            };
            self.components.pop();
            result?;
        }
        Ok(())
    }

    fn push_file(&mut self, absolute: &Path) -> Result<(), FormatError> {
        let relative_text = self.components.join("/");
        let relative = Path::new(&relative_text);
        validate_relative_path(relative).map_err(|error| FormatError::InvalidInput {
            detail: format!("unsafe content path `{relative_text}`: {error}"),
        })?;

        let metadata =
            fs::symlink_metadata(absolute).map_err(|source| io_error(absolute, source))?;
        if metadata.len() > self.limits.max_file_size {
            return Err(FormatError::LimitExceeded {
                path: absolute.to_path_buf(),
                detail: format!(
                    "{} bytes exceeds the {} byte per-file limit",
                    metadata.len(),
                    self.limits.max_file_size
                ),
            });
        }
        self.total_bytes = self.total_bytes.saturating_add(metadata.len());
        if self.total_bytes > self.limits.max_uncompressed_total {
            return Err(FormatError::LimitExceeded {
                path: absolute.to_path_buf(),
                detail: format!(
                    "content exceeds the {} byte total limit",
                    self.limits.max_uncompressed_total
                ),
            });
        }

        let key = case_fold_key(relative).map_err(|error| FormatError::InvalidInput {
            detail: format!("unsafe content path `{relative_text}`: {error}"),
        })?;
        if let Some(existing) = self.seen.insert(key, relative_text.clone()) {
            return Err(FormatError::CaseCollision {
                path: relative_text,
                existing,
            });
        }

        let safe = safe_join(self.root, relative).map_err(|error| FormatError::InvalidInput {
            detail: format!("unsafe content path `{relative_text}`: {error}"),
        })?;
        let resolved = launcher_utils::canonicalize_within(self.root, &safe).map_err(|error| {
            FormatError::InvalidInput {
                detail: format!("content path `{relative_text}` escapes its root: {error}"),
            }
        })?;
        let sha256 = hash_file(HashAlgorithm::Sha256, &resolved).map_err(|error| {
            FormatError::InvalidInput {
                detail: format!("could not hash {}: {error}", resolved.display()),
            }
        })?;

        trace!(path = %relative_text, size = metadata.len(), "indexed pack file");
        self.files
            .push(PackFile::new(relative_text, metadata.len(), sha256));
        Ok(())
    }
}

fn io_error(path: &Path, source: std::io::Error) -> FormatError {
    FormatError::Io {
        path: path.to_path_buf(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use launcher_utils::hash_file;

    fn write(path: &Path, contents: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("parent");
        }
        fs::write(path, contents).expect("write");
    }

    #[test]
    fn indexes_nested_files_with_sizes_and_hashes() {
        let temp = tempfile::tempdir().expect("tempdir");
        write(&temp.path().join("config/example.json"), b"{\"a\":1}");
        write(&temp.path().join("options.txt"), b"fov:90\n");

        let tree = read_override_tree(temp.path(), &ArchiveLimits::default()).expect("tree");
        assert_eq!(tree.files.len(), 2);
        assert_eq!(tree.files[0].path, "config/example.json");
        assert_eq!(tree.files[1].path, "options.txt");
        assert_eq!(tree.files[1].size, 7);
        assert_eq!(
            tree.files[1].sha256(),
            Some(
                hash_file(HashAlgorithm::Sha256, temp.path().join("options.txt"))
                    .expect("hash")
                    .as_str()
            )
        );
    }

    #[test]
    fn missing_root_is_a_typed_io_error() {
        let temp = tempfile::tempdir().expect("tempdir");
        let error = read_override_tree(&temp.path().join("nope"), &ArchiveLimits::default())
            .expect_err("missing");
        assert_eq!(error.code(), "io");
    }

    #[test]
    fn entry_limit_is_enforced() {
        let temp = tempfile::tempdir().expect("tempdir");
        write(&temp.path().join("a.txt"), b"a");
        write(&temp.path().join("b.txt"), b"b");
        let limits = ArchiveLimits {
            max_entries: 1,
            ..ArchiveLimits::default()
        };
        let error = read_override_tree(temp.path(), &limits).expect_err("limit");
        assert_eq!(error.code(), "limit_exceeded");
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_rejected() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::tempdir().expect("outside");
        write(&outside.path().join("secret.txt"), b"secret");
        symlink(outside.path(), temp.path().join("escape")).expect("symlink");

        let error = read_override_tree(temp.path(), &ArchiveLimits::default()).expect_err("link");
        assert_eq!(error.code(), "symlink");
    }

    #[test]
    fn async_wrapper_matches_the_sync_reader() {
        let temp = tempfile::tempdir().expect("tempdir");
        write(&temp.path().join("a.txt"), b"a");
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let tree = runtime
            .block_on(read_override_tree_async(
                temp.path().to_path_buf(),
                ArchiveLimits::default(),
            ))
            .expect("tree");
        assert_eq!(tree.files.len(), 1);
    }
}
