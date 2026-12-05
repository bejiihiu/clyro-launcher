//! Import our own archives or a plain game directory.
//!
//! Detection looks at the shape first, then the crate builds its own instance
//! manifest instead of trusting whatever the source happened to ship. Manual
//! game directories get a fresh manifest and a `game/` layout; archives are
//! extracted through the same path/hash gate as backups and exports.
//!
//! Machine-local files (logs, caches, launcher accounts, session locks) are left
//! out by default, but every omission is reported. Unknown game files are copied
//! and listed, never dropped silently.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use launcher_core::{
    GameSpec, InstanceId, InstanceManifest, LoaderSpec, MANIFEST_SCHEMA_VERSION, MemorySpec,
    RuntimeSpec,
};
use launcher_utils::{Timestamp, copy_atomic, create_dir_all, safe_join, unique_temp_name};
use serde_json::Value;
use tracing::debug;
use walkdir::WalkDir;

use crate::archive::{
    BACKUP_MANIFEST_FILE, BackupObserver, NoopObserver, extract_entries, read_backup_manifest,
};
use crate::backup::manifest_from_backup;
use crate::error::{BackupError, Result};
use crate::export::{EXPORT_MANIFEST_FILE, ExportArtifact, read_export_manifest};

/// Recognised import source shapes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportKind {
    /// A `backup.json` archive written by this crate.
    BackupArchive,
    /// An `instance-export.json` archive written by this crate.
    ExportArchive,
    /// A ZIP that already contains `instance.json`.
    InstanceArchive,
    /// An extracted instance directory with `instance.json`.
    InstanceDirectory,
    /// A plain `.minecraft` directory (mods, config, saves, ...).
    GameDirectory,
}

/// Broad classification used by the import report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FileClass {
    /// `mods/`.
    Mods,
    /// `config/`, options and small settings files.
    Configs,
    /// `saves/`.
    Worlds,
    /// `resourcepacks/`.
    ResourcePacks,
    /// `shaderpacks/`.
    ShaderPacks,
    /// `datapacks/`.
    Datapacks,
    /// `instance.json` and `state/`.
    LauncherState,
    /// Everything the classifier did not recognise.
    Other,
}

/// Why an import left a file out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportExclusionReason {
    /// Launcher session/credentials, logs, caches or temp files.
    LocalUserData,
    /// A symlink, never followed.
    Symlink,
    /// A directory or file the walker could not read.
    Unreadable,
}

/// One import omission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportExclusion {
    /// Source-relative path.
    pub path: String,
    /// Why it was excluded.
    pub reason: ImportExclusionReason,
}

/// Input for one import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportRequest {
    /// Archive file or directory to import.
    pub source: PathBuf,
    /// Instances root that will receive the new instance.
    pub instances_root: PathBuf,
    /// Optional display name override.
    pub name: Option<String>,
    /// Optional explicit id; the import fails if it already exists.
    pub instance_id: Option<String>,
    /// Game version for a manual game directory.
    pub game_version: Option<String>,
    /// Loader for a manual game directory.
    pub loader: Option<LoaderSpec>,
    /// Java major for a manual game directory.
    pub java_major: Option<u16>,
}

impl ImportRequest {
    /// Request with just the source and destination root.
    pub fn new(source: impl Into<PathBuf>, instances_root: impl Into<PathBuf>) -> Self {
        Self {
            source: source.into(),
            instances_root: instances_root.into(),
            name: None,
            instance_id: None,
            game_version: None,
            loader: None,
            java_major: None,
        }
    }
}

/// What the import produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportReport {
    /// Detected source shape.
    pub source_kind: ImportKind,
    /// Manifest written for the new instance.
    pub instance: InstanceManifest,
    /// Final instance directory.
    pub root: PathBuf,
    /// Payload files copied.
    pub files_imported: u64,
    /// Payload bytes copied.
    pub bytes_imported: u64,
    /// File counts by class.
    pub classifications: BTreeMap<FileClass, u64>,
    /// Files copied but not recognised by the classifier.
    pub unknown_files: Vec<String>,
    /// Files left out, with a reason.
    pub excluded: Vec<ImportExclusion>,
    /// Portable-export artifacts that the archive references but does not ship.
    pub omitted_artifacts: Vec<ExportArtifact>,
}

