//! Writing a CurseForge pack from a final lock.
//!
//! The exporter never invents a download URL, a project id or a hash. An artifact
//! becomes a `files[]` entry only when the lock already carries CurseForge
//! project/file ids. Files with local bytes can travel inside `overrides/` when the
//! caller allows redistribution; everything else is reported before a single byte
//! is written. Blocking losses stop the export even in permissive mode.
//!
//! Output is deterministic: fixed entry order, fixed timestamps and modes, and a
//! `files[]` array sorted by project then file id.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};

use launcher_utils::{
    TEMP_PREFIX, atomic_replace, atomic_write, canonicalize_within, case_fold_key, safe_join,
    unique_temp_name, validate_relative_path,
};
use pack_core::{
    Artifact, ArtifactSource, Environment, EnvironmentMatrix, LoaderType, PackManifest, Side,
    validation,
};
use pack_format_api::{
    Capability, ExportArtifact, ExportDestination, ExportLocation, ExportOptions,
    FormatCapabilities, FormatError, FormatKind, LossEntry, LossLevel, LossReport, OverrideSupport,
    ProviderSourceSupport, ResolvedPack, SideRuleSupport, TargetSide,
};
use sha2::{Digest, Sha256};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipWriter};

use crate::manifest::{
    CurseForgeManifest, DEFAULT_OVERRIDES_DIR, MANIFEST_FILE, MANIFEST_TYPE, ManifestFile,
    MinecraftSection, ModLoader, SUPPORTED_MANIFEST_VERSION,
};
use crate::mapping::loader_wire_id;

/// What this format can express.
pub(crate) fn capabilities() -> FormatCapabilities {
    FormatCapabilities {
        metadata: Capability::limited("name, pack version and one author string"),
        exact_pins: Capability::yes(),
        provider_sources: ProviderSourceSupport {
            modrinth: Capability::no(),
            curseforge: Capability::yes(),
            direct: Capability::no(),
            git: Capability::no(),
            artifact_store: Capability::no(),
            embedded: Capability::limited(
                "embedded bytes can only travel as overrides when the caller allows redistribution",
            ),
        },
        side_rules: SideRuleSupport {
            client: Capability::no(),
            server: Capability::no(),
            both: Capability::limited("`required` is the only per-file hint"),
            optional_matrix: Capability::no(),
        },
        overrides: OverrideSupport {
            common: Capability::yes(),
            client: Capability::no(),
            server: Capability::no(),
        },
        git_history: Capability::no(),
        channels: Capability::no(),
        merge_rules: Capability::no(),
        embedded_files: Capability::limited("only inside overrides, and only with redistribution permission"),
        signatures: Capability::no(),
        notes: vec![
            "files[] carry numeric projectID/fileID; a URL, file name or hash is not part of the format"
                .to_owned(),
            "there is one overrides directory, so client/server layers need a target-side choice"
                .to_owned(),
        ],
    }
}

