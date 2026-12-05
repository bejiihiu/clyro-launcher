//! Reading a packwiz project into the normalized model.
//!
//! Import is network-free. External files stay as `Direct`/provider sources with
//! their declared hashes; only files physically present in the pack are read and
//! hashed. The order is: gate the container, materialize it, verify the index
//! hash, resolve every index entry (reading metafiles and detecting conflicts),
//! then let `pack-lock` assemble and validate the lock.
//!
//! Packwiz has no size field. A local file gives a real size; a remote metafile
//! may carry our optional `size` extension. Without either, the artifact is left
//! at size 0 and the lock is a draft, which is the honest state until the
//! downloader knows the bytes.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use pack_core::model::hashes::MAX_ARTIFACT_SIZE;
use pack_core::{
    Artifact, ArtifactHashes, ArtifactMetadata, ArtifactSource, LockStage, LockedRuntime,
    OverrideEntry, OverrideSet, PackError, PackLock, PackManifest,
};
use pack_format_api::{
    FormatError, FormatKind, ImportInput, NormalizedPack, OverrideTree, OverrideTrees, PackFile,
    Provenance,
};
use pack_security::{
    ArchiveLimits, ExtractOptions, SecurityError, extract_path, extract_reader, inspect_path,
    inspect_reader,
};

use crate::detect::MAX_DOCUMENT_BYTES;
use crate::hash::PackwizHash;
use crate::mapping::{
    UpdateInfo, artifact_id_for_target, artifact_kind_for_path, loader_from_versions,
    pack_id_from_name, pack_version, side_from_str, target_from_metafile, validate_download_url,
};
use crate::wire::{IndexFile, IndexToml, PackToml, parse_index, parse_metafile, parse_pack};
use crate::{PACK_FILE, PACK_FORMAT_PREFIX, PackwizError, SUPPORTED_PACK_MAJOR};

pub(crate) fn import_blocking(input: &ImportInput) -> Result<NormalizedPack, PackwizError> {
    let limits = input.effective_limits();
    let (root, mut warnings) = materialize(input, &limits)?;

    let pack = read_pack(&root)?;
    let index = read_index(&root, &pack, &mut warnings)?;
    let (artifacts, local_files) =
        resolve_entries(&root, &index, limits.max_file_size, &mut warnings)?;
    let manifest = build_manifest(&pack, &artifacts, &mut warnings)?;
    let overrides = OverrideSet {
        common: local_files
            .iter()
            .map(|file| OverrideEntry {
                path: file.path.clone(),
                size: file.size,
                hashes: file.hashes.clone(),
            })
            .collect(),
        ..OverrideSet::default()
    };
    let lock = build_lock(manifest.clone(), artifacts, overrides)?;

    tracing::debug!(
        pack = %manifest.id,
        version = %manifest.version,
        artifacts = lock.artifacts.len(),
        local_files = local_files.len(),
        stage = %lock.stage,
        "packwiz project imported"
    );

    Ok(NormalizedPack {
        manifest,
        lock,
        overrides: OverrideTrees {
            common: OverrideTree {
                root: root.clone(),
                files: local_files,
            },
            client: OverrideTree::empty(root.join("client")),
            server: OverrideTree::empty(root.join("server")),
        },
        embedded: Vec::new(),
        repository_files: Vec::new(),
        warnings,
        provenance: Provenance {
            format: FormatKind::Packwiz,
            origin: input.origin.clone(),
        },
        content_root: root,
    })
}

fn read_pack(root: &Path) -> Result<PackToml, PackwizError> {
    let text = read_text(root, PACK_FILE)?;
    let pack = parse_pack(PACK_FILE, &text)?;
    validate_pack_format(&pack.pack_format)?;
    Ok(pack)
}

