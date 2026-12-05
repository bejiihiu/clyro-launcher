//! Reading a Prism / MultiMC instance into the normalized model.
//!
//! The instance is physical: every portable file already exists. Import therefore
//! produces a **final** lock, because SHA-256 can be computed from the bytes on
//! disk. `mods/`, `resourcepacks/`, `shaderpacks/`, `datapacks/` and `scripts/`
//! become artifacts with [`ArtifactSource::Embedded`]; `config/` becomes a common
//! override layer. Local user data is excluded unless the caller opts in, and
//! everything that is not modelled (unknown components, `patches/`,
//! `libraries/`, `jarmods/`, other top-level entries) lands in the diagnostic
//! report instead of being dropped silently.
//!
//! Order is: gate the ZIP, extract into the caller's staging directory, parse both
//! documents, map components, classify the game directory, hash content, then let
//! `pack-lock` assemble and validate the final lock. Hostile or contradictory input
//! stops before a lock is returned.

use std::collections::BTreeSet;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use pack_core::{
    Artifact, ArtifactKind, ArtifactMetadata, ArtifactSource, GameRef, LoaderRef, LockStage,
    LockedRuntime, OverrideEntry, OverrideSet, PackError, PackLock, PackManifest, Side,
};
use pack_format_api::{
    EmbeddedFile, FormatError, FormatKind, ImportInput, NormalizedPack, OverrideTree,
    OverrideTrees, PackFile, Provenance, read_override_tree,
};
use pack_security::{
    ArchiveLimits, ExtractOptions, SecurityError, extract_path, extract_reader, inspect_path,
    inspect_reader,
};

use crate::PrismImportOptions;
use crate::detect::MAX_DOCUMENT_BYTES;
use crate::mapping::{
    ARTIFACT_AREAS, GAME_DIR_MULTIMC, GAME_DIR_PRISM, INSTANCE_CFG_FILE, LAUNCHER_STATE_DIRS,
    MMC_PACK_FILE, PRISM_FORMAT_VERSION, PortableArea, TopLevel, UID_MINECRAFT, USER_DATA_DIRS,
    USER_DATA_FILES, artifact_id_for_path, classify_top_level, imported_pack_version,
    loader_from_uid, pack_id_from_name,
};
use crate::report::{
    CachedRequirement, ComponentInfo, ComponentRole, GameDirectory, IgnoreReason,
    ImportDiagnostics, InstanceSettings, PrismImport, PrismWarning,
};
use crate::wire::{InstanceConfig, MmcComponent, MmcPack};

/// Settings Prism keeps per instance that the pack model cannot represent.
const NOT_MODELLED_SETTINGS: &[&str] = &[
    "JavaPath",
    "MaxMemAlloc",
    "MinMemAlloc",
    "OverrideMemory",
    "OverrideJavaLocation",
    "OverrideJava",
    "OverrideJavaArgs",
    "JvmArgs",
    "iconKey",
    "LaunchMaximized",
    "logPrePostOutput",
];

/// Hard cap for how many names the diagnostics reader looks at per directory.
const DIAGNOSTIC_NAME_LIMIT: usize = 64;

