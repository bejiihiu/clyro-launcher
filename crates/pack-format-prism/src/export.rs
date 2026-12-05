//! Writing a Prism / MultiMC instance archive from a final lock.
//!
//! The archive is physical, so everything this crate writes must already have bytes
//! on disk: embedded artifacts and override files. A remote artifact (Modrinth,
//! CurseForge, a direct URL, Git, an artifact store) has no place in a Prism archive
//! and is a blocking loss, not a silently missing mod. Channels, git history, merge
//! rules and client/server layers have no Prism equivalent either; each one that the
//! pack actually uses is reported before a single byte is written.
//!
//! Output is deterministic: entries are sorted, timestamps and modes are fixed, and
//! the two JSON/INI documents are generated from the lock, not from wall-clock data.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};

use launcher_utils::{
    TEMP_PREFIX, atomic_replace, atomic_write, canonicalize_within, case_fold_key, safe_join,
    unique_temp_name, validate_relative_path,
};
use pack_core::{
    Artifact, ArtifactSource, Environment, EnvironmentMatrix, LoaderType, Side, validation,
};
use pack_format_api::{
    Capability, ExportArtifact, ExportDestination, ExportLocation, ExportOptions,
    FormatCapabilities, FormatError, FormatKind, LossEntry, LossLevel, LossReport, OverrideSupport,
    ProviderSourceSupport, ResolvedPack, SideRuleSupport, TargetSide,
};
use sha2::{Digest, Sha256};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipWriter};

use crate::PrismExportOptions;
use crate::mapping::{
    INSTANCE_CFG_FILE, MMC_PACK_FILE, PRISM_FORMAT_VERSION, UID_MINECRAFT, loader_uid,
};
use crate::wire::{MmcComponentOut, MmcPackOut};

/// What this format can express.
pub(crate) fn capabilities() -> FormatCapabilities {
    FormatCapabilities {
        metadata: Capability::limited("instance name and notes only; no pack version, authors or links"),
        exact_pins: Capability::yes(),
        provider_sources: ProviderSourceSupport {
            modrinth: Capability::no(),
            curseforge: Capability::no(),
            direct: Capability::no(),
            git: Capability::no(),
            artifact_store: Capability::no(),
            embedded: Capability::limited(
                "only with redistribution permission; bytes are copied into the physical game directory",
            ),
        },
        side_rules: SideRuleSupport {
            client: Capability::no(),
            server: Capability::no(),
            both: Capability::limited("there is one physical game directory, so the split is lost"),
            optional_matrix: Capability::no(),
        },
        overrides: OverrideSupport {
            common: Capability::yes(),
            client: Capability::limited("merged into the single game directory"),
            server: Capability::limited("merged into the single game directory"),
        },
        git_history: Capability::no(),
        channels: Capability::no(),
        merge_rules: Capability::no(),
        embedded_files: Capability::limited(
            "written physically, and only with redistribution permission",
        ),
        signatures: Capability::no(),
        notes: vec![
            "the archive is a physical instance: files are copied, never referenced by URL".to_owned(),
            "mmc-pack.json carries component uids and exact versions; Prism resolves the rest from its own metadata".to_owned(),
            "`minecraft/` is the Prism layout; `.minecraft/` is accepted on import for older MultiMC exports".to_owned(),
        ],
    }
}