fn validate_pack_format(value: &str) -> Result<(), PackwizError> {
    let Some(version) = value.trim().strip_prefix(PACK_FORMAT_PREFIX) else {
        return Err(PackwizError::UnsupportedPackFormat {
            value: value.to_owned(),
        });
    };
    let version =
        semver::Version::parse(version).map_err(|_| PackwizError::UnsupportedPackFormat {
            value: value.to_owned(),
        })?;
    if version.major > SUPPORTED_PACK_MAJOR {
        return Err(PackwizError::UnsupportedPackFormat {
            value: value.to_owned(),
        });
    }
    Ok(())
}

fn read_index(
    root: &Path,
    pack: &PackToml,
    warnings: &mut Vec<String>,
) -> Result<IndexToml, PackwizError> {
    pack_core::validation::paths::validate_relative_path(&pack.index.file)?;
    let bytes = read_relative(root, &pack.index.file, MAX_DOCUMENT_BYTES)?;
    let algorithm = PackwizHash::parse(&pack.index.hash_format)?;
    verify_document_hash(
        algorithm,
        &pack.index.hash,
        &bytes,
        &pack.index.file,
        warnings,
    )?;
    let text = String::from_utf8(bytes).map_err(|_| PackwizError::InvalidDocument {
        file: pack.index.file.clone(),
        detail: "index is not valid UTF-8".to_owned(),
    })?;
    let index = parse_index(&pack.index.file, &text)?;
    if index.hash_format.trim().is_empty() {
        return Err(PackwizError::MissingField {
            file: pack.index.file.clone(),
            field: "hash-format".to_owned(),
        });
    }
    // parse the default now so a bad value fails before any entry is processed
    PackwizHash::parse(&index.hash_format)?;
    Ok(index)
}

fn verify_document_hash(
    algorithm: PackwizHash,
    expected: &str,
    bytes: &[u8],
    label: &str,
    warnings: &mut Vec<String>,
) -> Result<(), PackwizError> {
    let Some(actual) = algorithm.compute(bytes)? else {
        warnings.push(format!(
            "{label} uses {} which this build cannot verify; the digest was not checked",
            algorithm.as_str()
        ));
        return Ok(());
    };
    let expected = algorithm.digest(label, expected)?;
    if actual == expected {
        return Ok(());
    }
    Err(PackwizError::Format(FormatError::IntegrityMismatch {
        path: PathBuf::from(label),
        expected,
        actual,
    }))
}

fn resolve_entries(
    root: &Path,
    index: &IndexToml,
    max_file_size: u64,
    warnings: &mut Vec<String>,
) -> Result<(Vec<Artifact>, Vec<PackFile>), PackwizError> {
    let default_hash = PackwizHash::parse(&index.hash_format)?;
    let entries = unique_entries(index)?;

    let mut targets: BTreeMap<String, String> = BTreeMap::new();
    let mut artifacts = Vec::with_capacity(entries.len());
    let mut local_files = Vec::new();

    for entry in entries {
        let target = resolve_target(root, entry)?;
        let key = target.to_ascii_lowercase();
        if let Some(first) = targets.insert(key, entry.file.clone()) {
            return Err(PackwizError::Conflict {
                detail: format!(
                    "index entries `{first}` and `{}` both install to `{target}`",
                    entry.file
                ),
            });
        }

        if entry.is_metafile() {
            artifacts.push(build_metafile_artifact(
                root,
                entry,
                &target,
                default_hash,
                max_file_size,
                warnings,
            )?);
        } else {
            local_files.push(build_local_file(
                root,
                entry,
                &target,
                default_hash,
                max_file_size,
                warnings,
            )?);
        }
    }

    // stable ids are assigned in target order so a shuffle of the index does not
    // change the lock
    artifacts.sort_by(|left, right| left.target.cmp(&right.target));
    let mut used_ids = BTreeSet::new();
    let mut with_ids = Vec::with_capacity(artifacts.len());
    for artifact in artifacts {
        let id = artifact_id_for_target(&artifact.target, &mut used_ids)?;
        with_ids.push(Artifact { id, ..artifact });
    }
    local_files.sort_by(|left, right| left.path.cmp(&right.path));
    Ok((with_ids, local_files))
}

