//! Reading a `.mrpack` into the normalized model.
//!
//! Import is deliberately network-free. The index lists remote files; we record
//! their URLs and external hashes in a draft lock and never fetch them here. Only
//! the override layers are materialized, because they are the part of the pack
//! that actually travels inside the archive.
//!
//! Order is: gate the ZIP, extract it into the caller's staging directory, parse
//! and validate the index, map files/overrides, then let `pack-lock` assemble and
//! validate a draft lock. Any hostile or contradictory input stops before a lock
//! is returned.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use pack_core::model::hashes::{MAX_ARTIFACT_SIZE, validate_hash};
use pack_core::{
    Artifact, ArtifactHashes, ArtifactMetadata, ArtifactSource, Dependency, DependencyId,
    DependencyOrigin, DependencyRelation, LockStage, LockedRuntime, OverrideEntry, OverrideLayout,
    OverrideSet, PackError, PackLock, PackManifest,
};
use pack_format_api::{
    FormatError, FormatKind, ImportInput, NormalizedPack, OverrideTree, OverrideTrees, Provenance,
    read_override_tree,
};
use pack_security::{
    ArchiveLimits, ExtractOptions, SecurityError, extract_path, extract_reader, inspect_path,
    inspect_reader,
};

use crate::detect::MAX_DOCUMENT_BYTES;
use crate::index::{GAME_MINECRAFT, INDEX_FILE, MrpackIndex, SUPPORTED_FORMAT_VERSION};
use crate::mapping::{
    artifact_id_for_path, artifact_kind_for_path, dependency_kind_for_artifact, is_required,
    loader_from_dependencies, pack_id_from_name, pack_version, side_from_env,
};
use crate::{CLIENT_OVERRIDES_DIR, COMMON_OVERRIDES_DIR, SERVER_OVERRIDES_DIR};

pub(crate) fn import_blocking(input: &ImportInput) -> Result<NormalizedPack, FormatError> {
    let limits = input.effective_limits();
    let (root, mut warnings) = materialize(input, &limits)?;

    let index_text = read_document(&root, INDEX_FILE)?;
    let index: MrpackIndex = serde_json::from_str(&index_text)
        .map_err(|source| FormatError::Pack(PackError::Json { source }))?;
    validate_index_header(&index)?;

    let artifacts = build_artifacts(&index, &mut warnings)?;
    let manifest = build_manifest(&index, &artifacts, &mut warnings)?;
    let overrides = collect_overrides(&root, &limits)?;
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
        files = index.files.len(),
        overrides = overrides.all_files().count(),
        "mrpack imported as a draft lock"
    );

    Ok(NormalizedPack {
        manifest,
        lock,
        overrides,
        embedded: Vec::new(),
        repository_files: Vec::new(),
        warnings,
        provenance: Provenance {
            format: FormatKind::Modrinth,
            origin: input.origin.clone(),
        },
        content_root: root,
    })
}

fn validate_index_header(index: &MrpackIndex) -> Result<(), FormatError> {
    if index.format_version != SUPPORTED_FORMAT_VERSION {
        return Err(FormatError::InvalidInput {
            detail: format!(
                "{INDEX_FILE} formatVersion {} is not supported (this build reads {SUPPORTED_FORMAT_VERSION})",
                index.format_version
            ),
        });
    }
    if index.game != GAME_MINECRAFT {
        return Err(FormatError::InvalidInput {
            detail: format!(
                "{INDEX_FILE} targets game `{}`; only `{GAME_MINECRAFT}` is supported",
                index.game
            ),
        });
    }
    if index.name.trim().is_empty() {
        return Err(FormatError::InvalidInput {
            detail: format!("{INDEX_FILE} has an empty `name`"),
        });
    }
    Ok(())
}