pub(crate) fn import_blocking(
    input: &ImportInput,
    options: PrismImportOptions,
) -> Result<PrismImport, FormatError> {
    let limits = input.effective_limits();
    let (root, archive_warnings) = materialize(input, &limits)?;

    let pack_text = read_document(&root, MMC_PACK_FILE)?;
    let wire: MmcPack = serde_json::from_str(&pack_text)
        .map_err(|source| FormatError::Pack(PackError::Json { source }))?;
    validate_wire_header(&wire)?;

    let cfg_text = read_document(&root, INSTANCE_CFG_FILE)?;
    let cfg = InstanceConfig::parse(&cfg_text)?;

    let mut diagnostics = ImportDiagnostics {
        instance: instance_settings(&cfg),
        ..ImportDiagnostics::default()
    };
    apply_instance_warnings(&cfg, &mut diagnostics);

    let (game_path, game_directory) = choose_game_directory(&root, &mut diagnostics)?;
    diagnostics.game_dir = Some(game_directory);

    let (game_version, loader) = map_components(&wire, &mut diagnostics)?;
    let game = GameChoice {
        path: game_path,
        directory: game_directory,
        version: game_version,
    };
    let name = instance_name(&cfg, input, &root);

    let mut budget = Budget::default();
    let mut collected = Collected::default();
    let mut common_files = Vec::new();

    for area in ARTIFACT_AREAS {
        let directory = game.path.join(area.dir_name());
        if !directory_exists(&directory)? {
            continue;
        }
        let tree = read_override_tree(&directory, &limits)?;
        budget.add(&tree, &limits, &directory)?;
        collect_artifacts(
            &mut collected,
            &tree,
            Some(area.dir_name()),
            area.kind(),
            game.directory.as_str(),
            &mut diagnostics,
        )?;
    }

    let config_dir = game.path.join(PortableArea::Config.dir_name());
    if directory_exists(&config_dir)? {
        let tree = read_override_tree(&config_dir, &limits)?;
        budget.add(&tree, &limits, &config_dir)?;
        common_files = tree
            .files
            .iter()
            .map(|file| {
                let mut pack_file = file.clone();
                pack_file.path = format!("{}/{}", PortableArea::Config.dir_name(), file.path);
                pack_file
            })
            .collect();
    }

    collect_user_data(
        &game.path,
        options.include_user_data,
        &limits,
        &mut budget,
        &mut collected,
        &mut diagnostics,
    )?;

    scan_game_directory(&game.path, &mut diagnostics)?;
    let patches = scan_instance_root(&root, &mut diagnostics)?;
    if !patches.is_empty() {
        diagnostics.warn(PrismWarning::PatchesNotModelled {
            count: patches.len(),
        });
    }
    diagnostics.patches = patches;

    let overrides = OverrideTrees {
        common: OverrideTree {
            root: game.path.clone(),
            files: common_files,
        },
        client: OverrideTree::empty(root.join("client-overrides")),
        server: OverrideTree::empty(root.join("server-overrides")),
    };

    let mut requires = Vec::new();
    if !collected.artifacts.is_empty() {
        requires.push("sources.embedded".to_owned());
    }
    let manifest = build_manifest(&name, &cfg, &game, &loader, requires, &mut diagnostics)?;
    let lock = build_lock(
        manifest.clone(),
        LockedRuntime {
            game: manifest.game.clone(),
            loader: manifest.loader.clone(),
            java: None,
        },
        collected.artifacts,
        override_set(&overrides),
    )?;

    let mut warnings = archive_warnings;
    warnings.extend(diagnostics.warnings.iter().map(ToString::to_string));

    tracing::debug!(
        pack = %manifest.id,
        game_dir = %game.directory,
        components = wire.components.len(),
        artifacts = lock.artifacts.len(),
        overrides = overrides.common.files.len(),
        "Prism instance imported as a final lock"
    );

    Ok(PrismImport {
        pack: NormalizedPack {
            manifest,
            lock,
            overrides,
            embedded: collected.embedded,
            repository_files: Vec::new(),
            warnings,
            provenance: Provenance {
                format: FormatKind::Prism,
                origin: input.origin.clone(),
            },
            content_root: root,
        },
        diagnostics,
    })
}

fn validate_wire_header(wire: &MmcPack) -> Result<(), FormatError> {
    if wire.format_version != PRISM_FORMAT_VERSION {
        return Err(FormatError::Unsupported {
            format: FormatKind::Prism,
            detail: format!(
                "{MMC_PACK_FILE} formatVersion {} is not supported (this build reads {PRISM_FORMAT_VERSION})",
                wire.format_version
            ),
        });
    }
    if wire.components.is_empty() {
        return Err(FormatError::InvalidInput {
            detail: format!("{MMC_PACK_FILE} has no components"),
        });
    }

    let mut seen = BTreeSet::new();
    for component in &wire.components {
        if component.uid.trim().is_empty() {
            return Err(FormatError::InvalidInput {
                detail: format!("{MMC_PACK_FILE} contains a component with an empty uid"),
            });
        }
        if !seen.insert(component.uid.as_str()) {
            return Err(FormatError::InvalidInput {
                detail: format!(
                    "{MMC_PACK_FILE} lists component `{}` more than once",
                    component.uid
                ),
            });
        }
    }
    Ok(())
}

