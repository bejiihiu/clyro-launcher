//! Reading a native pack from a directory or archive.
//!
//! The order is deliberate: gate the container, materialize content, parse and
//! validate both documents, then verify every file the lock claims to own before
//! handing anything back. A pack that references a file it does not carry is
//! broken, not "mostly fine", so it fails with the path that is missing.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use launcher_utils::{HashAlgorithm, hash_file, safe_join};
use pack_core::{ArtifactSource, PackError, PackLock, PackManifest, io as pack_io, validation};
use pack_format_api::{
    EmbeddedFile, FormatError, FormatKind, ImportInput, NormalizedPack, OverrideTree,
    OverrideTrees, PackFile, Provenance, read_override_tree,
};
use pack_security::{
    ArchiveLimits, ArchiveReport, ExtractOptions, SecurityError, extract_path, extract_reader,
    inspect_path, inspect_reader,
};

use crate::{FILES_DIR, LOCK_FILE, MANIFEST_FILE, MAX_DOCUMENT_BYTES};

pub(crate) fn import_blocking(input: &ImportInput) -> Result<NormalizedPack, FormatError> {
    let limits = input.effective_limits();
    let (root, warnings) = materialize(input, &limits)?;

    let manifest_text = read_document(&root, MANIFEST_FILE)?;
    let lock_text = read_document(&root, LOCK_FILE)?;
    let manifest = pack_io::parse_manifest(&manifest_text)?.manifest;
    let lock = pack_io::parse_lock(&lock_text)?.lock;

    validation::validate_manifest(&manifest)?;
    validation::validate_lock(&lock)?;
    validation::validate_pair(&manifest, &lock)?;

    let mut warnings = warnings;
    let overrides = collect_overrides(&root, &manifest, &lock, &limits, &mut warnings)?;
    let embedded = collect_embedded(&root, &lock)?;
    let repository_files = collect_repository_files(&root, &embedded, &limits)?;

    tracing::debug!(
        pack = %manifest.id,
        version = %manifest.version,
        files = overrides.all_files().count() + repository_files.len(),
        embedded = embedded.len(),
        "native pack imported"
    );

    Ok(NormalizedPack {
        manifest,
        lock,
        overrides,
        embedded,
        repository_files,
        warnings,
        provenance: Provenance {
            format: FormatKind::Native,
            origin: input.origin.clone(),
        },
        content_root: root,
    })
}

fn materialize(
    input: &ImportInput,
    limits: &ArchiveLimits,
) -> Result<(PathBuf, Vec<String>), FormatError> {
    if let Some(bytes) = &input.bytes {
        let staging = input
            .staging_dir
            .as_ref()
            .ok_or_else(|| FormatError::StagingRequired {
                path: input.path.clone(),
            })?;
        prepare_staging(staging)?;

        let report = match inspect_reader(Cursor::new(bytes), limits) {
            Ok(report) => report,
            Err(SecurityError::Zip { .. }) => {
                return Err(FormatError::NotRecognized {
                    detail: format!("{} is not a ZIP archive", input.path.display()),
                });
            }
            Err(error) => return Err(error.into()),
        };
        extract_reader(Cursor::new(bytes), staging, limits, &ExtractOptions::new())?;
        return Ok((canonical_dir(staging)?, archive_warnings(&report)));
    }

    let metadata = fs::symlink_metadata(&input.path).map_err(|source| FormatError::Io {
        path: input.path.clone(),
        source,
    })?;
    if metadata.file_type().is_symlink() {
        return Err(FormatError::Symlink {
            path: input.path.clone(),
        });
    }

    if metadata.is_dir() {
        return Ok((canonical_dir(&input.path)?, Vec::new()));
    }
    if !metadata.is_file() {
        return Err(FormatError::InvalidInput {
            detail: format!(
                "{} is neither a directory nor a regular file",
                input.path.display()
            ),
        });
    }

    let staging = input
        .staging_dir
        .as_ref()
        .ok_or_else(|| FormatError::StagingRequired {
            path: input.path.clone(),
        })?;
    prepare_staging(staging)?;

    let report = match inspect_path(&input.path, limits) {
        Ok(report) => report,
        Err(SecurityError::Zip { .. }) => {
            return Err(FormatError::NotRecognized {
                detail: format!("{} is not a ZIP archive", input.path.display()),
            });
        }
        Err(error) => return Err(error.into()),
    };
    extract_path(&input.path, staging, limits, &ExtractOptions::new())?;
    Ok((canonical_dir(staging)?, archive_warnings(&report)))
}

