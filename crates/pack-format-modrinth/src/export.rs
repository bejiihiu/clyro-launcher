//! Writing a `.mrpack` from a final lock.
//!
//! The exporter never invents a download URL. An artifact becomes a `files[]`
//! entry only when the lock has a direct HTTPS URL and both SHA-1 and SHA-512;
//! an embedded artifact can travel as an override when the caller allows it.
//! Everything else is reported before a single byte is written, and blocking
//! losses stop the export even in permissive mode.
//!
//! Output is deterministic: fixed entry order, fixed timestamps and modes, and a
//! sorted `files[]` array.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};

use launcher_utils::{
    TEMP_PREFIX, atomic_replace, atomic_write, canonicalize_within, case_fold_key, safe_join,
    unique_temp_name, validate_relative_path,
};
use pack_core::{
    Artifact, ArtifactSource, Environment, EnvironmentSupport, PackManifest, validation,
};
use pack_format_api::{
    Capability, ExportArtifact, ExportDestination, ExportLocation, ExportOptions,
    FormatCapabilities, FormatError, FormatKind, LossEntry, LossLevel, LossReport, OverrideSupport,
    ProviderSourceSupport, ResolvedPack, SideRuleSupport, TargetSide,
};
use sha2::{Digest, Sha256};
use url::Url;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipWriter};

use crate::index::{
    GAME_MINECRAFT, INDEX_FILE, MrpackFile, MrpackHashes, MrpackIndex, SUPPORTED_FORMAT_VERSION,
};
use crate::mapping::{dependencies_from_runtime, env_from_side};
use crate::{CLIENT_OVERRIDES_DIR, COMMON_OVERRIDES_DIR, SERVER_OVERRIDES_DIR};

/// What this format can express.
pub(crate) fn capabilities() -> FormatCapabilities {
    FormatCapabilities {
        metadata: Capability::limited("name, summary and versionId only"),
        exact_pins: Capability::yes(),
        provider_sources: ProviderSourceSupport {
            modrinth: Capability::limited(
                "written as a direct download URL plus sha1/sha512; project ids are not a native mrpack field",
            ),
            curseforge: Capability::no(),
            direct: Capability::yes(),
            git: Capability::no(),
            artifact_store: Capability::no(),
            embedded: Capability::limited(
                "embedded bytes can only travel as overrides when the caller allows redistribution",
            ),
        },
        side_rules: SideRuleSupport {
            client: Capability::yes(),
            server: Capability::yes(),
            both: Capability::yes(),
            optional_matrix: Capability::limited(
                "optional is kept in files[].env, but override layers install unconditionally",
            ),
        },
        overrides: OverrideSupport {
            common: Capability::yes(),
            client: Capability::yes(),
            server: Capability::yes(),
        },
        git_history: Capability::no(),
        channels: Capability::no(),
        merge_rules: Capability::no(),
        embedded_files: Capability::limited(
            "only inside overrides, and only with redistribution permission",
        ),
        signatures: Capability::no(),
        notes: vec![
            "files[] require an https URL and both sha1 and sha512; sha256 is not part of the format"
                .to_owned(),
            "override layers apply as overrides, then client-overrides or server-overrides"
                .to_owned(),
        ],
    }
}