/// Writes a final pack as a CurseForge ZIP or an unpacked directory.
pub(crate) fn export_blocking(
    pack: &ResolvedPack,
    options: ExportOptions,
) -> Result<ExportArtifact, FormatError> {
    validation::validate_manifest(&pack.manifest)?;
    validation::validate_lock(&pack.lock)?;
    validation::validate_pair(&pack.manifest, &pack.lock)?;

    if pack.manifest.game.id != "minecraft" || pack.lock.runtime.game.id != "minecraft" {
        return Err(FormatError::Unsupported {
            format: FormatKind::CurseForge,
            detail: "CurseForge manifests only describe Minecraft packs".to_owned(),
        });
    }
    if !pack.lock.stage.is_final() {
        return Err(FormatError::Unsupported {
            format: FormatKind::CurseForge,
            detail:
                "the CurseForge exporter needs a final lock; resolve provider ids and compute SHA-256 first"
                    .to_owned(),
        });
    }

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
        "CurseForge pack exported"
    );

    Ok(ExportArtifact::new(
        FormatKind::CurseForge,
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

/// Collects output entries, letting a later override layer replace an earlier one
/// and rejecting case-only collisions.
#[derive(Default)]
struct Outputs {
    entries: Vec<OutputEntry>,
    keys: BTreeMap<String, usize>,
    replacements: Vec<String>,
}

impl Outputs {
    fn insert(&mut self, entry: OutputEntry) -> Result<(), FormatError> {
        let path = Path::new(&entry.path);
        validate_relative_path(path).map_err(|error| FormatError::InvalidInput {
            detail: format!("output path `{}` is not portable: {error}", entry.path),
        })?;
        let key = case_fold_key(path).map_err(|error| FormatError::InvalidInput {
            detail: format!("output path `{}` is not portable: {error}", entry.path),
        })?;

        if let Some(&index) = self.keys.get(&key) {
            let existing = &self.entries[index];
            if existing.path == entry.path {
                self.replacements.push(format!(
                    "`{}` appears in more than one layer; the later one wins",
                    entry.path
                ));
                self.entries[index] = entry;
                return Ok(());
            }
            return Err(FormatError::DuplicateOutput { path: entry.path });
        }
        self.keys.insert(key, self.entries.len());
        self.entries.push(entry);
        Ok(())
    }

    fn finish(mut self) -> Vec<OutputEntry> {
        self.entries
            .sort_by(|left, right| left.path.cmp(&right.path));
        self.entries
    }
}

fn plan_entries(pack: &ResolvedPack, options: &ExportOptions) -> Result<Plan, FormatError> {
    let mut loss = LossReport::new();
    let mut warnings = Vec::new();
    let mut outputs = Outputs::default();
    let mut used_embedded: BTreeSet<&str> = BTreeSet::new();

    if options.target_side != TargetSide::Both {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "target_side",
            format!(
                "export is limited to {}; CurseForge has no way to tell a launcher that the pack is single-sided",
                options.target_side.as_str()
            ),
        ));
    }

    let mut files: BTreeMap<(u64, u64), bool> = BTreeMap::new();
    for artifact in &pack.lock.artifacts {
        if !artifact_in_target(artifact, options.target_side) {
            continue;
        }
        match &artifact.source {
            ArtifactSource::CurseForge {
                project_id,
                file_id,
            } => {
                if files.contains_key(&(*project_id, *file_id)) {
                    warnings.push(format!(
                        "CurseForge file {project_id}/{file_id} appears more than once; the manifest lists it once with the strictest `required` value"
                    ));
                }
                files
                    .entry((*project_id, *file_id))
                    .and_modify(|required| *required &= artifact.required)
                    .or_insert(artifact.required);
                if !is_both_sides(artifact.side) {
                    loss.push(LossEntry::path(
                        LossLevel::NeedsUserDecision,
                        artifact.target.clone(),
                        "CurseForge files[] has no client/server side model; decide whether this file belongs in the exported pack",
                    ));
                }
            }
            ArtifactSource::Embedded { path } => {
                let Some(embedded) = pack.embedded.iter().find(|file| file.path == *path) else {
                    return Err(FormatError::MissingContent {
                        path: PathBuf::from(path),
                    });
                };
                used_embedded.insert(embedded.path.as_str());

                if !options.include_embedded {
                    loss.push(LossEntry::path(
                        LossLevel::DistributionBlocked,
                        artifact.target.clone(),
                        "the artifact is embedded and include_embedded is disabled; CurseForge cannot reference it without a project id",
                    ));
                    continue;
                }
                if !embedded_matches_target(artifact.side, options.target_side) {
                    loss.push(LossEntry::path(
                        LossLevel::NeedsUserDecision,
                        artifact.target.clone(),
                        "the file only applies to the other side and CurseForge has no client/server override split",
                    ));
                    continue;
                }
                if !side_is_exact(artifact.side) {
                    loss.push(LossEntry::path(
                        LossLevel::Approximate,
                        artifact.target.clone(),
                        "override layers cannot express optional per-side installation",
                    ));
                }
                let source =
                    safe_join(&pack.content_root, Path::new(&embedded.path)).map_err(|error| {
                        FormatError::InvalidInput {
                            detail: format!(
                                "embedded path `{}` is not usable: {error}",
                                embedded.path
                            ),
                        }
                    })?;
                let archive_path = format!("{DEFAULT_OVERRIDES_DIR}/{}", artifact.target);
                outputs.insert(file_entry(
                    archive_path,
                    source,
                    embedded.size,
                    embedded.sha256().map(str::to_owned),
                ))?;
            }
            other => {
                loss.push(LossEntry::path(
                    LossLevel::Unsupported,
                    artifact.target.clone(),
                    format!(
                        "CurseForge files[] needs project/file ids; this artifact only has `{}` provenance",
                        other.kind_tag()
                    ),
                ));
            }
        }
    }

    for file in &pack.embedded {
        if used_embedded.contains(file.path.as_str()) {
            continue;
        }
        loss.push(LossEntry::path(
            LossLevel::NeedsUserDecision,
            file.path.clone(),
            "embedded file is not referenced by any artifact and has no place in a CurseForge manifest",
        ));
    }

    if !pack.repository_files.is_empty() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "repository_files",
            format!(
                "{} repository file(s) are not instance content and have no CurseForge equivalent",
                pack.repository_files.len()
            ),
        ));
    }

    add_override_layer(&mut outputs, &pack.overrides.common, true)?;
    add_override_layer(
        &mut outputs,
        &pack.overrides.client,
        options.target_side == TargetSide::Client,
    )?;
    add_override_layer(
        &mut outputs,
        &pack.overrides.server,
        options.target_side == TargetSide::Server,
    )?;
    if options.target_side == TargetSide::Both {
        for (set, tree) in [
            ("overrides.client", &pack.overrides.client),
            ("overrides.server", &pack.overrides.server),
        ] {
            if !tree.is_empty() {
                loss.push(LossEntry::field(
                    LossLevel::NeedsUserDecision,
                    set,
                    format!(
                        "{} file(s) live in a {} layer, but CurseForge has one common overrides directory; export one side or decide whether to merge them",
                        tree.files.len(),
                        set.trim_start_matches("overrides.")
                    ),
                ));
            }
        }
    } else if options.target_side == TargetSide::Client && !pack.overrides.server.is_empty() {
        warnings.push(format!(
            "{} server override file(s) were left out for a client-only export",
            pack.overrides.server.files.len()
        ));
    } else if options.target_side == TargetSide::Server && !pack.overrides.client.is_empty() {
        warnings.push(format!(
            "{} client override file(s) were left out for a server-only export",
            pack.overrides.client.files.len()
        ));
    }

    metadata_losses(&pack.manifest, &pack.lock.runtime.java, &mut loss);
    if let Some(release) = &pack.lock.release {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "release",
            format!(
                "release metadata (channel `{}`{}) is not part of a CurseForge manifest",
                release.channel,
                release
                    .git_tag
                    .as_deref()
                    .map(|tag| format!(", git tag `{tag}`"))
                    .unwrap_or_default()
            ),
        ));
    }

    let manifest_files: Vec<ManifestFile> = files
        .into_iter()
        .map(|((project_id, file_id), required)| ManifestFile {
            project_id,
            file_id,
            required,
        })
        .collect();
    let manifest = CurseForgeManifest {
        minecraft: MinecraftSection {
            version: pack.lock.runtime.game.version.clone(),
            mod_loaders: wire_loaders(pack),
        },
        manifest_type: MANIFEST_TYPE.to_owned(),
        manifest_version: SUPPORTED_MANIFEST_VERSION,
        name: pack.manifest.name.clone(),
        version: pack.lock.pack.version.to_string(),
        author: wire_author(&pack.manifest, &mut loss),
        files: manifest_files,
        overrides: DEFAULT_OVERRIDES_DIR.to_owned(),
    };
    let mut manifest_bytes = serde_json::to_string_pretty(&manifest)
        .map_err(|source| FormatError::Pack(pack_core::PackError::Json { source }))?
        .into_bytes();
    manifest_bytes.push(b'\n');
    outputs.insert(OutputEntry {
        path: MANIFEST_FILE.to_owned(),
        payload: Payload::Bytes(manifest_bytes),
    })?;

    warnings.extend(outputs.replacements.iter().cloned());
    Ok(Plan {
        entries: outputs.finish(),
        loss,
        warnings,
    })
}

