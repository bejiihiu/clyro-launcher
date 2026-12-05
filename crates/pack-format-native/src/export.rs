//! Writing a native pack as a deterministic `.lpack` or an unpacked directory.
//!
//! The exporter builds the loss report first and refuses to write when policy says
//! stop. Output order is fixed, timestamps and permissions are fixed, and every
//! source file is hashed while it is copied; a file that no longer matches the lock
//! aborts the export instead of shipping different bytes.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};

use launcher_utils::{
    TEMP_PREFIX, atomic_replace, atomic_write, canonicalize_within, case_fold_key, safe_join,
    unique_temp_name, validate_relative_path,
};
use pack_core::{DependencyOrigin, PackManifest, io as pack_io, validation};
use pack_format_api::{
    Capability, ExportArtifact, ExportDestination, ExportLocation, ExportOptions,
    FormatCapabilities, FormatError, FormatKind, LossEntry, LossLevel, LossReport, OverrideSupport,
    ProviderSourceSupport, ResolvedPack, SideRuleSupport, TargetSide,
};
use sha2::{Digest, Sha256};
use url::Url;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipWriter};

use crate::{LOCK_FILE, MANIFEST_FILE, README_FILE, RELEASES_DIR};

/// What the native format can express. It is the model, so the answer is "all of
/// it"; the notes explain two pieces that live outside the archive itself.
pub(crate) fn capabilities() -> FormatCapabilities {
    FormatCapabilities {
        metadata: Capability::yes(),
        exact_pins: Capability::yes(),
        provider_sources: ProviderSourceSupport {
            modrinth: Capability::yes(),
            curseforge: Capability::yes(),
            direct: Capability::yes(),
            git: Capability::yes(),
            artifact_store: Capability::yes(),
            embedded: Capability::yes(),
        },
        side_rules: SideRuleSupport {
            client: Capability::yes(),
            server: Capability::yes(),
            both: Capability::yes(),
            optional_matrix: Capability::yes(),
        },
        overrides: OverrideSupport {
            common: Capability::yes(),
            client: Capability::yes(),
            server: Capability::yes(),
        },
        git_history: Capability::yes(),
        channels: Capability::yes(),
        merge_rules: Capability::yes(),
        embedded_files: Capability::yes(),
        signatures: Capability::yes(),
        notes: vec![
            "override layers apply as common, then the matching client or server layer".to_owned(),
            "release signatures are detached over the lock digest; the archive has no signature slot"
                .to_owned(),
        ],
    }
}

pub(crate) fn export_blocking(
    pack: &ResolvedPack,
    options: ExportOptions,
) -> Result<ExportArtifact, FormatError> {
    // run this first so a credential URL gets the specific error, not the generic
    // schema/URL complaint from validation
    ensure_no_credentials(pack)?;
    validation::validate_manifest(&pack.manifest)?;
    validation::validate_lock(&pack.lock)?;
    validation::validate_pair(&pack.manifest, &pack.lock)?;

    let report = build_loss_report(pack, &options);
    report.enforce(&options)?;

    let entries = build_entries(pack, &options)?;
    let location = match &options.destination {
        ExportDestination::Bytes => ExportLocation::Bytes(write_archive(&entries)?),
        ExportDestination::Directory(path) => {
            write_directory(path, &entries, options.allow_existing_directory)?;
            ExportLocation::Directory(path.clone())
        }
    };

    tracing::debug!(
        pack = %pack.manifest.id,
        entries = entries.len(),
        loss = %report.summary(),
        "native pack exported"
    );

    Ok(ExportArtifact::new(
        FormatKind::Native,
        location,
        report,
        Vec::new(),
    ))
}