fn build_artifacts(
    index: &MrpackIndex,
    warnings: &mut Vec<String>,
) -> Result<Vec<Artifact>, FormatError> {
    // process in path order so generated ids and warnings are deterministic
    let mut files: Vec<_> = index.files.iter().collect();
    files.sort_by(|left, right| left.path.cmp(&right.path));

    let mut used_ids = BTreeSet::new();
    let mut targets: BTreeMap<String, String> = BTreeMap::new();
    let mut artifacts = Vec::with_capacity(files.len());

    for file in files {
        let path = file.path.clone();
        pack_core::validation::paths::validate_relative_path(&path)?;

        let key = path.to_ascii_lowercase();
        if targets.insert(key, path.clone()).is_some() {
            return Err(FormatError::Pack(PackError::DuplicateTarget {
                list: "mrpack files",
                target: path,
            }));
        }

        let item = format!("mrpack file `{path}`");
        let sha1 = normalize_hash(file.hashes.sha1.as_deref(), "sha1", &item)?;
        let sha512 = normalize_hash(file.hashes.sha512.as_deref(), "sha512", &item)?;

        let size = file.file_size.ok_or_else(|| FormatError::InvalidInput {
            detail: format!("{item} has no `fileSize`"),
        })?;
        if size == 0 || size > MAX_ARTIFACT_SIZE {
            return Err(FormatError::Pack(PackError::SizeOutOfRange {
                item,
                size,
                max: MAX_ARTIFACT_SIZE,
            }));
        }

        if file.downloads.is_empty() {
            return Err(FormatError::InvalidInput {
                detail: format!("{item} has no download URL"),
            });
        }
        let mut url = None;
        for candidate in &file.downloads {
            validate_download_url(candidate)?;
            if url.is_none() {
                url = Some(candidate.clone());
            }
        }
        if file.downloads.len() > 1 {
            warnings.push(format!(
                "{item} lists {} download mirrors; only the first is recorded in the lock",
                file.downloads.len()
            ));
        }
        let url = url.ok_or_else(|| FormatError::InvalidInput {
            detail: format!("{item} has no usable download URL"),
        })?;

        let side = side_from_env(file.env, &item)?;
        let required = is_required(side);
        let kind = artifact_kind_for_path(&path);
        let id = artifact_id_for_path(&path, &mut used_ids)?;
        let metadata = ArtifactMetadata {
            name: path.rsplit('/').next().map(str::to_owned),
            ..ArtifactMetadata::default()
        };

        artifacts.push(Artifact {
            id,
            kind,
            target: path,
            side,
            required,
            size,
            hashes: ArtifactHashes {
                sha256: None,
                sha1: Some(sha1),
                sha512: Some(sha512),
            },
            source: ArtifactSource::Direct { url },
            metadata: Some(metadata),
        });
    }

    Ok(artifacts)
}

fn normalize_hash(
    raw: Option<&str>,
    algorithm: &'static str,
    item: &str,
) -> Result<String, PackError> {
    let Some(raw) = raw else {
        return Err(PackError::MissingHash {
            item: item.to_owned(),
            algorithm,
        });
    };
    let lower = raw.trim().to_ascii_lowercase();
    validate_hash(item, algorithm, &lower)?;
    Ok(lower)
}

fn validate_download_url(value: &str) -> Result<(), PackError> {
    let parsed = url::Url::parse(value).map_err(|_| PackError::InvalidUrl {
        field: "files[].downloads",
        detail: "not a valid URL".to_owned(),
    })?;
    // Real packs use https. A local mirror/test origin on loopback is the same
    // carve-out the trust policy already makes; everything else still needs TLS.
    if parsed.scheme() != "https" && !(parsed.scheme() == "http" && is_loopback_host(&parsed)) {
        return Err(PackError::InvalidUrl {
            field: "files[].downloads",
            detail: "download URLs must use https (plain http is allowed on loopback)".to_owned(),
        });
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(PackError::InvalidUrl {
            field: "files[].downloads",
            detail: "download URL has no host".to_owned(),
        });
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(PackError::InvalidUrl {
            field: "files[].downloads",
            detail: "download URL contains credentials".to_owned(),
        });
    }
    Ok(())
}