/// Detect the source shape without modifying anything.
pub fn detect(source: &Path) -> Result<ImportKind> {
    if source.is_dir() {
        if source.join("instance.json").is_file() {
            return Ok(ImportKind::InstanceDirectory);
        }
        if looks_like_game_dir(source) {
            return Ok(ImportKind::GameDirectory);
        }
        return Err(BackupError::UnrecognizedImport {
            path: source.to_path_buf(),
        });
    }
    if !source.is_file() {
        return Err(BackupError::UnrecognizedImport {
            path: source.to_path_buf(),
        });
    }

    let entries = crate::archive::scan_entries(source)?;
    let names: BTreeSet<&str> = entries
        .iter()
        .filter(|entry| !entry.is_dir)
        .map(|entry| entry.name.as_str())
        .collect();
    let has_backup = names.contains(BACKUP_MANIFEST_FILE);
    let has_export = names.contains(EXPORT_MANIFEST_FILE);
    if has_backup && has_export {
        return Err(BackupError::invalid_archive(
            "archive contains both backup.json and instance-export.json",
        ));
    }
    if has_backup {
        return Ok(ImportKind::BackupArchive);
    }
    if has_export {
        return Ok(ImportKind::ExportArchive);
    }
    if names.contains("instance.json") {
        return Ok(ImportKind::InstanceArchive);
    }
    Err(BackupError::UnrecognizedImport {
        path: source.to_path_buf(),
    })
}

fn looks_like_game_dir(source: &Path) -> bool {
    [
        "mods",
        "config",
        "saves",
        "resourcepacks",
        "shaderpacks",
        "options.txt",
        "level.dat",
        "server.properties",
        "crash-reports",
        "logs",
    ]
    .iter()
    .any(|name| source.join(name).exists())
}

/// Import a source into a new instance under `instances_root`.
pub fn import_instance(
    request: ImportRequest,
    observer: &dyn BackupObserver,
) -> Result<ImportReport> {
    let kind = detect(&request.source)?;
    create_dir_all(&request.instances_root)?;
    let stage = request.instances_root.join(unique_temp_name("import"));
    create_dir_all(&stage)?;

    let result = import_into_stage(&request, kind, &stage, observer);
    let prepared = match result {
        Ok(prepared) => prepared,
        Err(error) => {
            let _ = launcher_utils::remove_dir_all_retry(&stage);
            return Err(error);
        }
    };

    let name = request
        .name
        .clone()
        .unwrap_or_else(|| prepared.base.name.clone());
    let id = choose_id(&request, &prepared.base, &name)?;
    let target = safe_join(&request.instances_root, Path::new(id.as_str()))?;
    if target.exists() {
        let _ = launcher_utils::remove_dir_all_retry(&stage);
        return Err(BackupError::TargetExists { path: target });
    }

    let mut manifest = prepared.base;
    manifest.schema_version = MANIFEST_SCHEMA_VERSION;
    manifest.id = id.clone();
    manifest.name = name;
    manifest.created_at = Timestamp::now();
    manifest.updated_at = Some(Timestamp::now());
    if prepared.incomplete {
        manifest.installation.status = launcher_core::InstanceState::Incomplete;
    }
    manifest.validate()?;

    launcher_utils::atomic_write(stage.join("instance.json"), &manifest.to_json_vec()?)?;
    std::fs::rename(&stage, &target).map_err(|error| {
        let _ = launcher_utils::remove_dir_all_retry(&stage);
        BackupError::io(&target, error)
    })?;

    let (files_imported, bytes_imported, classifications, unknown_files) =
        summarize(&target, &manifest)?;
    let mut excluded = prepared.excluded;
    excluded.sort_by(|left, right| left.path.cmp(&right.path));
    let mut unknown_files = unknown_files;
    unknown_files.sort();

    debug!(
        source = %request.source.display(),
        target = %target.display(),
        files = files_imported,
        "imported instance"
    );
    Ok(ImportReport {
        source_kind: kind,
        instance: manifest,
        root: target,
        files_imported,
        bytes_imported,
        classifications,
        unknown_files,
        excluded,
        omitted_artifacts: prepared.omitted_artifacts,
    })
}

struct Prepared {
    base: InstanceManifest,
    excluded: Vec<ImportExclusion>,
    omitted_artifacts: Vec<ExportArtifact>,
    incomplete: bool,
}

