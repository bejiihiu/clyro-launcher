//! Writing a packwiz project from a final lock.
//!
//! The exporter refuses drafts (a packwiz `download` needs a real sha256 in our
//! output), writes `pack.toml`, `index.toml` and one `*.pw.toml` per URL-backed
//! artifact, and carries embedded files as plain index entries so packwiz can ship
//! them without inventing a URL.
//!
//! Everything is planned before a byte is written. `LossReport::enforce` runs
//! first, so a strict export cannot leave a partial target behind. The ZIP writer
//! uses fixed timestamps, permissions and entry order, which makes repeated
//! exports byte-identical.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};

use launcher_utils::{
    HashAlgorithm, TEMP_PREFIX, atomic_replace, atomic_write, canonicalize_within, case_fold_key,
    hash_reader, safe_join, unique_temp_name,
};
use pack_core::{Artifact, ArtifactSource, Environment, validation};
use pack_format_api::{
    Capability, ExportArtifact, ExportDestination, ExportLocation, ExportOptions,
    FormatCapabilities, FormatError, FormatKind, LossEntry, LossLevel, LossReport, OverrideSupport,
    ProviderSourceSupport, ResolvedPack, SideRuleSupport, TargetSide,
};
use sha2::{Digest, Sha256};
use url::Url;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipWriter};

use crate::mapping::{
    UpdateInfo, metafile_filename, metafile_path_for_target, modrinth_cdn_url, side_is_exact,
    side_to_str, validate_download_url,
};
use crate::wire::{
    CurseforgeUpdate, IndexFile, IndexToml, ModDownload, ModOption, ModToml, ModUpdate,
    ModrinthUpdate, PackIndexRef, PackToml, PackVersions, serialize_index, serialize_metafile,
    serialize_pack,
};
use crate::{EXPORT_PACK_FORMAT, INDEX_FILE, PACK_FILE, PackwizError};

/// What this format can express.
pub(crate) fn capabilities() -> FormatCapabilities {
    FormatCapabilities {
        metadata: Capability::limited("name, author, version and description only"),
        exact_pins: Capability::yes(),
        provider_sources: ProviderSourceSupport {
            modrinth: Capability::limited(
                "written as an update.modrinth block plus a download URL and sha256; a packwiz metafile stores a version, not a file id",
            ),
            curseforge: Capability::limited(
                "written as update.curseforge plus mode = metadata:curseforge",
            ),
            direct: Capability::yes(),
            git: Capability::no(),
            artifact_store: Capability::no(),
            embedded: Capability::limited(
                "local files travel as plain index entries and need redistribution permission",
            ),
        },
        side_rules: SideRuleSupport {
            client: Capability::yes(),
            server: Capability::yes(),
            both: Capability::yes(),
            optional_matrix: Capability::no(),
        },
        overrides: OverrideSupport {
            common: Capability::limited("copied as plain index entries, no layering"),
            client: Capability::no(),
            server: Capability::no(),
        },
        git_history: Capability::no(),
        channels: Capability::no(),
        merge_rules: Capability::no(),
        embedded_files: Capability::limited(
            "plain index entries, only with redistribution permission",
        ),
        signatures: Capability::no(),
        notes: vec![
            "every exported download carries sha256 and an optional `size` key that packwiz ignores".to_owned(),
            "client/server override layers are flattened into ordinary index entries".to_owned(),
        ],
    }
}

