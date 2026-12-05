//! Reading a CurseForge pack into the normalized model.
//!
//! Import is network-free by design. `files[]` carries only numeric project/file
//! ids, so the draft lock records [`ArtifactSource::CurseForge`] verbatim and
//! leaves the name, size and hashes unresolved. The provider resolves them later;
//! this crate never invents a download URL or a digest. The single `overrides/`
//! tree does travel inside the archive, so it is materialized and hashed here.
//!
//! Order is: gate the ZIP, extract into the caller's staging directory, parse and
//! validate the manifest, map files/loader, collect overrides, then let
//! `pack-lock` assemble and validate the draft. Hostile or contradictory input
//! stops before a lock is returned.

use std::collections::BTreeSet;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use pack_core::{
    Artifact, ArtifactHashes, ArtifactKind, ArtifactSource, GameRef, LoaderRef, LockStage,
    LockedRuntime, OverrideEntry, OverrideLayout, OverrideSet, PackError, PackLock, PackManifest,
    Side, validation,
};
use pack_format_api::{
    FormatError, FormatKind, ImportInput, NormalizedPack, OverrideTree, OverrideTrees, PackFile,
    Provenance, read_override_tree,
};
use pack_security::{
    ArchiveLimits, ExtractOptions, SecurityError, extract_path, extract_reader, inspect_path,
    inspect_reader,
};

use crate::detect::MAX_DOCUMENT_BYTES;
use crate::manifest::{
    CurseForgeManifest, MANIFEST_FILE, MANIFEST_TYPE, SUPPORTED_MANIFEST_VERSION,
};
use crate::mapping::{
    artifact_id, pack_id_from_name, pack_version, parse_loader_id, placeholder_target,
};

/// Override layout key for client-only files. CurseForge has no such directory;
/// the value is a valid, conventionally named empty layer.
pub(crate) const CLIENT_LAYER: &str = "client-overrides";
/// Override layout key for server-only files.
pub(crate) const SERVER_LAYER: &str = "server-overrides";

pub(crate) fn import_blocking(input: &ImportInput) -> Result<NormalizedPack, FormatError> {
    let limits = input.effective_limits();
    let (root, mut warnings) = materialize(input, &limits)?;

    let manifest_text = read_document(&root, MANIFEST_FILE)?;
    let wire: CurseForgeManifest = serde_json::from_str(&manifest_text)
        .map_err(|source| FormatError::Pack(PackError::Json { source }))?;
    validate_header(&wire)?;

    let artifacts = build_artifacts(&wire, &mut warnings)?;
    let manifest = build_manifest(&wire, &mut warnings)?;
    let overrides = collect_overrides(&root, &wire.overrides, &limits)?;
    let lock = build_draft_lock(
        manifest.clone(),
        LockedRuntime {
            game: manifest.game.clone(),
            loader: manifest.loader.clone(),
            java: None,
        },
        artifacts,
        override_set_from_trees(&overrides),
    )?;

    tracing::debug!(
        pack = %manifest.id,
        version = %manifest.version,
        files = wire.files.len(),
        overrides = overrides.all_files().count(),
        "CurseForge pack imported as a draft lock"
    );

    Ok(NormalizedPack {
        manifest,
        lock,
        overrides,
        embedded: Vec::new(),
        repository_files: Vec::new(),
        warnings,
        provenance: Provenance {
            format: FormatKind::CurseForge,
            origin: input.origin.clone(),
        },
        content_root: root,
    })
}

fn validate_header(wire: &CurseForgeManifest) -> Result<(), FormatError> {
    if wire.manifest_type != MANIFEST_TYPE {
        return Err(FormatError::InvalidInput {
            detail: format!(
                "{MANIFEST_FILE} manifestType `{}` is not `{MANIFEST_TYPE}`",
                wire.manifest_type
            ),
        });
    }
    if wire.manifest_version != SUPPORTED_MANIFEST_VERSION {
        return Err(FormatError::InvalidInput {
            detail: format!(
                "{MANIFEST_FILE} manifestVersion {} is not supported (this build reads {SUPPORTED_MANIFEST_VERSION})",
                wire.manifest_version
            ),
        });
    }
    if wire.name.trim().is_empty() {
        return Err(FormatError::InvalidInput {
            detail: format!("{MANIFEST_FILE} has an empty `name`"),
        });
    }
    if wire.minecraft.version.trim().is_empty() {
        return Err(FormatError::InvalidInput {
            detail: format!("{MANIFEST_FILE} has an empty `minecraft.version`"),
        });
    }
    validation::paths::validate_relative_path(&wire.overrides)?;
    Ok(())
}