fn import_into_stage(
    request: &ImportRequest,
    kind: ImportKind,
    stage: &Path,
    observer: &dyn BackupObserver,
) -> Result<Prepared> {
    match kind {
        ImportKind::BackupArchive => {
            let backup = read_backup_manifest(&request.source)?;
            let extract = extract_entries(
                &request.source,
                stage,
                &[BACKUP_MANIFEST_FILE],
                Some(&backup.files),
                Some(&is_local_user_data),
                observer,
            )?;
            let base = match read_optional_manifest(&stage.join("instance.json"))? {
                Some(manifest) => manifest,
                None => manifest_from_backup(&backup)?,
            };
            let incomplete = !matches!(backup.scope, crate::scope::BackupScope::Full);
            Ok(Prepared {
                base,
                excluded: skipped_to_exclusions(extract.skipped),
                omitted_artifacts: Vec::new(),
                incomplete,
            })
        }
        ImportKind::ExportArchive => {
            let export = read_export_manifest(&request.source)?;
            let extract = extract_entries(
                &request.source,
                stage,
                &[EXPORT_MANIFEST_FILE],
                Some(&export.files),
                Some(&is_local_user_data),
                observer,
            )?;
            let incomplete = matches!(export.mode, crate::export::ExportMode::Portable);
            Ok(Prepared {
                base: export.instance,
                excluded: skipped_to_exclusions(extract.skipped),
                omitted_artifacts: export.artifacts,
                incomplete,
            })
        }
        ImportKind::InstanceArchive => {
            let extract = extract_entries(
                &request.source,
                stage,
                &[],
                None,
                Some(&is_local_user_data),
                observer,
            )?;
            let path = stage.join("instance.json");
            let base = read_optional_manifest(&path)?
                .ok_or(BackupError::MissingInstanceManifest { path })?;
            Ok(Prepared {
                base,
                excluded: skipped_to_exclusions(extract.skipped),
                omitted_artifacts: Vec::new(),
                incomplete: false,
            })
        }
        ImportKind::InstanceDirectory => {
            let base = read_optional_manifest(&request.source.join("instance.json"))?.ok_or(
                BackupError::MissingInstanceManifest {
                    path: request.source.join("instance.json"),
                },
            )?;
            let mut excluded = Vec::new();
            copy_directory(&request.source, stage, &mut excluded)?;
            Ok(Prepared {
                base,
                excluded,
                omitted_artifacts: Vec::new(),
                incomplete: false,
            })
        }
        ImportKind::GameDirectory => {
            let base = manifest_for_game_dir(request)?;
            let game_root = stage.join(&base.paths.game_directory);
            create_dir_all(&game_root)?;
            let mut excluded = Vec::new();
            copy_directory(&request.source, &game_root, &mut excluded)?;
            Ok(Prepared {
                base,
                excluded,
                omitted_artifacts: Vec::new(),
                incomplete: false,
            })
        }
    }
}

fn read_optional_manifest(path: &Path) -> Result<Option<InstanceManifest>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(InstanceManifest::from_json_slice(&bytes)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(BackupError::io(path, error)),
    }
}

fn skipped_to_exclusions(skipped: Vec<String>) -> Vec<ImportExclusion> {
    skipped
        .into_iter()
        .map(|path| ImportExclusion {
            path,
            reason: ImportExclusionReason::LocalUserData,
        })
        .collect()
}

fn manifest_for_game_dir(request: &ImportRequest) -> Result<InstanceManifest> {
    let version = request
        .game_version
        .clone()
        .or_else(|| detect_game_version(&request.source))
        .unwrap_or_else(|| "unknown".to_owned());
    let name = request
        .name
        .clone()
        .unwrap_or_else(|| "Imported instance".to_owned());
    let placeholder = InstanceId::parse("imported")?;
    let mut manifest = InstanceManifest::new(
        placeholder,
        name,
        GameSpec::release(version),
        request.loader.clone().unwrap_or_else(LoaderSpec::vanilla),
        RuntimeSpec::managed(request.java_major.unwrap_or(21)),
        MemorySpec::default(),
    );
    manifest.created_at = Timestamp::now();
    Ok(manifest)
}