/// Writes a final pack as an `.mrpack` archive or an unpacked directory.
pub(crate) fn export_blocking(
    pack: &ResolvedPack,
    options: ExportOptions,
) -> Result<ExportArtifact, FormatError> {
    // specific credential error before the generic schema/URL one
    ensure_no_credentials(pack)?;
    validation::validate_manifest(&pack.manifest)?;
    validation::validate_lock(&pack.lock)?;
    validation::validate_pair(&pack.manifest, &pack.lock)?;

    if !pack.lock.stage.is_final() {
        return Err(FormatError::Unsupported {
            format: FormatKind::Modrinth,
            detail: "the .mrpack exporter needs a final lock; a draft has no SHA-256 digests yet"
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
        "mrpack exported"
    );

    Ok(ExportArtifact::new(
        FormatKind::Modrinth,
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

fn plan_entries(pack: &ResolvedPack, options: &ExportOptions) -> Result<Plan, FormatError> {
    let mut loss = LossReport::new();
    let mut warnings = Vec::new();
    let mut entries = Vec::new();
    let mut used_embedded: BTreeSet<&str> = BTreeSet::new();

    if options.target_side != TargetSide::Both {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "target_side",
            format!(
                "export is limited to {}; content that only applies to the other environment is left out",
                options.target_side.as_str()
            ),
        ));
    }

    let mut files: Vec<MrpackFile> = Vec::new();
    for artifact in &pack.lock.artifacts {
        if !artifact_in_target(artifact, options.target_side) {
            continue;
        }
        match &artifact.source {
            ArtifactSource::Direct { url } => match files_entry(artifact, url) {
                Ok(file) => files.push(file),
                Err(reason) => loss.push(LossEntry::path(
                    LossLevel::Unsupported,
                    artifact.target.clone(),
                    reason,
                )),
            },
            ArtifactSource::Embedded { path } => {
                let Some(embedded) = pack.embedded.iter().find(|file| file.path == *path) else {
                    return Err(FormatError::MissingContent {
                        path: PathBuf::from(path),
                    });
                };
                // it is referenced either way; the loss below is about permission,
                // not about the file being unused
                used_embedded.insert(embedded.path.as_str());
                if !options.include_embedded {
                    loss.push(LossEntry::path(
                        LossLevel::DistributionBlocked,
                        artifact.target.clone(),
                        "the artifact is embedded and include_embedded is disabled; .mrpack cannot reference it without a URL",
                    ));
                    continue;
                }
                let (directory, exact) = override_layer(artifact.side);
                if !exact {
                    loss.push(LossEntry::path(
                        LossLevel::Approximate,
                        artifact.target.clone(),
                        "override layers cannot express optional per-side installation",
                    ));
                }
                let archive_path = format!("{directory}/{}", artifact.target);
                let source =
                    safe_join(&pack.content_root, Path::new(&embedded.path)).map_err(|error| {
                        FormatError::InvalidInput {
                            detail: format!(
                                "embedded path `{}` is not usable: {error}",
                                embedded.path
                            ),
                        }
                    })?;
                entries.push(file_entry(
                    archive_path,
                    source,
                    embedded.size,
                    embedded.sha256().map(str::to_owned),
                ));
            }
            other => {
                loss.push(LossEntry::path(
                    LossLevel::Unsupported,
                    artifact.target.clone(),
                    format!(
                        "files[] needs an https URL; this artifact only has `{}` provenance",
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
            "embedded file is not referenced by any artifact and has no place in .mrpack",
        ));
    }

    if !pack.repository_files.is_empty() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "repository_files",
            format!(
                "{} repository file(s) are not instance content and have no .mrpack equivalent",
                pack.repository_files.len()
            ),
        ));
    }

    metadata_losses(&pack.manifest, &mut loss);
    if pack.lock.runtime.java.is_some() || pack.manifest.java.is_some() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "runtime.java",
            ".mrpack has no Java pin; the loader/Minecraft version is all a launcher gets",
        ));
    }
    if let Some(release) = &pack.lock.release {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "release",
            format!(
                "release metadata (channel `{}`{}) is not part of .mrpack",
                release.channel,
                release
                    .git_tag
                    .as_deref()
                    .map(|tag| format!(", git tag `{tag}`"))
                    .unwrap_or_default()
            ),
        ));
    }

    files.sort_by(|left, right| left.path.cmp(&right.path));
    let index = MrpackIndex {
        format_version: SUPPORTED_FORMAT_VERSION,
        game: GAME_MINECRAFT.to_owned(),
        version_id: Some(pack.lock.pack.version.to_string()),
        name: pack.manifest.name.clone(),
        summary: pack.manifest.summary.clone(),
        files,
        dependencies: dependencies_from_runtime(&pack.lock.runtime),
    };
    let mut index_bytes = serde_json::to_string_pretty(&index)
        .map_err(|source| FormatError::Pack(pack_core::PackError::Json { source }))?
        .into_bytes();
    index_bytes.push(b'\n');
    entries.insert(
        0,
        OutputEntry {
            path: INDEX_FILE.to_owned(),
            payload: Payload::Bytes(index_bytes),
        },
    );

    add_override_layer(
        &mut entries,
        &mut warnings,
        COMMON_OVERRIDES_DIR,
        &pack.overrides.common,
        options.target_side.includes(Environment::Client)
            || options.target_side.includes(Environment::Server),
    )?;
    add_override_layer(
        &mut entries,
        &mut warnings,
        CLIENT_OVERRIDES_DIR,
        &pack.overrides.client,
        options.target_side.includes(Environment::Client),
    )?;
    add_override_layer(
        &mut entries,
        &mut warnings,
        SERVER_OVERRIDES_DIR,
        &pack.overrides.server,
        options.target_side.includes(Environment::Server),
    )?;

    check_collisions(&entries)?;
    Ok(Plan {
        entries,
        loss,
        warnings,
    })
}

fn files_entry(artifact: &Artifact, url: &str) -> Result<MrpackFile, String> {
    let Some(sha1) = artifact.hashes.sha1.as_deref() else {
        return Err("mrpack files[] needs a sha1 hash, which this lock does not have".to_owned());
    };
    let Some(sha512) = artifact.hashes.sha512.as_deref() else {
        return Err("mrpack files[] needs a sha512 hash, which this lock does not have".to_owned());
    };
    let parsed = Url::parse(url).map_err(|_| "download URL is not valid".to_owned())?;
    if parsed.scheme() != "https" {
        return Err("mrpack download URLs must use https".to_owned());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("download URL contains credentials".to_owned());
    }
    Ok(MrpackFile {
        path: artifact.target.clone(),
        hashes: MrpackHashes {
            sha1: Some(sha1.to_owned()),
            sha512: Some(sha512.to_owned()),
        },
        env: Some(env_from_side(artifact.side)),
        downloads: vec![url.to_owned()],
        file_size: Some(artifact.size),
    })
}