/// Writes a final pack as a packwiz ZIP or directory.
pub(crate) fn export_blocking(
    pack: &ResolvedPack,
    options: ExportOptions,
) -> Result<ExportArtifact, PackwizError> {
    // specific credential error before the generic schema/URL one
    ensure_no_credentials(pack)?;
    validation::validate_manifest(&pack.manifest)?;
    // check the stage before validating the lock so a draft gets the actionable
    // "needs a final lock" error instead of a per-artifact hash complaint
    if !pack.lock.stage.is_final() {
        return Err(PackwizError::Format(FormatError::Unsupported {
            format: FormatKind::Packwiz,
            detail: "the packwiz exporter needs a final lock; a draft has no SHA-256 digests yet"
                .to_owned(),
        }));
    }
    validation::validate_lock(&pack.lock)?;
    validation::validate_pair(&pack.manifest, &pack.lock)?;

    let plan = plan_entries(pack, &options)?;
    plan.loss.enforce(&options)?;

    let location = match &options.destination {
        ExportDestination::Bytes => ExportLocation::Bytes(write_archive(&plan.entries)?),
        ExportDestination::Directory(path) => {
            write_directory(path, &plan.entries, options.allow_existing_directory)?;
            ExportLocation::Directory(path.clone())
        }
    };

    tracing::debug!(
        pack = %pack.lock.pack.id,
        entries = plan.entries.len(),
        loss = %plan.loss.summary(),
        "packwiz project exported"
    );

    Ok(ExportArtifact::new(
        FormatKind::Packwiz,
        location,
        plan.loss,
        plan.warnings,
    ))
}

struct Plan {
    entries: Vec<OutputEntry>,
    loss: LossReport,
    warnings: Vec<String>,
}

enum Payload {
    Bytes(Vec<u8>),
    File {
        source: PathBuf,
        expected_size: u64,
        expected_sha256: Option<String>,
    },
}

struct OutputEntry {
    path: String,
    payload: Payload,
}

/// One planned metafile before its bytes are known.
struct MetafilePlan {
    target: String,
    path: String,
    metafile: ModToml,
}

/// One local file copied into the pack as a plain index entry.
struct LocalPlan {
    target: String,
    source: PathBuf,
    size: u64,
    sha256: String,
}