fn detect_game_version(source: &Path) -> Option<String> {
    let bytes = std::fs::read(source.join("version.json")).ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    value
        .get("id")
        .or_else(|| value.get("name"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn choose_id(request: &ImportRequest, base: &InstanceManifest, name: &str) -> Result<InstanceId> {
    if let Some(value) = &request.instance_id {
        let id = InstanceId::parse(value)?;
        let target = safe_join(&request.instances_root, Path::new(id.as_str()))?;
        if target.exists() {
            return Err(BackupError::TargetExists { path: target });
        }
        return Ok(id);
    }

    let preferred = base.id.as_str();
    let preferred_target = safe_join(&request.instances_root, Path::new(preferred))?;
    if InstanceId::parse(preferred).is_ok() && !preferred_target.exists() {
        return Ok(InstanceId::parse(preferred)?);
    }

    let stem = slugify(name);
    for suffix in 1..10_000u32 {
        let candidate = if suffix == 1 {
            stem.clone()
        } else {
            let label = format!("{stem}-{suffix}");
            if label.len() > 64 {
                format!("{}-{suffix}", &stem[..48])
            } else {
                label
            }
        };
        let Ok(id) = InstanceId::parse(&candidate) else {
            continue;
        };
        let target = safe_join(&request.instances_root, Path::new(id.as_str()))?;
        if !target.exists() {
            return Ok(id);
        }
    }
    Err(BackupError::invalid_archive(
        "could not allocate a unique instance id",
    ))
}

fn slugify(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut dash = false;
    for character in value.chars() {
        let character = character.to_ascii_lowercase();
        if character.is_ascii_alphanumeric() || matches!(character, '.' | '_') {
            out.push(character);
            dash = false;
        } else if !dash {
            out.push('-');
            dash = true;
        }
    }
    let mut out = out
        .trim_matches(|character: char| character == '-' || character == '.')
        .to_owned();
    if out.is_empty()
        || !out
            .chars()
            .next()
            .is_some_and(|character| character.is_ascii_lowercase() || character.is_ascii_digit())
    {
        out = format!("instance-{out}");
    }
    if out.len() > 48 {
        out.truncate(48);
    }
    if InstanceId::parse(&out).is_ok() {
        out
    } else {
        "imported".to_owned()
    }
}

fn copy_directory(
    source: &Path,
    destination: &Path,
    excluded: &mut Vec<ImportExclusion>,
) -> Result<()> {
    create_dir_all(destination)?;
    let mut walker = WalkDir::new(source)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter();
    while let Some(entry) = walker.next() {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                excluded.push(ImportExclusion {
                    path: error
                        .path()
                        .map(|path| path.display().to_string())
                        .unwrap_or_default(),
                    reason: ImportExclusionReason::Unreadable,
                });
                continue;
            }
        };
        if entry.path() == source {
            continue;
        }
        let Some(relative) = relative_string(source, entry.path()) else {
            excluded.push(ImportExclusion {
                path: entry.path().display().to_string(),
                reason: ImportExclusionReason::Unreadable,
            });
            continue;
        };
        if entry.file_type().is_dir() {
            if is_local_user_data(&relative) {
                excluded.push(ImportExclusion {
                    path: format!("{relative}/"),
                    reason: ImportExclusionReason::LocalUserData,
                });
                walker.skip_current_dir();
            }
            continue;
        }
        if entry.file_type().is_symlink() {
            excluded.push(ImportExclusion {
                path: relative,
                reason: ImportExclusionReason::Symlink,
            });
            continue;
        }
        if is_local_user_data(&relative) {
            excluded.push(ImportExclusion {
                path: relative,
                reason: ImportExclusionReason::LocalUserData,
            });
            continue;
        }
        let target = safe_join(destination, Path::new(&relative)).map_err(|error| {
            BackupError::UnsafeEntry {
                entry: relative.clone(),
                reason: error.to_string(),
            }
        })?;
        copy_atomic(entry.path(), &target)?;
    }
    Ok(())
}

fn relative_string(root: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(root).ok()?;
    let text = relative.to_str()?;
    let components = launcher_utils::paths::normalize_relative(Path::new(text)).ok()?;
    Some(components.join("/"))
}

fn summarize(
    root: &Path,
    manifest: &InstanceManifest,
) -> Result<(u64, u64, BTreeMap<FileClass, u64>, Vec<String>)> {
    let game_dir = manifest.paths.game_directory.trim_matches('/').to_owned();
    let mut files = 0u64;
    let mut bytes = 0u64;
    let mut classes = BTreeMap::new();
    let mut unknown = Vec::new();
    for entry in WalkDir::new(root).follow_links(false) {
        let entry = entry.map_err(|error| BackupError::Io {
            path: error
                .path()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| root.to_path_buf()),
            source: error
                .io_error()
                .map(|io| std::io::Error::new(io.kind(), io.to_string()))
                .unwrap_or_else(|| std::io::Error::other("walk failed")),
        })?;
        if entry.path() == root || entry.file_type().is_dir() {
            continue;
        }
        let relative = relative_string(root, entry.path()).unwrap_or_default();
        if relative == "instance.json" {
            *classes.entry(FileClass::LauncherState).or_insert(0) += 1;
            continue;
        }
        let class = classify(&relative, &game_dir);
        *classes.entry(class).or_insert(0) += 1;
        if class == FileClass::Other {
            unknown.push(relative);
        }
        files += 1;
        bytes = bytes.saturating_add(entry.metadata().map(|m| m.len()).unwrap_or(0));
    }
    Ok((files, bytes, classes, unknown))
}