fn unique_entries(index: &IndexToml) -> Result<Vec<&IndexFile>, PackwizError> {
    let mut seen: BTreeMap<String, &IndexFile> = BTreeMap::new();
    for entry in &index.files {
        pack_core::validation::paths::validate_relative_path(&entry.file)?;
        let key = entry.file.to_ascii_lowercase();
        if let Some(existing) = seen.get(&key) {
            let same_hash = existing.hash.eq_ignore_ascii_case(&entry.hash)
                && existing.hash_format == entry.hash_format
                && existing.metafile == entry.metafile;
            if !same_hash {
                return Err(PackwizError::Conflict {
                    detail: format!(
                        "`{}` is listed more than once with different hashes or metafile flags",
                        entry.file
                    ),
                });
            }
            continue;
        }
        seen.insert(key, entry);
    }
    Ok(seen.into_values().collect())
}

fn resolve_target(root: &Path, entry: &IndexFile) -> Result<String, PackwizError> {
    if entry.is_metafile() {
        let text = read_text(root, &entry.file)?;
        let metafile = parse_metafile(&entry.file, &text)?;
        target_from_metafile(&entry.file, &metafile.filename)
    } else {
        Ok(entry.file.clone())
    }
}

fn build_local_file(
    root: &Path,
    entry: &IndexFile,
    target: &str,
    default_hash: PackwizHash,
    max_file_size: u64,
    warnings: &mut Vec<String>,
) -> Result<PackFile, PackwizError> {
    let bytes = read_relative(root, target, max_file_size)?;
    let algorithm = PackwizHash::parse(
        entry
            .hash_format
            .as_deref()
            .unwrap_or(default_hash.as_str()),
    )?;
    verify_document_hash(algorithm, &entry.hash, &bytes, target, warnings)?;

    let sha256 =
        PackwizHash::Sha256
            .compute(&bytes)?
            .ok_or_else(|| PackwizError::InvalidDocument {
                file: target.to_owned(),
                detail: "sha256 is not computable".to_owned(),
            })?;
    let size = u64::try_from(bytes.len()).map_err(|_| {
        PackwizError::Pack(PackError::SizeOutOfRange {
            item: target.to_owned(),
            size: u64::MAX,
            max: MAX_ARTIFACT_SIZE,
        })
    })?;
    validate_size(target, size)?;

    let mut hashes = ArtifactHashes::from_sha256(sha256);
    match algorithm {
        PackwizHash::Sha1 => {
            hashes.sha1 = Some(algorithm.digest(target, &entry.hash)?);
        }
        PackwizHash::Sha512 => {
            hashes.sha512 = Some(algorithm.digest(target, &entry.hash)?);
        }
        _ => {}
    }

    if entry.alias.is_some() {
        warnings.push(format!(
            "`{}` uses an index alias; the destination is kept as `{target}`",
            entry.file
        ));
    }
    if entry.preserve.unwrap_or(false) {
        warnings.push(format!(
            "`{target}` is marked preserve; packwiz user-data rules are not part of the lock"
        ));
    }

    Ok(PackFile {
        path: target.to_owned(),
        size,
        hashes,
    })
}