fn plan_entries(pack: &ResolvedPack, options: &ExportOptions) -> Result<Plan, PackwizError> {
    let mut loss = LossReport::new();
    let mut warnings = Vec::new();

    if options.target_side != TargetSide::Both {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "target_side",
            format!(
                "export is limited to {}; content for the other environment is left out",
                options.target_side.as_str()
            ),
        ));
    }

    let mut local = plan_overrides(pack, options, &mut loss, &mut warnings)?;
    let mut metafiles = Vec::new();

    let mut artifacts: Vec<&Artifact> = pack
        .lock
        .artifacts
        .iter()
        .filter(|artifact| artifact_in_target(artifact, options.target_side))
        .collect();
    artifacts.sort_by(|left, right| left.id.cmp(&right.id));

    for artifact in artifacts {
        match &artifact.source {
            ArtifactSource::Embedded { path } => {
                if !options.include_embedded {
                    loss.push(LossEntry::path(
                        LossLevel::DistributionBlocked,
                        artifact.target.clone(),
                        "the artifact is embedded and include_embedded is disabled; packwiz cannot reference it without a URL",
                    ));
                    continue;
                }
                let embedded = pack
                    .embedded
                    .iter()
                    .find(|file| file.path == *path)
                    .ok_or_else(|| FormatError::MissingContent {
                        path: PathBuf::from(path),
                    })?;
                let source =
                    safe_join(&pack.content_root, Path::new(&embedded.path)).map_err(|error| {
                        FormatError::InvalidInput {
                            detail: format!(
                                "embedded path `{}` is not usable: {error}",
                                embedded.path
                            ),
                        }
                    })?;
                let sha256 = embedded.sha256().ok_or_else(|| {
                    FormatError::Pack(pack_core::PackError::MissingHash {
                        item: artifact.label(),
                        algorithm: "sha256",
                    })
                })?;
                local.push(LocalPlan {
                    target: artifact.target.clone(),
                    source,
                    size: embedded.size,
                    sha256: sha256.to_owned(),
                });
            }
            ArtifactSource::Direct { url } => {
                metafiles.push(plan_metafile(artifact, url.to_owned(), None, &mut loss)?);
            }
            ArtifactSource::Modrinth {
                project_id,
                version_id,
                ..
            } => {
                let url = metadata_url(artifact).unwrap_or_else(|| {
                    modrinth_cdn_url(project_id, version_id, &metafile_filename(&artifact.target))
                        .unwrap_or_default()
                });
                metafiles.push(plan_metafile(artifact, url, None, &mut loss)?);
            }
            ArtifactSource::CurseForge { .. } => {
                let url = metadata_url(artifact).unwrap_or_default();
                metafiles.push(plan_metafile(
                    artifact,
                    url,
                    Some("metadata:curseforge"),
                    &mut loss,
                )?);
            }
            other => {
                loss.push(LossEntry::path(
                    LossLevel::Unsupported,
                    artifact.target.clone(),
                    format!(
                        "packwiz has no download URL for `{}` provenance",
                        other.kind_tag()
                    ),
                ));
            }
        }
    }

    let mut used_paths: BTreeSet<String> = BTreeSet::new();
    used_paths.insert(PACK_FILE.to_owned());
    used_paths.insert(INDEX_FILE.to_owned());
    for item in &local {
        insert_output_path(&mut used_paths, &item.target)?;
    }
    // metafile names avoid both root documents and target files
    for item in &mut metafiles {
        item.path = metafile_path_for_target(&item.target, &mut used_paths);
    }

    let mut index_files = Vec::with_capacity(local.len() + metafiles.len());
    let mut entries = Vec::with_capacity(local.len() + metafiles.len() + 2);

    for item in &local {
        let entry = IndexFile {
            file: item.target.clone(),
            hash: item.sha256.clone(),
            hash_format: Some("sha256".to_owned()),
            alias: None,
            metafile: None,
            preserve: None,
        };
        index_files.push(entry);
        entries.push(file_entry(
            item.target.clone(),
            item.source.clone(),
            item.size,
            Some(item.sha256.clone()),
        ));
    }

    for item in &metafiles {
        let text = serialize_metafile(&item.path, &item.metafile)?;
        let bytes = text.into_bytes();
        let hash = sha256_of(&bytes)?;
        index_files.push(IndexFile {
            file: item.path.clone(),
            hash: hash.clone(),
            hash_format: Some("sha256".to_owned()),
            alias: None,
            metafile: Some(true),
            preserve: None,
        });
        entries.push(OutputEntry {
            path: item.path.clone(),
            payload: Payload::Bytes(bytes),
        });
    }

    index_files.sort_by(|left, right| left.file.cmp(&right.file));
    let index = IndexToml {
        hash_format: "sha256".to_owned(),
        files: index_files,
    };
    let index_text = serialize_index(&index)?;
    let index_bytes = index_text.clone().into_bytes();
    let index_hash = sha256_of(&index_bytes)?;

    let pack_toml = build_pack_toml(pack, index_hash, &mut loss)?;
    let pack_text = serialize_pack(&pack_toml)?;

    entries.insert(
        0,
        OutputEntry {
            path: PACK_FILE.to_owned(),
            payload: Payload::Bytes(pack_text.into_bytes()),
        },
    );
    entries.insert(
        1,
        OutputEntry {
            path: INDEX_FILE.to_owned(),
            payload: Payload::Bytes(index_bytes),
        },
    );

    pack_level_losses(pack, &mut loss);
    check_collisions(&entries)?;

    Ok(Plan {
        entries,
        loss,
        warnings,
    })
}