fn wire_loaders(pack: &ResolvedPack) -> Vec<ModLoader> {
    match &pack.lock.runtime.loader {
        Some(loader) if loader.loader_type != LoaderType::Vanilla => vec![ModLoader {
            id: loader_wire_id(loader),
            primary: true,
        }],
        _ => Vec::new(),
    }
}

fn wire_author(manifest: &PackManifest, loss: &mut LossReport) -> String {
    match manifest.authors.as_slice() {
        [] => {
            loss.push(LossEntry::field(
                LossLevel::Equivalent,
                "authors",
                "the pack has no author; manifest.json uses `Unknown`",
            ));
            "Unknown".to_owned()
        }
        [single] => single.clone(),
        many => {
            loss.push(LossEntry::field(
                LossLevel::Equivalent,
                "authors",
                format!(
                    "CurseForge stores one author string; {} authors are joined",
                    many.len()
                ),
            ));
            many.join(", ")
        }
    }
}

fn metadata_losses(
    manifest: &PackManifest,
    java: &Option<pack_core::JavaRequirement>,
    loss: &mut LossReport,
) {
    if manifest.summary.is_some() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "summary",
            "a CurseForge manifest has no summary field",
        ));
    }
    if manifest.description.is_some() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "description",
            "a CurseForge manifest has no description field",
        ));
    }
    if manifest.license.is_some() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "license",
            "a CurseForge manifest has no license field",
        ));
    }
    if !manifest.links.is_empty() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "links",
            "a CurseForge manifest has no links field",
        ));
    }
    if manifest.icon.is_some() || !manifest.screenshots.is_empty() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "artwork",
            "a CurseForge manifest has no icon or screenshot field",
        ));
    }
    if !manifest.requires.is_empty() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "requires",
            "a CurseForge manifest has no capability list",
        ));
    }
    if manifest.distribution != pack_core::Distribution::default() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "distribution",
            "a CurseForge manifest has no distribution policy",
        ));
    }
    if manifest.java.is_some() || java.is_some() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "runtime.java",
            "a CurseForge manifest has no Java pin; the loader/Minecraft version is all a launcher gets",
        ));
    }
}