fn build_metafile_artifact(
    root: &Path,
    entry: &IndexFile,
    target: &str,
    default_hash: PackwizHash,
    max_file_size: u64,
    warnings: &mut Vec<String>,
) -> Result<Artifact, PackwizError> {
    let metafile_text = read_text(root, &entry.file)?;
    let metafile_bytes = metafile_text.as_bytes();
    let index_hash = PackwizHash::parse(
        entry
            .hash_format
            .as_deref()
            .unwrap_or(default_hash.as_str()),
    )?;
    verify_document_hash(
        index_hash,
        &entry.hash,
        metafile_bytes,
        &entry.file,
        warnings,
    )?;
    let metafile = parse_metafile(&entry.file, &metafile_text)?;

    let download_hash = PackwizHash::parse(&metafile.download.hash_format)?;
    if !download_hash.is_lock_hash() {
        return Err(PackwizError::UnsupportedHashForLock {
            item: target.to_owned(),
            algorithm: download_hash.as_str().to_owned(),
        });
    }

    let update = metafile.update.as_ref();
    if let Some(update) = update
        && update.modrinth.is_some()
        && update.curseforge.is_some()
    {
        return Err(PackwizError::Conflict {
            detail: format!(
                "`{}` names both a Modrinth and a CurseForge update source; refusing to guess",
                entry.file
            ),
        });
    }

    let mode = metafile.download.mode.as_deref().unwrap_or_default();
    let url = metafile.download.url.trim();
    let source = match mode {
        "" | "url" => {
            if url.is_empty() {
                // a CurseForge metadata entry may omit the URL entirely
                let Some(curseforge) = update.and_then(|update| update.curseforge.as_ref()) else {
                    return Err(PackwizError::MissingField {
                        file: entry.file.clone(),
                        field: "download.url".to_owned(),
                    });
                };
                ArtifactSource::CurseForge {
                    project_id: curseforge.project_id,
                    file_id: curseforge.file_id,
                }
            } else {
                validate_download_url("download.url", url)?;
                if let Some(update) = update {
                    if let Some(modrinth) = &update.modrinth {
                        ArtifactSource::Modrinth {
                            project_id: modrinth.mod_id.clone(),
                            version_id: modrinth.version.clone(),
                            // packwiz pins a version, not a file id; the provider
                            // picks the primary file of that version, so the
                            // version id is the only honest stand-in here.
                            file_id: modrinth.version.clone(),
                        }
                    } else if let Some(curseforge) = &update.curseforge {
                        ArtifactSource::CurseForge {
                            project_id: curseforge.project_id,
                            file_id: curseforge.file_id,
                        }
                    } else {
                        ArtifactSource::Direct {
                            url: url.to_owned(),
                        }
                    }
                } else {
                    ArtifactSource::Direct {
                        url: url.to_owned(),
                    }
                }
            }
        }
        "metadata:curseforge" => {
            let Some(curseforge) = update.and_then(|update| update.curseforge.as_ref()) else {
                return Err(PackwizError::MissingField {
                    file: entry.file.clone(),
                    field: "update.curseforge".to_owned(),
                });
            };
            if !url.is_empty() {
                validate_download_url("download.url", url)?;
            }
            ArtifactSource::CurseForge {
                project_id: curseforge.project_id,
                file_id: curseforge.file_id,
            }
        }
        other => {
            return Err(PackwizError::InvalidDocument {
                file: entry.file.clone(),
                detail: format!("unsupported download mode `{other}`"),
            });
        }
    };

    let mut hashes = ArtifactHashes::default();
    download_hash.apply(target, &metafile.download.hash, &mut hashes)?;

    // a local copy lets us verify the download hash and obtain the real size
    let mut size = 0;
    let local = read_optional_relative(root, target, max_file_size)?;
    if let Some(bytes) = &local {
        download_hash.verify(target, &metafile.download.hash, bytes)?;
        let sha256 =
            PackwizHash::Sha256
                .compute(bytes)?
                .ok_or_else(|| PackwizError::InvalidDocument {
                    file: target.to_owned(),
                    detail: "sha256 is not computable".to_owned(),
                })?;
        hashes.sha256 = Some(sha256);
        size = u64::try_from(bytes.len()).map_err(|_| {
            PackwizError::Pack(PackError::SizeOutOfRange {
                item: target.to_owned(),
                size: u64::MAX,
                max: MAX_ARTIFACT_SIZE,
            })
        })?;
    }
    if let Some(declared) = metafile.download.size {
        if declared == 0 {
            return Err(PackwizError::MissingSize {
                item: target.to_owned(),
            });
        }
        if size != 0 && size != declared {
            return Err(PackwizError::Format(FormatError::IntegrityMismatch {
                path: PathBuf::from(target),
                expected: format!("{declared} bytes"),
                actual: format!("{size} bytes"),
            }));
        }
        size = declared;
    }
    validate_size(target, size)?;

    let optional = metafile
        .option
        .as_ref()
        .is_some_and(|option| option.optional);
    if let Some(option) = &metafile.option {
        if option.description.is_some() {
            warnings.push(format!(
                "`{}` has an option description; the normalized lock has no field for it",
                entry.file
            ));
        }
        if option.default.is_some() {
            warnings.push(format!(
                "`{}` has an option default; the lock only records that the entry is optional",
                entry.file
            ));
        }
    }
    if metafile.pin.unwrap_or(false) {
        warnings.push(format!(
            "`{}` is pinned; packwiz pin flags are not part of the normalized model",
            entry.file
        ));
    }

    let side = side_from_str(metafile.side.as_deref(), &entry.file)?;
    let mut metadata = ArtifactMetadata {
        name: Some(metafile.name.clone()),
        ..ArtifactMetadata::default()
    };
    if let Some(update) = update {
        let info = if let Some(modrinth) = &update.modrinth {
            UpdateInfo::Modrinth {
                mod_id: modrinth.mod_id.clone(),
                version: modrinth.version.clone(),
            }
        } else if let Some(curseforge) = &update.curseforge {
            UpdateInfo::Curseforge {
                project_id: curseforge.project_id,
                file_id: curseforge.file_id,
            }
        } else {
            return Err(PackwizError::InvalidDocument {
                file: entry.file.clone(),
                detail: "update table has no source".to_owned(),
            });
        };
        metadata.provider_version = Some(info.encode());
    }
    if !url.is_empty() && source.is_provider_resolvable() {
        // provider sources have no URL field of their own; keep the download URL
        // here so export can write a usable metafile again
        metadata.project_url = Some(url.to_owned());
    }

    Ok(Artifact {
        id: placeholder_id()?,
        kind: artifact_kind_for_path(target),
        target: target.to_owned(),
        side,
        required: !optional,
        size,
        hashes,
        source,
        metadata: Some(metadata),
    })
}