fn plan_metafile(
    artifact: &Artifact,
    url: String,
    mode: Option<&str>,
    loss: &mut LossReport,
) -> Result<MetafilePlan, PackwizError> {
    let sha256 = artifact.hashes.sha256.as_deref().ok_or_else(|| {
        PackwizError::Format(FormatError::Unsupported {
            format: FormatKind::Packwiz,
            detail: format!(
                "`{}` has no sha256; packwiz export needs a real identity hash",
                artifact.target
            ),
        })
    })?;

    if !url.is_empty() {
        validate_download_url("download.url", &url)?;
    } else if mode != Some("metadata:curseforge") {
        loss.push(LossEntry::path(
            LossLevel::DistributionBlocked,
            artifact.target.clone(),
            "the artifact has no download URL and cannot be embedded",
        ));
    }

    let side = side_to_str(artifact.side);
    if !side_is_exact(artifact.side) {
        loss.push(LossEntry::path(
            LossLevel::Approximate,
            artifact.target.clone(),
            "packwiz side is a single value; the per-environment matrix was approximated",
        ));
    }

    let update = update_from_artifact(artifact)?;
    let option = if artifact.required {
        None
    } else {
        loss.push(LossEntry::path(
            LossLevel::Approximate,
            artifact.target.clone(),
            "the lock only records that the entry is optional; packwiz option default/description are not preserved",
        ));
        Some(ModOption {
            optional: true,
            default: None,
            description: None,
        })
    };

    Ok(MetafilePlan {
        target: artifact.target.clone(),
        path: String::new(),
        metafile: ModToml {
            name: artifact
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.name.clone())
                .unwrap_or_else(|| artifact.label()),
            filename: metafile_filename(&artifact.target),
            side: Some(side.to_owned()),
            pin: None,
            download: ModDownload {
                url,
                hash_format: "sha256".to_owned(),
                hash: sha256.to_owned(),
                mode: mode.map(str::to_owned),
                size: Some(artifact.size),
            },
            option,
            update,
        },
    })
}

fn update_from_artifact(artifact: &Artifact) -> Result<Option<ModUpdate>, PackwizError> {
    let decoded = artifact
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.provider_version.as_deref())
        .and_then(UpdateInfo::decode);

    match decoded {
        Some(UpdateInfo::Modrinth { mod_id, version }) => {
            if matches!(&artifact.source, ArtifactSource::CurseForge { .. }) {
                return Err(PackwizError::Conflict {
                    detail: format!(
                        "`{}` is a CurseForge source but its metadata carries a Modrinth update",
                        artifact.target
                    ),
                });
            }
            Ok(Some(ModUpdate {
                modrinth: Some(ModrinthUpdate { mod_id, version }),
                curseforge: None,
            }))
        }
        Some(UpdateInfo::Curseforge {
            project_id,
            file_id,
        }) => {
            if matches!(&artifact.source, ArtifactSource::Modrinth { .. }) {
                return Err(PackwizError::Conflict {
                    detail: format!(
                        "`{}` is a Modrinth source but its metadata carries a CurseForge update",
                        artifact.target
                    ),
                });
            }
            Ok(Some(ModUpdate {
                modrinth: None,
                curseforge: Some(CurseforgeUpdate {
                    project_id,
                    file_id,
                }),
            }))
        }
        None => match &artifact.source {
            ArtifactSource::Modrinth {
                project_id,
                version_id,
                ..
            } => Ok(Some(ModUpdate {
                modrinth: Some(ModrinthUpdate {
                    mod_id: project_id.clone(),
                    version: version_id.clone(),
                }),
                curseforge: None,
            })),
            ArtifactSource::CurseForge {
                project_id,
                file_id,
            } => Ok(Some(ModUpdate {
                modrinth: None,
                curseforge: Some(CurseforgeUpdate {
                    project_id: *project_id,
                    file_id: *file_id,
                }),
            })),
            _ => Ok(None),
        },
    }
}

fn metadata_url(artifact: &Artifact) -> Option<String> {
    artifact
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.project_url.clone())
        .filter(|url| !url.is_empty())
}