/// Writes a final pack as a Prism ZIP or an unpacked instance directory.
pub(crate) fn export_blocking(
    pack: &ResolvedPack,
    options: ExportOptions,
    prism_options: PrismExportOptions,
) -> Result<ExportArtifact, FormatError> {
    validation::validate_manifest(&pack.manifest)?;
    validation::validate_lock(&pack.lock)?;
    validation::validate_pair(&pack.manifest, &pack.lock)?;

    if pack.manifest.game.id != "minecraft" || pack.lock.runtime.game.id != "minecraft" {
        return Err(FormatError::Unsupported {
            format: FormatKind::Prism,
            detail: "Prism instance archives only describe Minecraft instances".to_owned(),
        });
    }
    if !pack.lock.stage.is_final() {
        return Err(FormatError::Unsupported {
            format: FormatKind::Prism,
            detail: "the Prism exporter needs a final lock; a draft has no SHA-256 digests yet"
                .to_owned(),
        });
    }

    let plan = plan_entries(pack, &options, prism_options.game_dir)?;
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
        "Prism instance exported"
    );

    Ok(ExportArtifact::new(
        FormatKind::Prism,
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

/// Collects output entries, letting a later layer replace an earlier one and
/// rejecting case-only collisions.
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
            if self.entries[index].path == entry.path {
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

fn plan_entries(
    pack: &ResolvedPack,
    options: &ExportOptions,
    game_dir: crate::GameDirectory,
) -> Result<Plan, FormatError> {
    let mut loss = LossReport::new();
    let mut warnings = Vec::new();
    let mut outputs = Outputs::default();
    let mut used_embedded: BTreeSet<&str> = BTreeSet::new();
    let game_prefix = game_dir.as_str();
    let mut skipped_for_side = 0usize;

    for artifact in &pack.lock.artifacts {
        if !artifact_in_target(artifact, options.target_side) {
            skipped_for_side += 1;
            continue;
        }
        match &artifact.source {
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
                        "the artifact is embedded and include_embedded is disabled; a Prism archive cannot reference it",
                    ));
                    continue;
                }
                if !is_both_sides(artifact.side) {
                    loss.push(LossEntry::path(
                        LossLevel::Equivalent,
                        artifact.target.clone(),
                        "Prism has no client/server metadata; the file is written into the single game directory",
                    ));
                    if options.target_side == TargetSide::Both
                        && !artifact.side.applies_to(Environment::Client)
                    {
                        loss.push(LossEntry::path(
                            LossLevel::NeedsUserDecision,
                            artifact.target.clone(),
                            "this artifact is server-only and would be installed into a client instance",
                        ));
                    }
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
                outputs.insert(file_entry(
                    format!("{game_prefix}/{}", artifact.target),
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
                        "a Prism archive is physical and has no URL field; this artifact only has `{}` provenance",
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
            "embedded file is not referenced by any artifact and has no instance target",
        ));
    }

    if !pack.repository_files.is_empty() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "repository_files",
            format!(
                "{} repository file(s) are not instance content and have no Prism equivalent",
                pack.repository_files.len()
            ),
        ));
    }

    let include_client = options.target_side.includes(Environment::Client);
    let include_server = options.target_side.includes(Environment::Server);
    add_override_layer(&mut outputs, &pack.overrides.common, game_prefix)?;
    add_optional_layer(
        &mut outputs,
        &mut warnings,
        &pack.overrides.client,
        game_prefix,
        include_client,
        "client",
    )?;
    add_optional_layer(
        &mut outputs,
        &mut warnings,
        &pack.overrides.server,
        game_prefix,
        include_server,
        "server",
    )?;

    if options.target_side == TargetSide::Both {
        let layered = pack.overrides.client.files.len() + pack.overrides.server.files.len();
        if layered > 0 {
            loss.push(LossEntry::field(
                LossLevel::NeedsUserDecision,
                "overrides.client/server",
                format!(
                    "Prism has one physical game directory; {layered} client/server override file(s) are merged into it and the split is lost"
                ),
            ));
        }
    }

    if skipped_for_side > 0 {
        warnings.push(format!(
            "{skipped_for_side} artifact(s) for the other environment were left out for the requested target side"
        ));
    }

    metadata_losses(pack, &mut loss);

    let runtime = &pack.lock.runtime;
    let mut components = vec![MmcComponentOut {
        uid: UID_MINECRAFT.to_owned(),
        version: runtime.game.version.clone(),
        important: true,
    }];
    if let Some(loader) = &runtime.loader
        && loader.loader_type != LoaderType::Vanilla
    {
        let uid = loader_uid(loader.loader_type).ok_or_else(|| FormatError::Unsupported {
            format: FormatKind::Prism,
            detail: format!("loader `{}` has no Prism component uid", loader.loader_type),
        })?;
        components.push(MmcComponentOut {
            uid: uid.to_owned(),
            version: loader.version.clone(),
            important: false,
        });
    }
    let component_bytes = document_bytes(&MmcPackOut {
        format_version: PRISM_FORMAT_VERSION,
        components,
    })?;
    outputs.insert(OutputEntry {
        path: MMC_PACK_FILE.to_owned(),
        payload: Payload::Bytes(component_bytes),
    })?;

    let instance_cfg = format!(
        "InstanceType=OneSix\nname={}\n",
        single_line(&pack.manifest.name)
    );
    outputs.insert(OutputEntry {
        path: INSTANCE_CFG_FILE.to_owned(),
        payload: Payload::Bytes(instance_cfg.into_bytes()),
    })?;

    warnings.extend(outputs.replacements.iter().cloned());
    Ok(Plan {
        entries: outputs.finish(),
        loss,
        warnings,
    })
}