fn build_artifacts(
    wire: &CurseForgeManifest,
    warnings: &mut Vec<String>,
) -> Result<Vec<Artifact>, FormatError> {
    // process in id order so generated ids and warnings are deterministic
    let mut files: Vec<_> = wire.files.iter().collect();
    files.sort_by_key(|file| (file.project_id, file.file_id));

    let mut seen = BTreeSet::new();
    let mut optional = 0usize;
    let mut artifacts = Vec::with_capacity(files.len());

    for file in files {
        if file.project_id == 0 || file.file_id == 0 {
            return Err(FormatError::Pack(PackError::InvalidId {
                field: "manifest.files",
                value: format!("{}/{}", file.project_id, file.file_id),
            }));
        }
        if !seen.insert((file.project_id, file.file_id)) {
            return Err(FormatError::InvalidInput {
                detail: format!(
                    "{MANIFEST_FILE} lists project {} file {} more than once",
                    file.project_id, file.file_id
                ),
            });
        }
        if !file.required {
            optional += 1;
        }

        let id = artifact_id(file.project_id, file.file_id)?;
        let target = placeholder_target(file.project_id, file.file_id);
        validation::paths::validate_relative_path(&target)?;
        artifacts.push(Artifact {
            id,
            kind: ArtifactKind::Mod,
            target,
            side: Side::Both,
            required: file.required,
            // the provider reports fileName and fileLength later
            size: 0,
            hashes: ArtifactHashes::default(),
            source: ArtifactSource::CurseForge {
                project_id: file.project_id,
                file_id: file.file_id,
            },
            metadata: None,
        });
    }

    if !artifacts.is_empty() {
        warnings.push(format!(
            "{} CurseForge file(s) are identified by project/file id only: targets use `mods/<projectID>-<fileID>.jar` and size/hashes stay unresolved until the provider resolves each file",
            artifacts.len()
        ));
    }
    if optional > 0 {
        warnings.push(format!(
            "{optional} file(s) are marked optional (`required: false`) in the manifest"
        ));
    }

    Ok(artifacts)
}

fn build_manifest(
    wire: &CurseForgeManifest,
    warnings: &mut Vec<String>,
) -> Result<PackManifest, FormatError> {
    let (version, version_warning) = pack_version(&wire.version);
    if let Some(warning) = version_warning {
        warnings.push(warning);
    }
    let id = pack_id_from_name(&wire.name)?;
    let loader = select_loader(wire, warnings)?;
    let author = wire.author.trim();
    let authors = if author.is_empty() {
        Vec::new()
    } else {
        vec![author.to_owned()]
    };

    Ok(PackManifest {
        schema_version: 1,
        id,
        name: wire.name.trim().to_owned(),
        version,
        summary: None,
        description: None,
        authors,
        license: None,
        links: pack_core::Links::default(),
        game: GameRef::minecraft(wire.minecraft.version.trim().to_owned()),
        loader,
        java: None,
        distribution: pack_core::Distribution::default(),
        requires: Vec::new(),
        dependencies: Vec::new(),
        overrides: OverrideLayout {
            common: wire.overrides.clone(),
            client: CLIENT_LAYER.to_owned(),
            server: SERVER_LAYER.to_owned(),
        },
        icon: None,
        screenshots: Vec::new(),
    })
}