fn prepare_staging(staging: &Path) -> Result<(), FormatError> {
    match fs::symlink_metadata(staging) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(FormatError::Symlink {
                    path: staging.to_path_buf(),
                });
            }
            if !metadata.is_dir() {
                return Err(FormatError::InvalidInput {
                    detail: format!("{} is not a directory", staging.display()),
                });
            }
            let mut entries = fs::read_dir(staging).map_err(|source| FormatError::Io {
                path: staging.to_path_buf(),
                source,
            })?;
            if entries.next().is_some() {
                return Err(FormatError::StagingNotEmpty {
                    path: staging.to_path_buf(),
                });
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(staging).map_err(|source| FormatError::Io {
                path: staging.to_path_buf(),
                source,
            })?;
        }
        Err(source) => {
            return Err(FormatError::Io {
                path: staging.to_path_buf(),
                source,
            });
        }
    }
    Ok(())
}

fn canonical_dir(path: &Path) -> Result<PathBuf, FormatError> {
    fs::canonicalize(path).map_err(|source| FormatError::Io {
        path: path.to_path_buf(),
        source,
    })
}

fn archive_warnings(report: &ArchiveReport) -> Vec<String> {
    report
        .warnings
        .iter()
        .map(|warning| warning.to_string())
        .collect()
}

fn read_document(root: &Path, name: &str) -> Result<String, FormatError> {
    let path = root.join(name);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(FormatError::NotRecognized {
                detail: format!("{name} is missing from the pack root"),
            });
        }
        Err(source) => {
            return Err(FormatError::Io {
                path: path.clone(),
                source,
            });
        }
    };
    if metadata.file_type().is_symlink() {
        return Err(FormatError::Symlink { path });
    }
    if !metadata.is_file() {
        return Err(FormatError::NotRecognized {
            detail: format!("{name} is missing from the pack root"),
        });
    }
    if metadata.len() > MAX_DOCUMENT_BYTES {
        return Err(FormatError::LimitExceeded {
            path,
            detail: format!("{name} is larger than {MAX_DOCUMENT_BYTES} bytes"),
        });
    }
    fs::read_to_string(&path).map_err(|source| FormatError::Io { path, source })
}

fn collect_overrides(
    root: &Path,
    manifest: &PackManifest,
    lock: &PackLock,
    limits: &ArchiveLimits,
    warnings: &mut Vec<String>,
) -> Result<OverrideTrees, FormatError> {
    let layers: [(&str, &str, &Vec<pack_core::OverrideEntry>); 3] = [
        (
            "common",
            manifest.overrides.common.as_str(),
            &lock.overrides.common,
        ),
        (
            "client",
            manifest.overrides.client.as_str(),
            &lock.overrides.client,
        ),
        (
            "server",
            manifest.overrides.server.as_str(),
            &lock.overrides.server,
        ),
    ];

    let mut trees = Vec::with_capacity(3);
    for (label, layout, expected) in layers {
        let layer_root =
            safe_join(root, Path::new(layout)).map_err(|error| FormatError::InvalidInput {
                detail: format!("override layout `{layout}` is not usable: {error}"),
            })?;

        let tree = match fs::symlink_metadata(&layer_root) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(FormatError::Symlink { path: layer_root });
                }
                if !metadata.is_dir() {
                    return Err(FormatError::InvalidInput {
                        detail: format!("override root `{layout}` is not a directory"),
                    });
                }
                read_override_tree(&layer_root, limits)?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if expected.is_empty() {
                    OverrideTree::empty(layer_root)
                } else {
                    return Err(FormatError::MissingContent { path: layer_root });
                }
            }
            Err(source) => {
                return Err(FormatError::Io {
                    path: layer_root,
                    source,
                });
            }
        };

        verify_layer(&tree, expected, layout, warnings)?;
        trees.push((label, tree));
    }

    let mut trees = trees.into_iter();
    let Some((_, common)) = trees.next() else {
        return Err(FormatError::InvalidInput {
            detail: "override layers were not collected".to_owned(),
        });
    };
    let Some((_, client)) = trees.next() else {
        return Err(FormatError::InvalidInput {
            detail: "override layers were not collected".to_owned(),
        });
    };
    let Some((_, server)) = trees.next() else {
        return Err(FormatError::InvalidInput {
            detail: "override layers were not collected".to_owned(),
        });
    };
    Ok(OverrideTrees {
        common,
        client,
        server,
    })
}