fn placeholder_id() -> Result<pack_core::ArtifactId, PackwizError> {
    pack_core::ArtifactId::new("placeholder").map_err(PackwizError::Pack)
}

fn validate_size(item: &str, size: u64) -> Result<(), PackwizError> {
    if size > MAX_ARTIFACT_SIZE {
        return Err(PackwizError::Pack(PackError::SizeOutOfRange {
            item: item.to_owned(),
            size,
            max: MAX_ARTIFACT_SIZE,
        }));
    }
    Ok(())
}

fn build_manifest(
    pack: &PackToml,
    artifacts: &[Artifact],
    warnings: &mut Vec<String>,
) -> Result<PackManifest, PackwizError> {
    let (version, version_warning) = pack_version(pack.version.as_deref());
    if let Some(warning) = version_warning {
        warnings.push(warning);
    }
    let id = pack_id_from_name(&pack.name)?;
    let (game, loader) = loader_from_versions(&pack.versions)?;

    let mut requires = BTreeSet::new();
    for artifact in artifacts {
        match &artifact.source {
            ArtifactSource::Direct { .. } => {
                requires.insert("sources.direct".to_owned());
            }
            ArtifactSource::Embedded { .. } => {
                requires.insert("sources.embedded".to_owned());
            }
            _ => {}
        }
    }

    Ok(PackManifest {
        schema_version: 1,
        id,
        name: pack.name.clone(),
        version,
        summary: None,
        description: pack.description.clone(),
        authors: pack.author.iter().cloned().collect(),
        license: None,
        links: pack_core::Links::default(),
        game,
        loader,
        java: None,
        distribution: pack_core::Distribution::default(),
        requires: requires.into_iter().collect(),
        dependencies: Vec::new(),
        overrides: pack_core::OverrideLayout::default(),
        icon: None,
        screenshots: Vec::new(),
    })
}