fn add_override_layer(
    outputs: &mut Outputs,
    tree: &pack_format_api::OverrideTree,
    included: bool,
) -> Result<(), FormatError> {
    if !included {
        return Ok(());
    }
    for file in &tree.files {
        let archive_path = format!("{DEFAULT_OVERRIDES_DIR}/{}", file.path);
        let source = safe_join(&tree.root, Path::new(&file.path)).map_err(|error| {
            FormatError::InvalidInput {
                detail: format!("override path `{}` is not usable: {error}", file.path),
            }
        })?;
        outputs.insert(file_entry(
            archive_path,
            source,
            file.size,
            file.sha256().map(str::to_owned),
        ))?;
    }
    Ok(())
}

fn artifact_in_target(artifact: &Artifact, target: TargetSide) -> bool {
    match target {
        TargetSide::Both => true,
        TargetSide::Client => artifact.side.applies_to(Environment::Client),
        TargetSide::Server => artifact.side.applies_to(Environment::Server),
    }
}

fn embedded_matches_target(side: Side, target: TargetSide) -> bool {
    match target {
        TargetSide::Both => is_both_sides(side),
        TargetSide::Client => side.applies_to(Environment::Client),
        TargetSide::Server => side.applies_to(Environment::Server),
    }
}

fn is_both_sides(side: Side) -> bool {
    side.matrix() == EnvironmentMatrix::both()
}