fn map_components(
    wire: &MmcPack,
    diagnostics: &mut ImportDiagnostics,
) -> Result<(String, Option<LoaderRef>), FormatError> {
    let game_component = wire
        .components
        .iter()
        .find(|component| component.uid == UID_MINECRAFT)
        .ok_or_else(|| FormatError::InvalidInput {
            detail: format!("{MMC_PACK_FILE} has no `{UID_MINECRAFT}` component"),
        })?;
    if game_component.disabled {
        return Err(FormatError::InvalidInput {
            detail: format!("the `{UID_MINECRAFT}` component is disabled"),
        });
    }
    let game_version = game_component.version.trim();
    if game_version.is_empty() {
        return Err(FormatError::InvalidInput {
            detail: format!("the `{UID_MINECRAFT}` component has no version"),
        });
    }

    let active_loaders: Vec<(pack_core::LoaderType, &MmcComponent)> = wire
        .components
        .iter()
        .filter(|component| !component.disabled)
        .filter_map(|component| loader_from_uid(&component.uid).map(|kind| (kind, component)))
        .collect();
    if active_loaders.len() > 1 {
        let names = active_loaders
            .iter()
            .map(|(kind, component)| format!("{kind} ({})", component.version))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(FormatError::InvalidInput {
            detail: format!("{MMC_PACK_FILE} lists conflicting mod loaders: {names}"),
        });
    }
    let loader = match active_loaders.first() {
        Some((kind, component)) => {
            let version = component.version.trim();
            if version.is_empty() {
                return Err(FormatError::InvalidInput {
                    detail: format!("the `{}` component has no version", component.uid),
                });
            }
            Some(LoaderRef::new(*kind, version))
        }
        None => None,
    };

    for component in &wire.components {
        let role = if component.uid == UID_MINECRAFT {
            ComponentRole::Minecraft
        } else if let Some(kind) = loader_from_uid(&component.uid) {
            ComponentRole::Loader(kind)
        } else {
            ComponentRole::Unknown
        };
        let info = component_info(component, role);
        if component.disabled && role != ComponentRole::Unknown {
            diagnostics.warn(PrismWarning::DisabledComponent {
                uid: component.uid.clone(),
            });
        }
        if role == ComponentRole::Unknown {
            diagnostics.warn(PrismWarning::UnknownComponent {
                uid: component.uid.clone(),
                version: component.version.clone(),
            });
            diagnostics.unknown_components.push(info.clone());
        }
        diagnostics.components.push(info);
    }

    Ok((game_version.to_owned(), loader))
}

fn component_info(component: &MmcComponent, role: ComponentRole) -> ComponentInfo {
    ComponentInfo {
        uid: component.uid.clone(),
        version: component.version.clone(),
        important: component.important,
        disabled: component.disabled,
        dependency_only: component.dependency_only,
        cached_name: component.cached_name.clone(),
        cached_version: component.cached_version.clone(),
        cached_requires: component
            .cached_requires
            .iter()
            .map(|requirement| CachedRequirement {
                uid: requirement.uid.clone(),
                equals: requirement.equals.clone(),
                suggests: requirement.suggests.clone(),
            })
            .collect(),
        role,
    }
}

struct GameChoice {
    path: PathBuf,
    directory: GameDirectory,
    version: String,
}

fn choose_game_directory(
    root: &Path,
    diagnostics: &mut ImportDiagnostics,
) -> Result<(PathBuf, GameDirectory), FormatError> {
    let prism = root.join(GAME_DIR_PRISM);
    let multimc = root.join(GAME_DIR_MULTIMC);
    let prism_state = directory_state(&prism)?;
    let multimc_state = directory_state(&multimc)?;

    match (prism_state, multimc_state) {
        (Some(true), Some(true)) => {
            diagnostics.warn(PrismWarning::BothGameDirectories {
                used: GAME_DIR_PRISM,
                ignored: GAME_DIR_MULTIMC,
            });
            diagnostics.ignore(GAME_DIR_MULTIMC, IgnoreReason::SecondGameDirectory);
            Ok((prism, GameDirectory::Minecraft))
        }
        (Some(true), None) => Ok((prism, GameDirectory::Minecraft)),
        (None, Some(true)) => Ok((multimc, GameDirectory::DotMinecraft)),
        (Some(false), _) => Err(FormatError::InvalidInput {
            detail: format!("{GAME_DIR_PRISM} exists but is not a directory"),
        }),
        (_, Some(false)) => Err(FormatError::InvalidInput {
            detail: format!("{GAME_DIR_MULTIMC} exists but is not a directory"),
        }),
        (None, None) => Err(FormatError::NotRecognized {
            detail: format!(
                "the instance has no {GAME_DIR_PRISM}/ or {GAME_DIR_MULTIMC}/ game directory"
            ),
        }),
    }
}