fn build_lock(
    manifest: PackManifest,
    artifacts: Vec<Artifact>,
    overrides: OverrideSet,
) -> Result<PackLock, PackwizError> {
    let all_final = artifacts
        .iter()
        .all(|artifact| artifact.hashes.sha256.is_some() && artifact.size > 0);
    let stage = if all_final {
        LockStage::Final
    } else {
        LockStage::Draft
    };
    for artifact in &artifacts {
        check_lock_representable(artifact, stage)?;
    }

    let runtime = LockedRuntime {
        game: manifest.game.clone(),
        loader: manifest.loader.clone(),
        java: None,
    };

    pack_lock::LockBuilder::new(manifest)
        .runtime(runtime)
        .artifacts(artifacts)
        .overrides(overrides)
        .stage(stage)
        .build()
        .map_err(PackwizError::Build)
}

fn check_lock_representable(artifact: &Artifact, stage: LockStage) -> Result<(), PackwizError> {
    if artifact.hashes.is_empty() {
        return Err(PackwizError::InvalidDocument {
            file: artifact.target.clone(),
            detail: "no verifiable hash".to_owned(),
        });
    }
    if stage.is_final() {
        if artifact.size == 0 || artifact.hashes.sha256.is_none() {
            return Err(PackwizError::MissingSize {
                item: artifact.target.clone(),
            });
        }
        return Ok(());
    }

    // a draft may leave a provider artifact unresolved, but direct content still
    // needs a size. An entry that already has sha256 and a size is final for that
    // entry while the rest of the lock waits, which pack-core's draft stage allows.
    if artifact.size == 0 && !artifact.source.is_provider_resolvable() {
        return Err(PackwizError::MissingSize {
            item: artifact.target.clone(),
        });
    }
    Ok(())
}

fn read_text(root: &Path, name: &str) -> Result<String, PackwizError> {
    let bytes = read_relative(root, name, MAX_DOCUMENT_BYTES)?;
    String::from_utf8(bytes).map_err(|_| PackwizError::InvalidDocument {
        file: name.to_owned(),
        detail: "document is not valid UTF-8".to_owned(),
    })
}

fn read_relative(root: &Path, relative: &str, max_bytes: u64) -> Result<Vec<u8>, PackwizError> {
    match read_optional_relative(root, relative, max_bytes)? {
        Some(bytes) => Ok(bytes),
        None => Err(PackwizError::Format(FormatError::MissingContent {
            path: PathBuf::from(relative),
        })),
    }
}

fn read_optional_relative(
    root: &Path,
    relative: &str,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>, PackwizError> {
    pack_core::validation::paths::validate_relative_path(relative)?;
    let path = launcher_utils::safe_join(root, Path::new(relative))?;
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(PackwizError::Io {
                path: path.clone(),
                source,
            });
        }
    };
    if metadata.file_type().is_symlink() {
        return Err(PackwizError::Format(FormatError::Symlink { path }));
    }
    if !metadata.is_file() {
        return Err(PackwizError::Format(FormatError::MissingContent { path }));
    }
    if metadata.len() > max_bytes {
        return Err(PackwizError::Format(FormatError::LimitExceeded {
            path,
            detail: format!("{relative} is larger than {max_bytes} bytes"),
        }));
    }
    // resolving the deepest existing ancestor catches a symlinked parent that
    // points outside the pack root; the lexical join alone would not
    let resolved = launcher_utils::canonicalize_within(root, &path).map_err(|error| {
        PackwizError::Format(FormatError::InvalidInput {
            detail: format!("`{relative}` escapes the pack root: {error}"),
        })
    })?;
    fs::read(&resolved)
        .map(Some)
        .map_err(|source| PackwizError::Io { path, source })
}