fn plan_overrides(
    pack: &ResolvedPack,
    options: &ExportOptions,
    loss: &mut LossReport,
    warnings: &mut Vec<String>,
) -> Result<Vec<LocalPlan>, PackwizError> {
    let mut local = Vec::new();
    let layers: [(&str, &pack_format_api::OverrideTree, bool); 3] = [
        ("common", &pack.overrides.common, true),
        (
            "client",
            &pack.overrides.client,
            options.target_side.includes(Environment::Client),
        ),
        (
            "server",
            &pack.overrides.server,
            options.target_side.includes(Environment::Server),
        ),
    ];

    for (label, tree, included) in layers {
        if !included {
            if !tree.is_empty() {
                warnings.push(format!(
                    "{} {label} override file(s) were left out for the requested target side",
                    tree.files.len()
                ));
            }
            continue;
        }
        if label != "common" && !tree.is_empty() {
            loss.push(LossEntry::field(
                LossLevel::Approximate,
                format!("overrides.{label}"),
                "packwiz has no override layers; these files become ordinary index entries and install on both sides",
            ));
        }
        for file in &tree.files {
            let source = safe_join(&tree.root, Path::new(&file.path)).map_err(|error| {
                FormatError::InvalidInput {
                    detail: format!("override path `{}` is not usable: {error}", file.path),
                }
            })?;
            let sha256 = file.sha256().ok_or_else(|| {
                PackwizError::Pack(pack_core::PackError::MissingHash {
                    item: format!("override `{}`", file.path),
                    algorithm: "sha256",
                })
            })?;
            local.push(LocalPlan {
                target: file.path.clone(),
                source,
                size: file.size,
                sha256: sha256.to_owned(),
            });
        }
    }
    Ok(local)
}

fn build_pack_toml(
    pack: &ResolvedPack,
    index_hash: String,
    loss: &mut LossReport,
) -> Result<PackToml, PackwizError> {
    let author = if pack.manifest.authors.is_empty() {
        None
    } else {
        if pack.manifest.authors.len() > 1 {
            loss.push(LossEntry::field(
                LossLevel::Equivalent,
                "authors",
                "packwiz stores one author string; multiple authors were joined with commas",
            ));
        }
        Some(pack.manifest.authors.join(", "))
    };

    let description = match (&pack.manifest.description, &pack.manifest.summary) {
        (Some(description), Some(_)) => {
            loss.push(LossEntry::field(
                LossLevel::Equivalent,
                "summary",
                "packwiz has one description field; summary was merged into it",
            ));
            Some(description.clone())
        }
        (Some(description), None) => Some(description.clone()),
        (None, Some(summary)) => Some(summary.clone()),
        (None, None) => None,
    };

    let versions = versions_from_runtime(pack, loss);

    Ok(PackToml {
        name: pack.manifest.name.clone(),
        author,
        version: Some(pack.lock.pack.version.to_string()),
        description,
        pack_format: EXPORT_PACK_FORMAT.to_owned(),
        index: PackIndexRef {
            file: INDEX_FILE.to_owned(),
            hash_format: "sha256".to_owned(),
            hash: index_hash,
        },
        versions,
    })
}

fn versions_from_runtime(pack: &ResolvedPack, loss: &mut LossReport) -> PackVersions {
    let mut versions = PackVersions {
        minecraft: pack.lock.runtime.game.version.clone(),
        ..PackVersions::default()
    };
    if let Some(loader) = &pack.lock.runtime.loader {
        match loader.loader_type {
            pack_core::LoaderType::Vanilla => {}
            pack_core::LoaderType::Fabric => versions.fabric = Some(loader.version.clone()),
            pack_core::LoaderType::Quilt => versions.quilt = Some(loader.version.clone()),
            pack_core::LoaderType::Forge => {
                // packwiz wants the Forge build without the MC prefix
                let prefix = format!("{}-", pack.lock.runtime.game.version);
                let stripped = loader
                    .version
                    .strip_prefix(&prefix)
                    .unwrap_or(loader.version.as_str());
                if stripped != loader.version {
                    loss.push(LossEntry::field(
                        LossLevel::Equivalent,
                        "versions.forge",
                        "the Minecraft prefix was removed to match packwiz's Forge version shape",
                    ));
                }
                versions.forge = Some(stripped.to_owned());
            }
            pack_core::LoaderType::NeoForge => versions.neoforge = Some(loader.version.clone()),
        }
    }
    versions
}