fn classify(relative: &str, game_dir: &str) -> FileClass {
    if relative == "instance.json" || relative.starts_with("state/") {
        return FileClass::LauncherState;
    }
    let prefix = format!("{game_dir}/");
    let inside = relative.strip_prefix(&prefix).unwrap_or(relative);
    let first = inside.split('/').next().unwrap_or(inside);
    match first {
        "mods" => FileClass::Mods,
        "config" | "defaultconfigs" => FileClass::Configs,
        "saves" => FileClass::Worlds,
        "resourcepacks" => FileClass::ResourcePacks,
        "shaderpacks" => FileClass::ShaderPacks,
        "datapacks" => FileClass::Datapacks,
        "options.txt" | "optionsof.txt" | "optionsshaders.txt" | "servers.dat"
        | "servers.dat_old" | "keybindings.txt" => FileClass::Configs,
        _ => FileClass::Other,
    }
}

fn is_local_user_data(relative: &str) -> bool {
    let lowered = relative.to_ascii_lowercase();
    let components: Vec<&str> = lowered.split('/').collect();
    if components.iter().any(|component| {
        matches!(
            *component,
            "logs"
                | "crash-reports"
                | "cache"
                | ".cache"
                | "webcache"
                | "natives"
                | ".mixin.out"
                | "debug"
                | ".git"
        )
    }) {
        return true;
    }
    let name = components.last().copied().unwrap_or_default();
    matches!(
        name,
        "session.lock"
            | "usercache.json"
            | "usercache.json_old"
            | "launcher_accounts.json"
            | "launcher_msa_credentials.json"
            | "launcher_profiles.json"
            | "launcher_log.txt"
            | ".ds_store"
            | "thumbs.db"
            | "desktop.ini"
    ) || name.starts_with(".clyro-tmp-")
}

/// Import a source with the default (no-op) observer.
pub fn import(
    source: impl Into<PathBuf>,
    instances_root: impl Into<PathBuf>,
) -> Result<ImportReport> {
    import_instance(ImportRequest::new(source, instances_root), &NoopObserver)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_are_safe_and_stable() {
        assert_eq!(slugify("Survival 1.21"), "survival-1.21");
        assert_eq!(slugify("  ../evil  "), "evil");
        assert!(InstanceId::parse(&slugify("Already Good")).is_ok());
        assert!(InstanceId::parse(&slugify("")).is_ok());
    }

    #[test]
    fn local_user_data_is_recognised_at_any_depth() {
        assert!(is_local_user_data("game/logs/latest.log"));
        assert!(is_local_user_data("game/saves/world/session.lock"));
        assert!(is_local_user_data("game/launcher_accounts.json"));
        assert!(!is_local_user_data("game/saves/world/level.dat"));
        assert!(!is_local_user_data("game/config/a.toml"));
        assert!(!is_local_user_data("game/mods/a.jar"));
    }

    #[test]
    fn classification_covers_the_standard_dirs() {
        assert_eq!(classify("game/mods/a.jar", "game"), FileClass::Mods);
        assert_eq!(classify("game/config/a.toml", "game"), FileClass::Configs);
        assert_eq!(
            classify("game/saves/w/level.dat", "game"),
            FileClass::Worlds
        );
        assert_eq!(classify("instance.json", "game"), FileClass::LauncherState);
        assert_eq!(classify("game/unknown.bin", "game"), FileClass::Other);
    }
}