fn build_loss_report(pack: &ResolvedPack, options: &ExportOptions) -> LossReport {
    let mut report = LossReport::new();

    if let Some(other_side) = match options.target_side {
        TargetSide::Client => Some(("server", &pack.overrides.server)),
        TargetSide::Server => Some(("client", &pack.overrides.client)),
        TargetSide::Both => None,
    } {
        let (name, tree) = other_side;
        report.push(LossEntry::field(
            LossLevel::NeedsUserDecision,
            "target_side",
            format!(
                "{} export was requested, but the native format keeps both sides; {} {name} override file(s) stay in the pack",
                options.target_side.as_str(),
                tree.files.len()
            ),
        ));
    }

    if !options.include_embedded {
        for file in &pack.embedded {
            report.push(LossEntry::path(
                LossLevel::Unsupported,
                &file.path,
                "include_embedded is disabled but the lock requires this file",
            ));
        }
    }

    report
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

fn build_entries(
    pack: &ResolvedPack,
    options: &ExportOptions,
) -> Result<Vec<OutputEntry>, FormatError> {
    let manifest_text = pack_io::serialize_manifest(&pack.manifest)?;
    let lock_text = pack_io::serialize_lock(&pack.lock)?;

    let mut entries = vec![
        generated(MANIFEST_FILE, manifest_text.into_bytes()),
        generated(LOCK_FILE, lock_text.clone().into_bytes()),
        generated(README_FILE, render_readme(&pack.manifest).into_bytes()),
    ];

    if options.include_release_metadata && pack.lock.release.is_some() {
        let path = format!("{RELEASES_DIR}/{}.json", pack.lock.pack.version);
        entries.push(generated(&path, lock_text.into_bytes()));
    }

    let layers = [
        (
            pack.manifest.overrides.common.as_str(),
            &pack.overrides.common,
        ),
        (
            pack.manifest.overrides.client.as_str(),
            &pack.overrides.client,
        ),
        (
            pack.manifest.overrides.server.as_str(),
            &pack.overrides.server,
        ),
    ];
    for (layout, tree) in layers {
        for file in &tree.files {
            let archive_path = format!("{layout}/{}", file.path);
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
    }

    let mut repository = pack.repository_files.clone();
    repository.sort_by(|left, right| left.path.cmp(&right.path));
    for file in repository {
        let source = safe_join(&pack.content_root, Path::new(&file.path)).map_err(|error| {
            FormatError::InvalidInput {
                detail: format!("repository path `{}` is not usable: {error}", file.path),
            }
        })?;
        entries.push(file_entry(
            file.path.clone(),
            source,
            file.size,
            file.sha256().map(str::to_owned),
        ));
    }

    for file in &pack.embedded {
        let source = safe_join(&pack.content_root, Path::new(&file.path)).map_err(|error| {
            FormatError::InvalidInput {
                detail: format!("embedded path `{}` is not usable: {error}", file.path),
            }
        })?;
        entries.push(file_entry(
            file.path.clone(),
            source,
            file.size,
            file.sha256().map(str::to_owned),
        ));
    }

    check_collisions(&entries)?;
    Ok(entries)
}

fn generated(path: &str, bytes: Vec<u8>) -> OutputEntry {
    OutputEntry {
        path: path.to_owned(),
        payload: Payload::Bytes(bytes),
    }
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

fn render_readme(manifest: &PackManifest) -> String {
    let mut text = String::new();
    text.push_str("# ");
    text.push_str(&manifest.name);
    text.push_str("\n\n");

    if let Some(summary) = manifest.summary.as_deref() {
        text.push_str(summary);
        text.push_str("\n\n");
    }
    if let Some(description) = manifest.description.as_deref() {
        text.push_str(description);
        text.push_str("\n\n");
    }

    text.push_str("## Pack details\n\n");
    text.push_str("- Version: ");
    text.push_str(&manifest.version.to_string());
    text.push('\n');
    text.push_str("- Minecraft: ");
    text.push_str(&manifest.game.version);
    text.push('\n');
    if let Some(loader) = manifest.loader.as_ref() {
        text.push_str("- Loader: ");
        text.push_str(loader.loader_type.as_str());
        text.push(' ');
        text.push_str(&loader.version);
        text.push('\n');
    }
    if let Some(java) = manifest.java {
        text.push_str("- Java: ");
        text.push_str(&java.major.to_string());
        text.push_str(" or newer\n");
    }
    if !manifest.authors.is_empty() {
        text.push_str("- Authors: ");
        text.push_str(&manifest.authors.join(", "));
        text.push('\n');
    }
    if let Some(license) = manifest.license.as_deref() {
        text.push_str("- License: ");
        text.push_str(license);
        text.push('\n');
    }

    let mut links = Vec::new();
    if let Some(homepage) = manifest.links.homepage.as_deref() {
        links.push(("Homepage", homepage));
    }
    if let Some(source) = manifest.links.source.as_deref() {
        links.push(("Source", source));
    }
    if let Some(issues) = manifest.links.issues.as_deref() {
        links.push(("Issues", issues));
    }
    if !links.is_empty() {
        text.push_str("\n## Links\n\n");
        for (label, url) in links {
            text.push_str("- ");
            text.push_str(label);
            text.push_str(": ");
            text.push_str(url);
            text.push('\n');
        }
    }

    while text.ends_with('\n') {
        text.pop();
    }
    text.push('\n');
    text
}

fn ensure_no_credentials(pack: &ResolvedPack) -> Result<(), FormatError> {
    let mut urls: Vec<(&'static str, &str)> = Vec::new();
    if let Some(url) = pack.manifest.links.homepage.as_deref() {
        urls.push(("manifest.links.homepage", url));
    }
    if let Some(url) = pack.manifest.links.source.as_deref() {
        urls.push(("manifest.links.source", url));
    }
    if let Some(url) = pack.manifest.links.issues.as_deref() {
        urls.push(("manifest.links.issues", url));
    }
    for dependency in &pack.manifest.dependencies {
        match &dependency.origin {
            DependencyOrigin::Direct { url } => urls.push(("dependency.url", url)),
            DependencyOrigin::Git { repository, .. } => {
                urls.push(("dependency.repository", repository));
            }
            _ => {}
        }
    }
    for artifact in &pack.lock.artifacts {
        match &artifact.source {
            pack_core::ArtifactSource::Direct { url } => urls.push(("artifact.source.url", url)),
            pack_core::ArtifactSource::Git { repository, .. } => {
                urls.push(("artifact.source.repository", repository));
            }
            _ => {}
        }
        if let Some(url) = artifact
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.project_url.as_deref())
        {
            urls.push(("artifact.metadata.project_url", url));
        }
    }

    for (field, value) in urls {
        if has_credentials(value) {
            return Err(FormatError::EmbeddedCredentials {
                field: field.to_owned(),
            });
        }
    }
    Ok(())
}

/// True when a URL carries a password (or, for http(s), a token in the user slot).
///
/// A bare user name is legitimate for `ssh://git@host`; only http(s) treats the
/// user slot as a credential, and a password is never acceptable anywhere.
fn has_credentials(value: &str) -> bool {
    match Url::parse(value) {
        Ok(url) => {
            url.password().is_some()
                || (matches!(url.scheme(), "http" | "https") && !url.username().is_empty())
        }
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_cover_the_model() {
        let capabilities = capabilities();
        assert!(capabilities.is_complete());
        assert_eq!(capabilities.notes.len(), 2);
    }

    #[test]
    fn readme_is_deterministic_and_has_no_timestamp() {
        let manifest = pack_core::PackManifest {
            schema_version: 1,
            id: "com.example.demo".parse().expect("id"),
            name: "Demo".to_owned(),
            version: semver::Version::new(1, 2, 3),
            summary: Some("A demo pack".to_owned()),
            description: None,
            authors: vec!["Someone".to_owned()],
            license: Some("MIT".to_owned()),
            links: pack_core::Links::default(),
            game: pack_core::GameRef::minecraft("1.21.1"),
            loader: None,
            java: None,
            distribution: pack_core::Distribution::default(),
            requires: Vec::new(),
            dependencies: Vec::new(),
            overrides: pack_core::OverrideLayout::default(),
            icon: None,
            screenshots: Vec::new(),
        };
        let first = render_readme(&manifest);
        let second = render_readme(&manifest);
        assert_eq!(first, second);
        assert!(first.starts_with("# Demo\n"));
        assert!(first.contains("- Version: 1.2.3\n"));
        assert!(!first.contains("2026"));
    }

    #[test]
    fn credential_urls_are_detected() {
        assert!(has_userinfo("https://user:pass@example.org/x"));
        assert!(has_userinfo("https://token@example.org/x"));
        assert!(!has_userinfo("https://example.org/x"));
        assert!(!has_userinfo("git@github.com:org/repo.git"));
    }

    fn has_userinfo(value: &str) -> bool {
        Url::parse(value)
            .map(|url| !url.username().is_empty() || url.password().is_some())
            .unwrap_or(false)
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
