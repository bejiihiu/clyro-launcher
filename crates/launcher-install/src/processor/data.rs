//! Extracting the installer-owned files processors read.
//!
//! Forge installers carry two kinds of payload the engine needs:
//!
//! - `maven/**` — libraries that are not published separately (the 1.12.2
//!   forge jar only exists here), plus processor jars and their dependencies.
//! - `data/*.lzma` and friends referenced by `install_profile.json` `data`
//!   entries of the form `/data/client.lzma`.
//!
//! Extraction re-checks every entry even though [`launcher_metadata::InstallerArchive`]
//! already validated the central directory: the archive is hostile input, and a
//! second gate is cheap. Everything lands under the staging root through
//! `launcher_utils::safe_join`.

use std::collections::{BTreeSet, HashSet};
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use launcher_utils::safe_join;
use zip::ZipArchive;

use super::error::ProcessorError;

const MAX_ENTRIES: usize = 8192;
const MAX_ENTRY_BYTES: u64 = 64 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 512 * 1024 * 1024;

/// Extract the whole embedded maven tree and the installer paths referenced by data.
///
/// `data_paths` uses installer-relative names without a leading slash, exactly
/// as `DataValue::InstallerPath` stores them.
pub(super) fn extract_installer_payload(
    installer_path: &Path,
    staging: &Path,
    data_paths: &BTreeSet<String>,
) -> Result<(), ProcessorError> {
    let file = File::open(installer_path)
        .map_err(|error| super::error::io_error(installer_path, error))?;
    let mut archive = ZipArchive::new(file).map_err(|error| ProcessorError::Archive {
        message: error.to_string(),
    })?;
    if archive.len() > MAX_ENTRIES {
        return Err(ProcessorError::Archive {
            message: format!(
                "installer has {} entries, over the {MAX_ENTRIES} limit",
                archive.len()
            ),
        });
    }

    let library_root = staging.join("libraries");
    let data_root = staging.join("installer");
    let mut extracted_data = HashSet::new();
    let mut total = 0u64;

    for index in 0..archive.len() {
        let mut entry = archive
            .by_index(index)
            .map_err(|error| ProcessorError::Archive {
                message: error.to_string(),
            })?;
        let name = entry
            .name()
            .map_err(|error| ProcessorError::Archive {
                message: error.to_string(),
            })?
            .into_owned();
        if entry.is_dir() {
            continue;
        }
        if entry.is_symlink() || entry.encrypted() {
            return Err(ProcessorError::InstallerEntry {
                entry: name,
                message: "symlink or encrypted entry".to_owned(),
            });
        }
        let enclosed = entry
            .enclosed_name()
            .ok_or_else(|| ProcessorError::InstallerEntry {
                entry: name.clone(),
                message: "entry escapes the archive root".to_owned(),
            })?;
        let relative = enclosed.to_string_lossy().replace('\\', "/");
        launcher_utils::paths::validate_relative_path(Path::new(&relative)).map_err(|error| {
            ProcessorError::InstallerEntry {
                entry: name.clone(),
                message: error.to_string(),
            }
        })?;

        let target = if let Some(maven_relative) = relative.strip_prefix("maven/") {
            if maven_relative.is_empty() {
                continue;
            }
            safe_join(&library_root, maven_relative).map_err(|error| {
                ProcessorError::InstallerEntry {
                    entry: name.clone(),
                    message: error.to_string(),
                }
            })?
        } else if data_paths.contains(&relative) {
            extracted_data.insert(relative.clone());
            safe_join(&data_root, &relative).map_err(|error| ProcessorError::InstallerEntry {
                entry: name.clone(),
                message: error.to_string(),
            })?
        } else {
            continue;
        };

        if entry.size() > MAX_ENTRY_BYTES {
            return Err(ProcessorError::InstallerEntry {
                entry: name,
                message: format!("declared size {} is over the limit", entry.size()),
            });
        }
        total = total.saturating_add(entry.size());
        if total > MAX_TOTAL_BYTES {
            return Err(ProcessorError::Archive {
                message: format!("installer expands past the {MAX_TOTAL_BYTES} byte limit"),
            });
        }

        copy_entry(&mut entry, &target, &name)?;
    }

    if let Some(missing) = data_paths
        .iter()
        .find(|path| !extracted_data.contains(*path))
    {
        return Err(ProcessorError::InstallerEntry {
            entry: missing.clone(),
            message: "referenced by installer data but not present in the archive".to_owned(),
        });
    }
    Ok(())
}

fn copy_entry(entry: &mut impl Read, target: &Path, name: &str) -> Result<(), ProcessorError> {
    let parent = target
        .parent()
        .ok_or_else(|| ProcessorError::InstallerEntry {
            entry: name.to_owned(),
            message: "target has no parent directory".to_owned(),
        })?;
    std::fs::create_dir_all(parent).map_err(|error| super::error::io_error(parent, error))?;

    let file_name = target
        .file_name()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_else(|| "entry".to_owned());
    let temp = parent.join(format!(
        ".{file_name}.tmp-{}-{}",
        std::process::id(),
        sanitize_suffix(name)
    ));

    let result = (|| -> io::Result<u64> {
        let mut file = File::create(&temp)?;
        let mut limited = entry.take(MAX_ENTRY_BYTES + 1);
        let copied = io::copy(&mut limited, &mut file)?;
        file.sync_all()?;
        Ok(copied)
    })();

    let copied = match result {
        Ok(copied) => copied,
        Err(error) => {
            let _ = std::fs::remove_file(&temp);
            return Err(super::error::io_error(&temp, error));
        }
    };
    if copied > MAX_ENTRY_BYTES {
        let _ = std::fs::remove_file(&temp);
        return Err(ProcessorError::InstallerEntry {
            entry: name.to_owned(),
            message: format!("expanded to {copied} bytes, over the limit"),
        });
    }
    if target.exists() {
        let _ = std::fs::remove_file(target);
    }
    if let Err(error) = std::fs::rename(&temp, target) {
        let _ = std::fs::remove_file(&temp);
        return Err(super::error::io_error(target, error));
    }
    Ok(())
}

fn sanitize_suffix(name: &str) -> String {
    name.chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '_' })
        .take(32)
        .collect()
}