fn pack_level_losses(pack: &ResolvedPack, loss: &mut LossReport) {
    let manifest = &pack.manifest;
    if manifest.license.is_some() {
        loss.push(LossEntry::field(
            LossLevel::Unsupported,
            "license",
            "packwiz has no license field",
        ));
    }
    if !manifest.links.is_empty() {
        loss.push(LossEntry::field(
            LossLevel::Unsupported,
            "links",
            "packwiz has no links table",
        ));
    }
    if manifest.icon.is_some() || !manifest.screenshots.is_empty() {
        loss.push(LossEntry::field(
            LossLevel::Unsupported,
            "artwork",
            "packwiz has no icon or screenshot field",
        ));
    }
    if !manifest.dependencies.is_empty() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "dependencies",
            "packwiz has no dependency graph; only the resolved artifacts travel",
        ));
    }
    if manifest.java.is_some() || pack.lock.runtime.java.is_some() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "runtime.java",
            "packwiz has no Java pin",
        ));
    }
    let extra_requires: Vec<_> = manifest
        .requires
        .iter()
        .filter(|feature| !matches!(feature.as_str(), "sources.direct" | "sources.embedded"))
        .collect();
    if !extra_requires.is_empty() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "requires",
            "packwiz has no capability list",
        ));
    }
    if manifest.distribution != pack_core::Distribution::default() {
        loss.push(LossEntry::field(
            LossLevel::Unsupported,
            "distribution",
            "packwiz has no distribution policy",
        ));
    }
    if let Some(release) = &pack.lock.release {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "release",
            format!(
                "release metadata (channel `{}`{}) is not part of packwiz",
                release.channel,
                release
                    .git_tag
                    .as_deref()
                    .map(|tag| format!(", git tag `{tag}`"))
                    .unwrap_or_default()
            ),
        ));
    }
    if !pack.repository_files.is_empty() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "repository_files",
            format!(
                "{} repository file(s) are not instance content and have no packwiz equivalent",
                pack.repository_files.len()
            ),
        ));
    }
    let mut referenced: BTreeSet<&str> = BTreeSet::new();
    for artifact in &pack.lock.artifacts {
        if let ArtifactSource::Embedded { path } = &artifact.source {
            referenced.insert(path.as_str());
        }
    }
    for file in &pack.embedded {
        if !referenced.contains(file.path.as_str()) {
            loss.push(LossEntry::path(
                LossLevel::NeedsUserDecision,
                file.path.clone(),
                "embedded file is not referenced by any artifact and has no place in packwiz",
            ));
        }
    }
}

fn artifact_in_target(artifact: &Artifact, target: TargetSide) -> bool {
    match target {
        TargetSide::Both => true,
        TargetSide::Client => artifact.side.applies_to(Environment::Client),
        TargetSide::Server => artifact.side.applies_to(Environment::Server),
    }
}

fn insert_output_path(used: &mut BTreeSet<String>, path: &str) -> Result<(), PackwizError> {
    if !used.insert(path.to_owned()) {
        return Err(PackwizError::Format(FormatError::DuplicateOutput {
            path: path.to_owned(),
        }));
    }
    Ok(())
}

fn check_collisions(entries: &[OutputEntry]) -> Result<(), PackwizError> {
    let mut seen: BTreeMap<String, String> = BTreeMap::new();
    for entry in entries {
        let key = case_fold_key(Path::new(&entry.path)).map_err(|error| {
            PackwizError::Format(FormatError::InvalidInput {
                detail: format!("output path `{}` is not portable: {error}", entry.path),
            })
        })?;
        if seen.insert(key, entry.path.clone()).is_some() {
            return Err(PackwizError::Format(FormatError::DuplicateOutput {
                path: entry.path.clone(),
            }));
        }
    }
    Ok(())
}

fn file_entry(
    path: String,
    source: PathBuf,
    expected_size: u64,
    expected_sha256: Option<String>,
) -> OutputEntry {
    OutputEntry {
        path,
        payload: Payload::File {
            source,
            expected_size,
            expected_sha256,
        },
    }
}

fn sha256_of(bytes: &[u8]) -> Result<String, PackwizError> {
    hash_reader(HashAlgorithm::Sha256, Cursor::new(bytes))
        .map_err(|source| PackwizError::Io {
            path: PathBuf::from("<bytes>"),
            source,
        })
        .map(|digest| digest.to_ascii_lowercase())
}