/// `Ok(Some(true))` for a directory, `Ok(Some(false))` for an existing non-directory,
/// `Ok(None)` when nothing exists.
fn directory_state(path: &Path) -> Result<Option<bool>, FormatError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(FormatError::Symlink {
            path: path.to_path_buf(),
        }),
        Ok(metadata) => Ok(Some(metadata.is_dir())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(FormatError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn directory_exists(path: &Path) -> Result<bool, FormatError> {
    match directory_state(path)? {
        Some(true) => Ok(true),
        Some(false) => Err(FormatError::InvalidInput {
            detail: format!("{} exists but is not a directory", path.display()),
        }),
        None => Ok(false),
    }
}

fn instance_name(cfg: &InstanceConfig, input: &ImportInput, root: &Path) -> String {
    let from_cfg = cfg.name().map(str::trim).filter(|name| !name.is_empty());
    let from_input = input
        .path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(str::trim)
        .filter(|name| !name.is_empty());
    let from_root = root
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::trim)
        .filter(|name| !name.is_empty());

    let raw = from_cfg
        .or(from_input)
        .or(from_root)
        .unwrap_or("Prism instance");
    let cleaned: String = raw.chars().filter(|ch| !ch.is_control()).collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        return "Prism instance".to_owned();
    }
    truncate_bytes(cleaned, 128).0.to_owned()
}

fn instance_settings(cfg: &InstanceConfig) -> InstanceSettings {
    InstanceSettings {
        name: cfg.name().map(str::to_owned),
        icon_key: cfg.icon_key().map(str::to_owned),
        notes: cfg.notes().map(str::to_owned),
        java_path: cfg.java_path().map(str::to_owned),
        min_mem_alloc_mb: cfg.min_mem_alloc_mb(),
        max_mem_alloc_mb: cfg.max_mem_alloc_mb(),
        instance_type: cfg.instance_type().map(str::to_owned),
        launch_maximized: cfg.launch_maximized(),
        override_memory: cfg.override_memory(),
        override_java_location: cfg.override_java_location(),
        override_java_args: cfg.override_java_args(),
        entries: cfg.entries().clone(),
    }
}

fn apply_instance_warnings(cfg: &InstanceConfig, diagnostics: &mut ImportDiagnostics) {
    if let Some(value) = cfg.instance_type()
        && value != "OneSix"
    {
        diagnostics.warn(PrismWarning::NonOneSixInstance {
            value: value.to_owned(),
        });
    }
    let keys: Vec<String> = NOT_MODELLED_SETTINGS
        .iter()
        .filter(|key| cfg.entries().contains_key(**key))
        .map(|key| (*key).to_owned())
        .collect();
    if !keys.is_empty() {
        diagnostics.warn(PrismWarning::InstanceSettingsNotModelled { keys });
    }
}

/// Hashing/limit budget shared by every content tree in one instance.
#[derive(Default)]
struct Budget {
    files: usize,
    bytes: u64,
}

impl Budget {
    fn add(
        &mut self,
        tree: &OverrideTree,
        limits: &ArchiveLimits,
        path: &Path,
    ) -> Result<(), FormatError> {
        self.files = self.files.saturating_add(tree.files.len());
        self.bytes = self.bytes.saturating_add(tree.total_bytes());
        if self.files > limits.max_entries {
            return Err(FormatError::LimitExceeded {
                path: path.to_path_buf(),
                detail: format!("more than {} files across the instance", limits.max_entries),
            });
        }
        if self.bytes > limits.max_uncompressed_total {
            return Err(FormatError::LimitExceeded {
                path: path.to_path_buf(),
                detail: format!(
                    "content exceeds the {} byte total limit",
                    limits.max_uncompressed_total
                ),
            });
        }
        Ok(())
    }