fn metadata_losses(pack: &ResolvedPack, loss: &mut LossReport) {
    let manifest = &pack.manifest;
    if manifest.summary.is_some() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "summary",
            "a Prism instance has no summary field",
        ));
    }
    if manifest.description.is_some() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "description",
            "instance.cfg has no description field for the pack description",
        ));
    }
    if !manifest.authors.is_empty() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "authors",
            "a Prism instance has no author field",
        ));
    }
    if manifest.license.is_some() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "license",
            "a Prism instance has no license field",
        ));
    }
    if !manifest.links.is_empty() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "links",
            "a Prism instance has no links field",
        ));
    }
    if manifest.icon.is_some() || !manifest.screenshots.is_empty() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "artwork",
            "a Prism instance references icons from its own store, not from pack files",
        ));
    }
    let extra_capabilities: Vec<_> = manifest
        .requires
        .iter()
        .filter(|feature| feature.as_str() != "sources.embedded")
        .collect();
    if !extra_capabilities.is_empty() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "requires",
            "a Prism instance has no capability list",
        ));
    }
    if !manifest.dependencies.is_empty() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "dependencies",
            "a Prism instance has no dependency list; content is physical",
        ));
    }
    if manifest.distribution != pack_core::Distribution::default() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "distribution",
            "a Prism instance has no distribution policy",
        ));
    }
    if manifest.java.is_some() || pack.lock.runtime.java.is_some() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "runtime.java",
            "instance.cfg stores an absolute Java path, not a Java version requirement",
        ));
    }
    if let Some(release) = &pack.lock.release {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "release",
            format!(
                "release metadata (channel `{}`{}) is not part of a Prism instance",
                release.channel,
                release
                    .git_tag
                    .as_deref()
                    .map(|tag| format!(", git tag `{tag}`"))
                    .unwrap_or_default()
            ),
        ));
    }
}

fn document_bytes<T: serde::Serialize>(document: &T) -> Result<Vec<u8>, FormatError> {
    let mut bytes = serde_json::to_string_pretty(document)
        .map_err(|source| FormatError::Pack(pack_core::PackError::Json { source }))?
        .into_bytes();
    bytes.push(b'\n');
    Ok(bytes)
}

fn single_line(value: &str) -> String {
    value
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect::<String>()
        .trim()
        .to_owned()
}

fn artifact_in_target(artifact: &Artifact, target: TargetSide) -> bool {
    match target {
        TargetSide::Both => true,
        TargetSide::Client => artifact.side.applies_to(Environment::Client),
        TargetSide::Server => artifact.side.applies_to(Environment::Server),
    }
}

fn is_both_sides(side: Side) -> bool {
    side.matrix() == EnvironmentMatrix::both()
}

fn add_optional_layer(
    outputs: &mut Outputs,
    warnings: &mut Vec<String>,
    tree: &pack_format_api::OverrideTree,
    game_dir: &'static str,
    included: bool,
    layer: &str,
) -> Result<(), FormatError> {
    if included {
        return add_override_layer(outputs, tree, game_dir);
    }
    if !tree.is_empty() {
        warnings.push(format!(
            "{} {layer} override file(s) were left out for the requested target side",
            tree.files.len()
        ));
    }
    Ok(())
}

fn add_override_layer(
    outputs: &mut Outputs,
    tree: &pack_format_api::OverrideTree,
    game_dir: &'static str,
) -> Result<(), FormatError> {
    for file in &tree.files {
        let source = safe_join(&tree.root, Path::new(&file.path)).map_err(|error| {
            FormatError::InvalidInput {
                detail: format!("override path `{}` is not usable: {error}", file.path),
            }
        })?;
        outputs.insert(file_entry(
            format!("{game_dir}/{}", file.path),
            source,
            file.size,
            file.sha256().map(str::to_owned),
        ))?;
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
    fn capabilities_are_honest_about_prism() {
        let capabilities = capabilities();
        assert!(capabilities.metadata.is_usable());
        assert!(capabilities.exact_pins.is_usable());
        assert!(!capabilities.provider_sources.modrinth.is_usable());
        assert!(!capabilities.side_rules.client.is_usable());
        assert!(capabilities.overrides.common.is_usable());
        assert!(!capabilities.channels.is_usable());
        assert!(!capabilities.merge_rules.is_usable());
        assert!(!capabilities.git_history.is_usable());
    }

    #[test]
    fn later_layers_replace_earlier_ones() {
        let mut outputs = Outputs::default();
        outputs
            .insert(OutputEntry {
                path: "minecraft/options.txt".to_owned(),
                payload: Payload::Bytes(b"common".to_vec()),
            })
            .expect("common");
        outputs
            .insert(OutputEntry {
                path: "minecraft/options.txt".to_owned(),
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
                path: "minecraft/A.txt".to_owned(),
                payload: Payload::Bytes(Vec::new()),
            })
            .expect("first");
        let error = outputs
            .insert(OutputEntry {
                path: "minecraft/a.txt".to_owned(),
                payload: Payload::Bytes(Vec::new()),
            })
            .expect_err("case collision");
        assert_eq!(error.code(), "duplicate_output");
    }

    #[test]
    fn instance_names_are_kept_on_one_line() {
        assert_eq!(single_line("My\nPack"), "My Pack");
        assert_eq!(single_line("  Pack  "), "Pack");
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