fn materialize(
    input: &ImportInput,
    limits: &ArchiveLimits,
) -> Result<(PathBuf, Vec<String>), PackwizError> {
    if let Some(bytes) = &input.bytes {
        let staging = input.staging_dir.as_ref().ok_or_else(|| {
            PackwizError::Format(FormatError::StagingRequired {
                path: input.path.clone(),
            })
        })?;
        prepare_staging(staging)?;
        let report = match inspect_reader(Cursor::new(bytes), limits) {
            Ok(report) => report,
            Err(SecurityError::Zip { .. }) => {
                return Err(PackwizError::Format(FormatError::NotRecognized {
                    detail: format!("{} is not a ZIP archive", input.path.display()),
                }));
            }
            Err(error) => return Err(PackwizError::Security(error)),
        };
        extract_reader(Cursor::new(bytes), staging, limits, &ExtractOptions::new())?;
        return Ok((canonical_dir(staging)?, archive_warnings(&report)));
    }

    let metadata = fs::symlink_metadata(&input.path).map_err(|source| PackwizError::Io {
        path: input.path.clone(),
        source,
    })?;
    if metadata.file_type().is_symlink() {
        return Err(PackwizError::Format(FormatError::Symlink {
            path: input.path.clone(),
        }));
    }
    if metadata.is_dir() {
        return Ok((canonical_dir(&input.path)?, Vec::new()));
    }
    if !metadata.is_file() {
        return Err(PackwizError::Format(FormatError::InvalidInput {
            detail: format!(
                "{} is neither a directory nor a regular file",
                input.path.display()
            ),
        }));
    }

    let staging = input.staging_dir.as_ref().ok_or_else(|| {
        PackwizError::Format(FormatError::StagingRequired {
            path: input.path.clone(),
        })
    })?;
    prepare_staging(staging)?;
    let report = match inspect_path(&input.path, limits) {
        Ok(report) => report,
        Err(SecurityError::Zip { .. }) => {
            return Err(PackwizError::Format(FormatError::NotRecognized {
                detail: format!("{} is not a ZIP archive", input.path.display()),
            }));
        }
        Err(error) => return Err(PackwizError::Security(error)),
    };
    extract_path(&input.path, staging, limits, &ExtractOptions::new())?;
    Ok((canonical_dir(staging)?, archive_warnings(&report)))
}

fn prepare_staging(staging: &Path) -> Result<(), PackwizError> {
    match fs::symlink_metadata(staging) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(PackwizError::Format(FormatError::Symlink {
                    path: staging.to_path_buf(),
                }));
            }
            if !metadata.is_dir() {
                return Err(PackwizError::Format(FormatError::InvalidInput {
                    detail: format!("{} is not a directory", staging.display()),
                }));
            }
            let mut entries = fs::read_dir(staging).map_err(|source| PackwizError::Io {
                path: staging.to_path_buf(),
                source,
            })?;
            if entries.next().is_some() {
                return Err(PackwizError::Format(FormatError::StagingNotEmpty {
                    path: staging.to_path_buf(),
                }));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(staging).map_err(|source| PackwizError::Io {
                path: staging.to_path_buf(),
                source,
            })?;
        }
        Err(source) => {
            return Err(PackwizError::Io {
                path: staging.to_path_buf(),
                source,
            });
        }
    }
    Ok(())
}

fn canonical_dir(path: &Path) -> Result<PathBuf, PackwizError> {
    fs::canonicalize(path).map_err(|source| PackwizError::Io {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn future_pack_format_is_rejected() {
        assert!(validate_pack_format("packwiz:1.1.0").is_ok());
        assert!(validate_pack_format("packwiz:2.0.0").is_err());
        assert!(validate_pack_format("packwiz:latest").is_err());
    }

    #[test]
    fn local_entries_need_real_bytes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let error =
            read_relative(temp.path(), "missing.jar", MAX_DOCUMENT_BYTES).expect_err("missing");
        assert_eq!(FormatError::from(error).code(), "missing_content");
    }
}