fn verify_layer(
    tree: &OverrideTree,
    expected: &[pack_core::OverrideEntry],
    layout: &str,
    warnings: &mut Vec<String>,
) -> Result<(), FormatError> {
    let mut by_path: BTreeMap<&str, &PackFile> = tree
        .files
        .iter()
        .map(|file| (file.path.as_str(), file))
        .collect();

    for entry in expected {
        let label = format!("{layout}/{}", entry.path);
        let Some(file) = by_path.remove(entry.path.as_str()) else {
            return Err(FormatError::MissingContent {
                path: PathBuf::from(&label),
            });
        };
        if file.size != entry.size {
            return Err(FormatError::IntegrityMismatch {
                path: PathBuf::from(&label),
                expected: format!("{} bytes", entry.size),
                actual: format!("{} bytes", file.size),
            });
        }
        let expected_hash = entry
            .hashes
            .sha256()
            .ok_or_else(|| PackError::MissingHash {
                item: entry.label(),
                algorithm: "sha256",
            })?;
        let actual = file.sha256().ok_or_else(|| PackError::MissingHash {
            item: label.clone(),
            algorithm: "sha256",
        })?;
        if actual != expected_hash {
            return Err(FormatError::IntegrityMismatch {
                path: PathBuf::from(&label),
                expected: expected_hash.to_owned(),
                actual: actual.to_owned(),
            });
        }
    }

    for extra in by_path.into_keys() {
        warnings.push(format!(
            "override `{layout}/{extra}` is on disk but not listed in the lock"
        ));
    }
    Ok(())
}

fn collect_embedded(root: &Path, lock: &PackLock) -> Result<Vec<EmbeddedFile>, FormatError> {
    let mut seen: BTreeMap<String, EmbeddedFile> = BTreeMap::new();
    for artifact in &lock.artifacts {
        let ArtifactSource::Embedded { path } = &artifact.source else {
            continue;
        };

        let absolute =
            safe_join(root, Path::new(path)).map_err(|error| FormatError::InvalidInput {
                detail: format!("embedded path `{path}` is not usable: {error}"),
            })?;
        let metadata = fs::symlink_metadata(&absolute).map_err(|source| FormatError::Io {
            path: absolute.clone(),
            source,
        })?;
        if metadata.file_type().is_symlink() {
            return Err(FormatError::Symlink { path: absolute });
        }
        if !metadata.is_file() {
            return Err(FormatError::MissingContent { path: absolute });
        }
        if metadata.len() != artifact.size {
            return Err(FormatError::IntegrityMismatch {
                path: absolute,
                expected: format!("{} bytes", artifact.size),
                actual: format!("{} bytes", metadata.len()),
            });
        }

        let actual = hash_file(HashAlgorithm::Sha256, &absolute).map_err(|error| {
            FormatError::InvalidInput {
                detail: format!("could not hash {}: {error}", absolute.display()),
            }
        })?;
        let expected = artifact
            .hashes
            .sha256()
            .ok_or_else(|| PackError::MissingHash {
                item: artifact.label(),
                algorithm: "sha256",
            })?;
        if actual != expected {
            return Err(FormatError::IntegrityMismatch {
                path: absolute,
                expected: expected.to_owned(),
                actual,
            });
        }

        seen.entry(path.clone()).or_insert_with(|| EmbeddedFile {
            path: path.clone(),
            size: artifact.size,
            hashes: artifact.hashes.clone(),
            artifact_id: Some(artifact.id.clone()),
        });
    }
    Ok(seen.into_values().collect())
}

fn collect_repository_files(
    root: &Path,
    embedded: &[EmbeddedFile],
    limits: &ArchiveLimits,
) -> Result<Vec<PackFile>, FormatError> {
    let files_root = root.join(FILES_DIR);
    match fs::symlink_metadata(&files_root) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(FormatError::Symlink { path: files_root });
            }
            if !metadata.is_dir() {
                return Err(FormatError::InvalidInput {
                    detail: format!("{FILES_DIR} is not a directory"),
                });
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(FormatError::Io {
                path: files_root,
                source,
            });
        }
    }

    let embedded_paths: BTreeSet<&str> = embedded.iter().map(|file| file.path.as_str()).collect();
    let tree = read_override_tree(&files_root, limits)?;
    let mut files = Vec::new();
    for file in tree.files {
        let full_path = format!("{FILES_DIR}/{}", file.path);
        if embedded_paths.contains(full_path.as_str()) {
            continue;
        }
        files.push(PackFile {
            path: full_path,
            ..file
        });
    }
    files.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_document_is_not_recognized() {
        let temp = tempfile::tempdir().expect("tempdir");
        let error = read_document(temp.path(), MANIFEST_FILE).expect_err("missing");
        assert_eq!(error.code(), "not_recognized");
    }
}