    fn add_file(
        &mut self,
        file: &PackFile,
        limits: &ArchiveLimits,
        path: &Path,
    ) -> Result<(), FormatError> {
        self.files = self.files.saturating_add(1);
        self.bytes = self.bytes.saturating_add(file.size);
        if self.files > limits.max_entries || self.bytes > limits.max_uncompressed_total {
            return Err(FormatError::LimitExceeded {
                path: path.to_path_buf(),
                detail: "content exceeds the instance limits".to_owned(),
            });
        }
        Ok(())
    }
}

#[derive(Default)]
struct Collected {
    artifacts: Vec<Artifact>,
    embedded: Vec<EmbeddedFile>,
    used_ids: BTreeSet<String>,
}

fn collect_artifacts(
    collected: &mut Collected,
    tree: &OverrideTree,
    prefix: Option<&str>,
    kind: ArtifactKind,
    game_name: &str,
    diagnostics: &mut ImportDiagnostics,
) -> Result<(), FormatError> {
    for file in &tree.files {
        let target = match prefix {
            Some(prefix) => format!("{prefix}/{}", file.path),
            None => file.path.clone(),
        };
        if file.size == 0 {
            diagnostics.warn(PrismWarning::EmptyFileSkipped {
                path: target.clone(),
            });
            continue;
        }
        let id = artifact_id_for_path(&target, &mut collected.used_ids)?;
        let embedded_path = format!("{game_name}/{target}");
        collected.artifacts.push(Artifact {
            id: id.clone(),
            kind,
            target,
            side: Side::Both,
            required: true,
            size: file.size,
            hashes: file.hashes.clone(),
            source: ArtifactSource::Embedded {
                path: embedded_path.clone(),
            },
            metadata: Some(ArtifactMetadata {
                name: file.path.rsplit('/').next().map(str::to_owned),
                ..ArtifactMetadata::default()
            }),
        });
        collected.embedded.push(EmbeddedFile {
            path: embedded_path,
            size: file.size,
            hashes: file.hashes.clone(),
            artifact_id: Some(id),
        });
    }
    Ok(())
}

fn collect_user_data(
    game_dir: &Path,
    include: bool,
    limits: &ArchiveLimits,
    budget: &mut Budget,
    collected: &mut Collected,
    diagnostics: &mut ImportDiagnostics,
) -> Result<(), FormatError> {
    let mut count = 0usize;
    for name in USER_DATA_DIRS {
        let path = game_dir.join(name);
        if include {
            match directory_state(&path)? {
                Some(true) => {
                    count += 1;
                    diagnostics.ignore(*name, IgnoreReason::UserData);
                    let tree = read_override_tree(&path, limits)?;
                    budget.add(&tree, limits, &path)?;
                    collect_artifacts(
                        collected,
                        &tree,
                        Some(name),
                        ArtifactKind::Other,
                        game_dir_name(game_dir),
                        diagnostics,
                    )?;
                }
                Some(false) => {
                    count += 1;
                    diagnostics.ignore(*name, IgnoreReason::UserData);
                }
                None => {}
            }
        } else {
            // excluded data is never read, so a symlink or an unreadable tree in
            // it must not fail the import of the pack content
            match fs::symlink_metadata(&path) {
                Ok(_) => {
                    count += 1;
                    diagnostics.ignore(*name, IgnoreReason::UserData);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(source) => {
                    return Err(FormatError::Io {
                        path: path.clone(),
                        source,
                    });
                }
            }
        }
    }

    for name in USER_DATA_FILES {
        let path = game_dir.join(name);
        let exists = match fs::symlink_metadata(&path) {
            Ok(_) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(source) => {
                return Err(FormatError::Io {
                    path: path.clone(),
                    source,
                });
            }
        };
        if !exists {
            continue;
        }
        count += 1;
        diagnostics.ignore(*name, IgnoreReason::UserData);
        if include {
            let Some(file) = read_single_file(game_dir, name, limits)? else {
                continue;
            };
            budget.add_file(&file, limits, &path)?;
            let mut tree = OverrideTree::empty(game_dir);
            tree.files.push(file);
            collect_artifacts(
                collected,
                &tree,
                None,
                ArtifactKind::File,
                game_dir_name(game_dir),
                diagnostics,
            )?;
        }
    }

    if count > 0 {
        if include {
            diagnostics.warn(PrismWarning::UserDataIncluded { count });
        } else {
            diagnostics.warn(PrismWarning::UserDataExcluded { count });
        }
    }
    Ok(())
}

fn game_dir_name(path: &Path) -> &'static str {
    match path.file_name().and_then(|name| name.to_str()) {
        Some(GAME_DIR_MULTIMC) => GAME_DIR_MULTIMC,
        _ => GAME_DIR_PRISM,
    }
}