fn artifact_in_target(artifact: &Artifact, target: TargetSide) -> bool {
    match target {
        TargetSide::Both => true,
        TargetSide::Client => artifact.side.applies_to(Environment::Client),
        TargetSide::Server => artifact.side.applies_to(Environment::Server),
    }
}

/// Which override folder an embedded artifact belongs in, and whether the folder
/// can express its exact side rule.
fn override_layer(side: pack_core::Side) -> (&'static str, bool) {
    let client = side.support_for(Environment::Client);
    let server = side.support_for(Environment::Server);
    let client_usable = client.is_usable();
    let server_usable = server.is_usable();

    let (directory, exact) = match (client_usable, server_usable) {
        (true, true) => (
            COMMON_OVERRIDES_DIR,
            client == EnvironmentSupport::Required && server == EnvironmentSupport::Required,
        ),
        (true, false) => (CLIENT_OVERRIDES_DIR, client == EnvironmentSupport::Required),
        (false, true) => (SERVER_OVERRIDES_DIR, server == EnvironmentSupport::Required),
        (false, false) => (COMMON_OVERRIDES_DIR, false),
    };
    (directory, exact)
}

fn metadata_losses(manifest: &PackManifest, loss: &mut LossReport) {
    if !manifest.authors.is_empty() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "authors",
            ".mrpack has no author field",
        ));
    }
    if manifest.license.is_some() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "license",
            ".mrpack has no license field",
        ));
    }
    if manifest.description.is_some() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "description",
            ".mrpack has no long description field",
        ));
    }
    if !manifest.links.is_empty() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "links",
            ".mrpack has no links field",
        ));
    }
    if manifest.icon.is_some() || !manifest.screenshots.is_empty() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "artwork",
            ".mrpack has no icon or screenshot field",
        ));
    }
    let extra_capabilities: Vec<_> = manifest
        .requires
        .iter()
        .filter(|feature| feature.as_str() != "sources.direct")
        .collect();
    if !extra_capabilities.is_empty() {
        loss.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "requires",
            ".mrpack has no capability list",
        ));
    }
}

fn add_override_layer(
    entries: &mut Vec<OutputEntry>,
    warnings: &mut Vec<String>,
    directory: &'static str,
    tree: &pack_format_api::OverrideTree,
    included: bool,
) -> Result<(), FormatError> {
    if !included {
        if !tree.is_empty() {
            warnings.push(format!(
                "{} override file(s) under `{directory}` were left out for the requested target side",
                tree.files.len()
            ));
        }
        return Ok(());
    }
    for file in &tree.files {
        let archive_path = format!("{directory}/{}", file.path);
        let source = safe_join(&tree.root, Path::new(&file.path)).map_err(|error| {
            FormatError::InvalidInput {
                detail: format!("override path `{}` is not usable: {error}", file.path),
            }
        })?;
        entries.push(file_entry(
            archive_path,
            source,
            file.size,
            file.sha256().map(str::to_owned),
        ));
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

fn check_collisions(entries: &[OutputEntry]) -> Result<(), FormatError> {
    let mut seen: BTreeMap<String, String> = BTreeMap::new();
    for entry in entries {
        let path = Path::new(&entry.path);
        validate_relative_path(path).map_err(|error| FormatError::InvalidInput {
            detail: format!("output path `{}` is not portable: {error}", entry.path),
        })?;
        let key = case_fold_key(path).map_err(|error| FormatError::InvalidInput {
            detail: format!("output path `{}` is not portable: {error}", entry.path),
        })?;
        if seen.insert(key, entry.path.clone()).is_some() {
            return Err(FormatError::DuplicateOutput {
                path: entry.path.clone(),
            });
        }
    }
    Ok(())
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

fn ensure_no_credentials(pack: &ResolvedPack) -> Result<(), FormatError> {
    for artifact in &pack.lock.artifacts {
        if let ArtifactSource::Direct { url } = &artifact.source
            && let Ok(parsed) = Url::parse(url)
            && (!parsed.username().is_empty() || parsed.password().is_some())
        {
            return Err(FormatError::EmbeddedCredentials {
                field: "artifact.source.url".to_owned(),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_are_honest_about_mrpack() {
        let capabilities = capabilities();
        assert!(capabilities.metadata.is_usable());
        assert!(!capabilities.provider_sources.curseforge.is_usable());
        assert!(!capabilities.channels.is_usable());
        assert!(capabilities.overrides.client.is_usable());
    }

    #[test]
    fn override_layer_keeps_required_sides_exact() {
        use pack_core::Side;
        assert_eq!(override_layer(Side::Both), (COMMON_OVERRIDES_DIR, true));
        assert_eq!(override_layer(Side::Client), (CLIENT_OVERRIDES_DIR, true));
        assert_eq!(override_layer(Side::Server), (SERVER_OVERRIDES_DIR, true));

        let optional_both = Side::Optional(pack_core::EnvironmentMatrix::new(
            EnvironmentSupport::Optional,
            EnvironmentSupport::Required,
        ));
        assert_eq!(override_layer(optional_both), (COMMON_OVERRIDES_DIR, false));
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