fn write_archive(entries: &[OutputEntry]) -> Result<Vec<u8>, PackwizError> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(6))
        .unix_permissions(0o644)
        .last_modified_time(DateTime::default());

    for entry in entries {
        writer
            .start_file(entry.path.as_str(), options)
            .map_err(|error| {
                PackwizError::Format(FormatError::Archive {
                    detail: format!("could not start entry `{}`: {error}", entry.path),
                })
            })?;
        match &entry.payload {
            Payload::Bytes(bytes) => {
                writer.write_all(bytes).map_err(|source| PackwizError::Io {
                    path: PathBuf::from(&entry.path),
                    source,
                })?;
            }
            Payload::File {
                source,
                expected_size,
                expected_sha256,
            } => copy_into(
                &mut writer,
                source,
                *expected_size,
                expected_sha256.as_deref(),
                &entry.path,
            )?,
        }
    }

    let cursor = writer.finish().map_err(|error| {
        PackwizError::Format(FormatError::Archive {
            detail: format!("could not finish archive: {error}"),
        })
    })?;
    Ok(cursor.into_inner())
}

fn write_directory(
    directory: &Path,
    entries: &[OutputEntry],
    allow_existing: bool,
) -> Result<(), PackwizError> {
    match fs::symlink_metadata(directory) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(PackwizError::Format(FormatError::Symlink {
                    path: directory.to_path_buf(),
                }));
            }
            if !metadata.is_dir() {
                return Err(PackwizError::Format(FormatError::InvalidInput {
                    detail: format!("{} is not a directory", directory.display()),
                }));
            }
            if !allow_existing {
                let mut existing = fs::read_dir(directory).map_err(|source| PackwizError::Io {
                    path: directory.to_path_buf(),
                    source,
                })?;
                if existing.next().is_some() {
                    return Err(PackwizError::Format(FormatError::DestinationNotEmpty {
                        path: directory.to_path_buf(),
                    }));
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(directory).map_err(|source| PackwizError::Io {
                path: directory.to_path_buf(),
                source,
            })?;
        }
        Err(source) => {
            return Err(PackwizError::Io {
                path: directory.to_path_buf(),
                source,
            });
        }
    }

    for entry in entries {
        let target = safe_join(directory, Path::new(&entry.path)).map_err(|error| {
            FormatError::InvalidInput {
                detail: format!("output path `{}` is not usable: {error}", entry.path),
            }
        })?;
        if let Some(parent) = target.parent() {
            // resolve the whole parent chain first: a symlinked subdir planted in
            // an allowed existing destination must not redirect the write outside
            let contained = canonicalize_within(directory, parent)?;
            fs::create_dir_all(&contained).map_err(|source| PackwizError::Io {
                path: contained.clone(),
                source,
            })?;
        }
        match &entry.payload {
            Payload::Bytes(bytes) => atomic_write(&target, bytes)?,
            Payload::File {
                source,
                expected_size,
                expected_sha256,
            } => write_file_verified(
                &target,
                source,
                *expected_size,
                expected_sha256.as_deref(),
                &entry.path,
            )?,
        }
    }
    Ok(())
}