fn side_is_exact(side: Side) -> bool {
    matches!(side, Side::Both | Side::Client | Side::Server)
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

fn write_archive(entries: &[OutputEntry]) -> Result<Vec<u8>, FormatError> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(6))
        .unix_permissions(0o644)
        .last_modified_time(DateTime::default());

    for entry in entries {
        writer
            .start_file(entry.path.as_str(), options)
            .map_err(|error| FormatError::Archive {
                detail: format!("could not start entry `{}`: {error}", entry.path),
            })?;
        match &entry.payload {
            Payload::Bytes(bytes) => writer.write_all(bytes).map_err(|source| FormatError::Io {
                path: PathBuf::from(&entry.path),
                source,
            })?,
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

    let cursor = writer.finish().map_err(|error| FormatError::Archive {
        detail: format!("could not finish archive: {error}"),
    })?;
    Ok(cursor.into_inner())
}

fn write_directory(
    directory: &Path,
    entries: &[OutputEntry],
    allow_existing: bool,
) -> Result<(), FormatError> {
    match fs::symlink_metadata(directory) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(FormatError::Symlink {
                    path: directory.to_path_buf(),
                });
            }
            if !metadata.is_dir() {
                return Err(FormatError::InvalidInput {
                    detail: format!("{} is not a directory", directory.display()),
                });
            }
            if !allow_existing {
                let mut existing = fs::read_dir(directory).map_err(|source| FormatError::Io {
                    path: directory.to_path_buf(),
                    source,
                })?;
                if existing.next().is_some() {
                    return Err(FormatError::DestinationNotEmpty {
                        path: directory.to_path_buf(),
                    });
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(directory).map_err(|source| FormatError::Io {
                path: directory.to_path_buf(),
                source,
            })?;
        }
        Err(source) => {
            return Err(FormatError::Io {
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
            fs::create_dir_all(&contained).map_err(|source| FormatError::Io {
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
) -> Result<(), FormatError> {
    let parent = target.parent().ok_or_else(|| FormatError::InvalidInput {
        detail: format!("output path `{display}` has no parent directory"),
    })?;
    let temp = parent.join(unique_temp_name(TEMP_PREFIX));

    let result = (|| -> Result<(), FormatError> {
        let mut file = File::create(&temp).map_err(|error| FormatError::Io {
            path: temp.clone(),
            source: error,
        })?;
        copy_into(&mut file, source, expected_size, expected_sha256, display)?;
        file.flush().map_err(|error| FormatError::Io {
            path: temp.clone(),
            source: error,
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
) -> Result<(), FormatError> {
    let metadata = fs::symlink_metadata(source).map_err(|error| FormatError::Io {
        path: source.to_path_buf(),
        source: error,
    })?;
    if metadata.file_type().is_symlink() {
        return Err(FormatError::Symlink {
            path: source.to_path_buf(),
        });
    }
    if !metadata.is_file() {
        return Err(FormatError::MissingContent {
            path: source.to_path_buf(),
        });
    }
    if metadata.len() != expected_size {
        return Err(FormatError::IntegrityMismatch {
            path: PathBuf::from(display),
            expected: format!("{expected_size} bytes"),
            actual: format!("{} bytes", metadata.len()),
        });
    }

    let mut file = File::open(source).map_err(|error| FormatError::Io {
        path: source.to_path_buf(),
        source: error,
    })?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|error| FormatError::Io {
            path: source.to_path_buf(),
            source: error,
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        writer
            .write_all(&buffer[..read])
            .map_err(|error| FormatError::Io {
                path: PathBuf::from(display),
                source: error,
            })?;
    }

    if let Some(expected) = expected_sha256 {
        let actual = hex::encode(hasher.finalize());
        if actual != expected {
            return Err(FormatError::IntegrityMismatch {
                path: PathBuf::from(display),
                expected: expected.to_owned(),
                actual,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_are_honest_about_curseforge() {
        let capabilities = capabilities();
        assert!(capabilities.provider_sources.curseforge.is_usable());
        assert!(!capabilities.provider_sources.modrinth.is_usable());
        assert!(!capabilities.side_rules.client.is_usable());
        assert!(capabilities.overrides.common.is_usable());
        assert!(!capabilities.overrides.client.is_usable());
        assert!(!capabilities.channels.is_usable());
    }

    #[test]
    fn later_override_layers_replace_earlier_ones() {
        let mut outputs = Outputs::default();
        outputs
            .insert(OutputEntry {
                path: "overrides/options.txt".to_owned(),
                payload: Payload::Bytes(b"common".to_vec()),
            })
            .expect("common");
        outputs
            .insert(OutputEntry {
                path: "overrides/options.txt".to_owned(),
                payload: Payload::Bytes(b"client".to_vec()),
            })
            .expect("client replaces common");
        assert_eq!(outputs.entries.len(), 1);
        assert_eq!(outputs.replacements.len(), 1);
    }

    #[test]
    fn case_only_collisions_are_rejected() {
        let mut outputs = Outputs::default();
        outputs
            .insert(OutputEntry {
                path: "overrides/A.txt".to_owned(),
                payload: Payload::Bytes(Vec::new()),
            })
            .expect("first");
        let error = outputs
            .insert(OutputEntry {
                path: "overrides/a.txt".to_owned(),
                payload: Payload::Bytes(Vec::new()),
            })
            .expect_err("case collision");
        assert_eq!(error.code(), "duplicate_output");
    }

    #[test]
    fn only_plain_sides_are_exact() {
        assert!(side_is_exact(Side::Both));
        assert!(side_is_exact(Side::Client));
        assert!(!side_is_exact(Side::Optional(EnvironmentMatrix::both())));
    }

    #[test]
    fn embedded_files_need_a_side_compatible_with_the_export() {
        assert!(embedded_matches_target(Side::Both, TargetSide::Both));
        assert!(!embedded_matches_target(Side::Client, TargetSide::Both));
        assert!(embedded_matches_target(Side::Client, TargetSide::Client));
        assert!(!embedded_matches_target(Side::Server, TargetSide::Client));
        assert!(embedded_matches_target(Side::Both, TargetSide::Server));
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