fn read_single_file(
    root: &Path,
    name: &str,
    limits: &ArchiveLimits,
) -> Result<Option<PackFile>, FormatError> {
    let path = root.join(name);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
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
        return Ok(None);
    }
    if metadata.len() > limits.max_file_size {
        return Err(FormatError::LimitExceeded {
            path,
            detail: format!(
                "{} bytes exceeds the {} byte per-file limit",
                metadata.len(),
                limits.max_file_size
            ),
        });
    }
    let sha256 = launcher_utils::hash_file(launcher_utils::HashAlgorithm::Sha256, &path)?;
    Ok(Some(PackFile::new(name, metadata.len(), sha256)))
}

fn scan_game_directory(
    game_dir: &Path,
    diagnostics: &mut ImportDiagnostics,
) -> Result<(), FormatError> {
    let mut names = directory_names(game_dir)?;
    names.sort();
    for name in names {
        if matches!(classify_top_level(&name), TopLevel::Unknown) {
            diagnostics.ignore(name, IgnoreReason::UnknownTopLevel);
        }
    }
    Ok(())
}

fn scan_instance_root(
    root: &Path,
    diagnostics: &mut ImportDiagnostics,
) -> Result<Vec<String>, FormatError> {
    let mut patches = Vec::new();
    let mut names = directory_names(root)?;
    names.sort();
    for name in names {
        if name == MMC_PACK_FILE
            || name == INSTANCE_CFG_FILE
            || name == GAME_DIR_PRISM
            || name == GAME_DIR_MULTIMC
        {
            continue;
        }
        if LAUNCHER_STATE_DIRS.contains(&name.as_str()) {
            let path = root.join(&name);
            diagnostics.ignore(name.clone(), IgnoreReason::LauncherManaged);
            if name == "patches" {
                patches = list_file_names(&path, DIAGNOSTIC_NAME_LIMIT);
                continue;
            }
            let count = count_files_bounded(&path, DIAGNOSTIC_NAME_LIMIT);
            if count > 0 {
                diagnostics.warn(PrismWarning::LauncherStateNotModelled { path: name, count });
            }
            continue;
        }
        if name == "icon.png" || name == "instance.cfg.bak" || name == "mmc-pack.json.bak" {
            diagnostics.ignore(name, IgnoreReason::LauncherManaged);
            continue;
        }
        diagnostics.ignore(name, IgnoreReason::UnknownTopLevel);
    }
    Ok(patches)
}

fn directory_names(root: &Path) -> Result<Vec<String>, FormatError> {
    let entries = fs::read_dir(root).map_err(|source| FormatError::Io {
        path: root.to_path_buf(),
        source,
    })?;
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| FormatError::Io {
            path: root.to_path_buf(),
            source,
        })?;
        names.push(entry.file_name().to_string_lossy().into_owned());
        if names.len() >= DIAGNOSTIC_NAME_LIMIT {
            break;
        }
    }
    Ok(names)
}

fn count_files_bounded(root: &Path, limit: usize) -> usize {
    let mut count = 0usize;
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            if count >= limit {
                return count;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                stack.push(entry.path());
            } else if file_type.is_file() {
                count += 1;
            }
        }
    }
    count
}

fn list_file_names(root: &Path, limit: usize) -> Vec<String> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .take(limit)
        .collect();
    names.sort();
    names
}