fn write_file_verified(
    target: &Path,
    source: &Path,
    expected_size: u64,
    expected_sha256: Option<&str>,
    display: &str,
) -> Result<(), PackwizError> {
    let parent = target.parent().ok_or_else(|| {
        PackwizError::Format(FormatError::InvalidInput {
            detail: format!("output path `{display}` has no parent directory"),
        })
    })?;
    let temp = parent.join(unique_temp_name(TEMP_PREFIX));

    let result = (|| -> Result<(), PackwizError> {
        let mut file = File::create(&temp).map_err(|source| PackwizError::Io {
            path: temp.clone(),
            source,
        })?;
        copy_into(&mut file, source, expected_size, expected_sha256, display)?;
        file.flush().map_err(|source| PackwizError::Io {
            path: temp.clone(),
            source,
        })?;
        atomic_replace(&temp, target)?;
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn copy_into<W: Write>(
    writer: &mut W,
    source: &Path,
    expected_size: u64,
    expected_sha256: Option<&str>,
    display: &str,
) -> Result<(), PackwizError> {
    let metadata = fs::symlink_metadata(source).map_err(|error| PackwizError::Io {
        path: source.to_path_buf(),
        source: error,
    })?;
    if metadata.file_type().is_symlink() {
        return Err(PackwizError::Format(FormatError::Symlink {
            path: source.to_path_buf(),
        }));
    }
    if !metadata.is_file() {
        return Err(PackwizError::Format(FormatError::MissingContent {
            path: source.to_path_buf(),
        }));
    }
    if metadata.len() != expected_size {
        return Err(PackwizError::Format(FormatError::IntegrityMismatch {
            path: PathBuf::from(display),
            expected: format!("{expected_size} bytes"),
            actual: format!("{} bytes", metadata.len()),
        }));
    }

    let mut file = File::open(source).map_err(|error| PackwizError::Io {
        path: source.to_path_buf(),
        source: error,
    })?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|error| PackwizError::Io {
            path: source.to_path_buf(),
            source: error,
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        writer
            .write_all(&buffer[..read])
            .map_err(|source| PackwizError::Io {
                path: PathBuf::from(display),
                source,
            })?;
    }

    if let Some(expected) = expected_sha256 {
        let actual = hex::encode(hasher.finalize());
        if actual != expected {
            return Err(PackwizError::Format(FormatError::IntegrityMismatch {
                path: PathBuf::from(display),
                expected: expected.to_owned(),
                actual,
            }));
        }
    }
    Ok(())
}

fn ensure_no_credentials(pack: &ResolvedPack) -> Result<(), PackwizError> {
    for artifact in &pack.lock.artifacts {
        if let ArtifactSource::Direct { url } = &artifact.source
            && has_credentials(url)
        {
            return Err(PackwizError::Format(FormatError::EmbeddedCredentials {
                field: "artifact.source.url".to_owned(),
            }));
        }
        if let Some(url) = metadata_url(artifact)
            && has_credentials(&url)
        {
            return Err(PackwizError::Format(FormatError::EmbeddedCredentials {
                field: "artifact.metadata.project_url".to_owned(),
            }));
        }
    }
    Ok(())
}

fn has_credentials(value: &str) -> bool {
    Url::parse(value)
        .map(|url| !url.username().is_empty() || url.password().is_some())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_are_honest_about_packwiz() {
        let capabilities = capabilities();
        assert!(capabilities.metadata.is_usable());
        assert!(capabilities.side_rules.client.is_usable());
        assert!(!capabilities.side_rules.optional_matrix.is_usable());
        assert!(!capabilities.channels.is_usable());
        assert!(capabilities.provider_sources.curseforge.is_usable());
    }

    #[test]
    fn write_directory_rejects_a_symlinked_parent() {
        let dir = tempfile::tempdir().expect("temp");
        let root = dir.path().join("out");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&root).expect("root");
        std::fs::create_dir_all(&outside).expect("outside");
        if create_dir_symlink(&outside, &root.join("mods")).is_err() {
            // windows without developer mode cannot create symlinks; skip
            return;
        }
        let entries = vec![OutputEntry {
            path: "mods/a.jar".to_owned(),
            payload: Payload::Bytes(b"payload".to_vec()),
        }];
        write_directory(&root, &entries, true).expect_err("symlinked parent escapes");
        assert!(
            !outside.join("a.jar").exists(),
            "the write followed the planted symlink"
        );
    }

    #[cfg(unix)]
    fn create_dir_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
        std::os::unix::fs::symlink(target, link)
    }

    #[cfg(windows)]
    fn create_dir_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
        std::os::windows::fs::symlink_dir(target, link)
    }

    #[cfg(not(any(unix, windows)))]
    fn create_dir_symlink(_target: &Path, _link: &Path) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "directory symlinks are not supported on this platform",
        ))
    }
}