fn is_loopback_host(parsed: &url::Url) -> bool {
    match parsed.host() {
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        Some(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

fn build_manifest(
    index: &MrpackIndex,
    artifacts: &[Artifact],
    warnings: &mut Vec<String>,
) -> Result<PackManifest, FormatError> {
    let (version, version_warning) = pack_version(index.version_id.as_deref());
    if let Some(warning) = version_warning {
        warnings.push(warning);
    }
    let id = pack_id_from_name(&index.name)?;
    let (game, loader) = loader_from_dependencies(&index.dependencies)?;

    let mut dependencies = Vec::with_capacity(artifacts.len());
    for artifact in artifacts {
        let url = match &artifact.source {
            ArtifactSource::Direct { url } => url.clone(),
            _ => {
                return Err(FormatError::InvalidInput {
                    detail: "imported artifact is not a direct download".to_owned(),
                });
            }
        };
        let Some(kind) = dependency_kind_for_artifact(artifact.kind) else {
            continue;
        };
        dependencies.push(Dependency {
            id: DependencyId::new(artifact.id.as_str())?,
            kind,
            origin: DependencyOrigin::Direct { url },
            version: None,
            target: artifact.target.clone(),
            side: artifact.side,
            relation: if artifact.required {
                DependencyRelation::Required
            } else {
                DependencyRelation::Optional
            },
            size: None,
            hashes: pack_core::ArtifactHashes::default(),
        });
    }

    Ok(PackManifest {
        schema_version: 1,
        id,
        name: index.name.clone(),
        version,
        summary: index.summary.clone(),
        description: None,
        authors: Vec::new(),
        license: None,
        links: pack_core::Links::default(),
        game,
        loader,
        java: None,
        distribution: pack_core::Distribution::default(),
        requires: vec!["sources.direct".to_owned()],
        dependencies,
        overrides: OverrideLayout {
            common: COMMON_OVERRIDES_DIR.to_owned(),
            client: CLIENT_OVERRIDES_DIR.to_owned(),
            server: SERVER_OVERRIDES_DIR.to_owned(),
        },
        icon: None,
        screenshots: Vec::new(),
    })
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
                list: "mrpack files",
                id,
            })
        }
        pack_lock::BuildError::DuplicateTarget { target, .. } => {
            FormatError::Pack(PackError::DuplicateTarget {
                list: "mrpack files",
                target,
            })
        }
        pack_lock::BuildError::DuplicateOverridePath { path, .. } => {
            FormatError::Pack(PackError::DuplicateTarget {
                list: "mrpack overrides",
                target: path,
            })
        }
        pack_lock::BuildError::TargetCollision { target, .. } => {
            FormatError::Pack(PackError::DuplicateTarget {
                list: "mrpack overrides",
                target,
            })
        }
        other => FormatError::InvalidInput {
            detail: other.to_string(),
        },
    }
}

fn collect_overrides(root: &Path, limits: &ArchiveLimits) -> Result<OverrideTrees, FormatError> {
    Ok(OverrideTrees {
        common: read_layer(&root.join(COMMON_OVERRIDES_DIR), limits)?,
        client: read_layer(&root.join(CLIENT_OVERRIDES_DIR), limits)?,
        server: read_layer(&root.join(SERVER_OVERRIDES_DIR), limits)?,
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
        .map(|file| OverrideEntry {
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
    fn missing_index_is_not_recognized() {
        let temp = tempfile::tempdir().expect("tempdir");
        let error = read_document(temp.path(), INDEX_FILE).expect_err("missing");
        assert_eq!(error.code(), "not_recognized");
    }

    #[test]
    fn download_urls_allow_loopback_http_but_not_public_http() {
        validate_download_url("https://cdn.example.org/a.jar").expect("https");
        validate_download_url("http://127.0.0.1:8080/a.jar").expect("loopback v4");
        validate_download_url("http://[::1]:8080/a.jar").expect("loopback v6");
        validate_download_url("http://localhost:8080/a.jar").expect("localhost");
        let error = validate_download_url("http://cdn.example.org/a.jar").expect_err("public http");
        assert_eq!(error.code(), "invalid_url");
    }
}