fn select_loader(
    wire: &CurseForgeManifest,
    warnings: &mut Vec<String>,
) -> Result<Option<LoaderRef>, FormatError> {
    let loaders = &wire.minecraft.mod_loaders;
    if loaders.is_empty() {
        return Ok(None);
    }
    let primary = loaders.iter().find(|loader| loader.primary);
    let selected = match primary {
        Some(loader) => loader,
        None => {
            if loaders.len() > 1 {
                warnings.push(format!(
                    "{} loaders are listed but none is primary; using `{}`",
                    loaders.len(),
                    loaders[0].id
                ));
            }
            &loaders[0]
        }
    };
    if primary.is_some() && loaders.len() > 1 {
        warnings.push(format!(
            "{} loaders are listed; only the primary `{}` is recorded",
            loaders.len(),
            selected.id
        ));
    }
    Ok(Some(parse_loader_id(&selected.id)?))
}

fn build_draft_lock(
    manifest: PackManifest,
    runtime: LockedRuntime,
    artifacts: Vec<Artifact>,
    overrides: OverrideSet,
) -> Result<PackLock, FormatError> {
    pack_lock::LockBuilder::new(manifest)
        .runtime(runtime)
        .artifacts(artifacts)
        .overrides(overrides)
        .stage(LockStage::Draft)
        .build()
        .map_err(map_build_error)
}

fn map_build_error(error: pack_lock::BuildError) -> FormatError {
    match error {
        pack_lock::BuildError::Manifest(error) | pack_lock::BuildError::InvalidLock(error) => {
            FormatError::Pack(error)
        }
        pack_lock::BuildError::DuplicateArtifactId { id } => {
            FormatError::Pack(PackError::DuplicateId {
                list: "CurseForge files",
                id,
            })
        }
        pack_lock::BuildError::DuplicateTarget { target, .. } => {
            FormatError::Pack(PackError::DuplicateTarget {
                list: "CurseForge files",
                target,
            })
        }
        pack_lock::BuildError::DuplicateOverridePath { path, .. } => {
            FormatError::Pack(PackError::DuplicateTarget {
                list: "CurseForge overrides",
                target: path,
            })
        }
        pack_lock::BuildError::TargetCollision { target, .. } => {
            FormatError::Pack(PackError::DuplicateTarget {
                list: "CurseForge overrides",
                target,
            })
        }
        other => FormatError::InvalidInput {
            detail: other.to_string(),
        },
    }
}

fn collect_overrides(
    root: &Path,
    directory: &str,
    limits: &ArchiveLimits,
) -> Result<OverrideTrees, FormatError> {
    Ok(OverrideTrees {
        common: read_layer(&root.join(directory), limits)?,
        client: OverrideTree::empty(root.join(CLIENT_LAYER)),
        server: OverrideTree::empty(root.join(SERVER_LAYER)),
    })
}

fn read_layer(root: &Path, limits: &ArchiveLimits) -> Result<OverrideTree, FormatError> {
    match fs::symlink_metadata(root) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(FormatError::Symlink {
                    path: root.to_path_buf(),
                });
            }
            if !metadata.is_dir() {
                return Err(FormatError::InvalidInput {
                    detail: format!("override path {} is not a directory", root.display()),
                });
            }
            read_override_tree(root, limits)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(OverrideTree::empty(root)),
        Err(source) => Err(FormatError::Io {
            path: root.to_path_buf(),
            source,
        }),
    }
}

fn override_set_from_trees(trees: &OverrideTrees) -> OverrideSet {
    OverrideSet {
        common: override_entries(&trees.common),
        client: override_entries(&trees.client),
        server: override_entries(&trees.server),
    }
}

fn override_entries(tree: &OverrideTree) -> Vec<OverrideEntry> {
    tree.files
        .iter()
        .map(|file: &PackFile| OverrideEntry {
            path: file.path.clone(),
            size: file.size,
            hashes: file.hashes.clone(),
        })
        .collect()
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

fn archive_warnings(report: &pack_security::ArchiveReport) -> Vec<String> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_manifest_is_not_recognized() {
        let temp = tempfile::tempdir().expect("tempdir");
        let error = read_document(temp.path(), MANIFEST_FILE).expect_err("missing");
        assert_eq!(error.code(), "not_recognized");
    }

    #[test]
    fn empty_overrides_dir_is_an_empty_layer() {
        let temp = tempfile::tempdir().expect("tempdir");
        let tree = read_layer(&temp.path().join("overrides"), &ArchiveLimits::default())
            .expect("empty layer");
        assert!(tree.is_empty());
    }
}