fn build_manifest(
    name: &str,
    cfg: &InstanceConfig,
    game: &GameChoice,
    loader: &Option<LoaderRef>,
    requires: Vec<String>,
    diagnostics: &mut ImportDiagnostics,
) -> Result<PackManifest, FormatError> {
    let description = cfg.notes().map(|notes| {
        let cleaned: String = notes
            .chars()
            .map(|ch| {
                if ch.is_control() && !matches!(ch, '\n' | '\r' | '\t') {
                    ' '
                } else {
                    ch
                }
            })
            .collect();
        let notes = cleaned.trim();
        let (kept, truncated) = truncate_bytes(notes, 64 * 1024);
        if truncated {
            diagnostics.warn(PrismWarning::DescriptionTruncated {
                original: notes.len(),
                kept: kept.len(),
            });
        }
        kept.to_owned()
    });
    diagnostics.warn(PrismWarning::NoPackVersion);

    Ok(PackManifest {
        schema_version: 1,
        id: pack_id_from_name(name)?,
        name: name.to_owned(),
        version: imported_pack_version(),
        summary: None,
        description,
        authors: Vec::new(),
        license: None,
        links: pack_core::Links::default(),
        game: GameRef::minecraft(game.version.clone()),
        loader: loader.clone(),
        java: None,
        distribution: pack_core::Distribution::default(),
        requires,
        dependencies: Vec::new(),
        overrides: pack_core::OverrideLayout::default(),
        icon: None,
        screenshots: Vec::new(),
    })
}

/// Cuts `text` at a UTF-8 boundary at or below `max` bytes.
fn truncate_bytes(text: &str, max: usize) -> (&str, bool) {
    if text.len() <= max {
        return (text, false);
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], true)
}

fn build_lock(
    manifest: PackManifest,
    runtime: LockedRuntime,
    artifacts: Vec<Artifact>,
    overrides: OverrideSet,
) -> Result<PackLock, FormatError> {
    pack_lock::LockBuilder::new(manifest)
        .runtime(runtime)
        .artifacts(artifacts)
        .overrides(overrides)
        .stage(LockStage::Final)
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
                list: "Prism content",
                id,
            })
        }
        pack_lock::BuildError::DuplicateTarget { target, .. } => {
            FormatError::Pack(PackError::DuplicateTarget {
                list: "Prism content",
                target,
            })
        }
        pack_lock::BuildError::DuplicateOverridePath { path, .. } => {
            FormatError::Pack(PackError::DuplicateTarget {
                list: "Prism overrides",
                target: path,
            })
        }
        pack_lock::BuildError::TargetCollision { target, .. } => {
            FormatError::Pack(PackError::DuplicateTarget {
                list: "Prism overrides",
                target,
            })
        }
        other => FormatError::InvalidInput {
            detail: other.to_string(),
        },
    }
}

fn override_set(trees: &OverrideTrees) -> OverrideSet {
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
                detail: format!("{name} is missing from the instance root"),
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
            detail: format!("{name} is missing from the instance root"),
        });
    }
    if metadata.len() > MAX_DOCUMENT_BYTES {
        return Err(FormatError::LimitExceeded {
            path,
            detail: format!("{name} is larger than {MAX_DOCUMENT_BYTES} bytes"),
        });
    }
    let text = fs::read_to_string(&path).map_err(|source| FormatError::Io { path, source })?;
    Ok(match text.strip_prefix('\u{feff}') {
        Some(stripped) => stripped.to_owned(),
        None => text,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_respects_char_boundaries() {
        let text = "пример";
        let (kept, truncated) = truncate_bytes(text, 7);
        assert!(truncated);
        assert!(text.starts_with(kept));
        assert!(kept.len() <= 7);
    }

    #[test]
    fn conflicting_loaders_are_rejected() {
        let wire: MmcPack = serde_json::from_str(
            r#"{"formatVersion":1,"components":[
                {"uid":"net.minecraft","version":"1.20.1","important":true},
                {"uid":"net.minecraftforge","version":"47.2.0"},
                {"uid":"net.fabricmc.fabric-loader","version":"0.15.0"}
            ]}"#,
        )
        .expect("wire");
        let mut diagnostics = ImportDiagnostics::default();
        let error = map_components(&wire, &mut diagnostics).expect_err("conflict");
        assert_eq!(error.code(), "invalid_input");
        assert!(error.to_string().contains("conflicting"));
    }

    #[test]
    fn missing_game_component_is_rejected() {
        let wire: MmcPack = serde_json::from_str(
            r#"{"formatVersion":1,"components":[{"uid":"net.minecraftforge","version":"47.2.0"}]}"#,
        )
        .expect("wire");
        let mut diagnostics = ImportDiagnostics::default();
        let error = map_components(&wire, &mut diagnostics).expect_err("no game");
        assert_eq!(error.code(), "invalid_input");
    }
}
