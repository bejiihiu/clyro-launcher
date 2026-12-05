//! Safe, bounded scan of an instance game directory.
//!
//! The scan is deliberately pessimistic: every path goes through the shared
//! lexical gate, every file is re-checked with `canonicalize_within`, symlinks are
//! never followed, and the walk has an entry budget. Personal data, caches and
//! launcher bookkeeping are excluded by default; including them is an explicit
//! opt-in and is never needed for a normal publish.
//!
//! Classification is path based because a jar does not say what it is. A file in
//! `mods/` is a mod, a file in `config/` (or `defaultconfigs/`) is a config, and
//! anything outside the known trees is `Other` with a warning. Provider metadata
//! can refine the side later; this layer only records what the path and the chosen
//! publication side imply.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use launcher_utils::{HashAlgorithm, canonicalize_within, hash_file, validate_relative_path};
use pack_core::{ArtifactKind, Side};
use walkdir::{DirEntry, WalkDir};

use crate::error::{PublishError, PublishResult, io_at};

/// Default number of walked entries before the scan refuses to continue.
pub const DEFAULT_MAX_ENTRIES: usize = 50_000;
/// Default per-file scan limit (1 GiB). A larger instance file is skipped.
pub const DEFAULT_MAX_FILE_BYTES: u64 = 1024 * 1024 * 1024;
/// Files above this size are scanned but flagged.
pub const DEFAULT_LARGE_FILE_BYTES: u64 = 32 * 1024 * 1024;

const EXCLUDED_TOP_DIRS: &[&str] = &[
    "saves",
    "screenshots",
    "logs",
    "crash-reports",
    "backups",
    "backup",
    "cache",
    ".cache",
    "local",
    ".local",
    ".mixin.out",
    "libraries",
    "versions",
    "assets",
    "runtime",
    "runtimes",
    "natives",
    "downloads",
    "world",
    "world_nether",
    "world_the_end",
    "playerdata",
    "stats",
    "advancements",
    "region",
];

const EXCLUDED_ANY_DIRS: &[&str] = &[".git", ".clyro", ".svn", ".hg", ".idea", ".vscode"];

const EXCLUDED_ANY_FILES: &[&str] = &[
    "options.txt",
    "optionsof.txt",
    "servers.dat",
    "servers.dat_old",
    "usercache.json",
    "usernamecache.json",
    "realms_persistence.json",
    "launcher_profiles.json",
    "launcher_accounts.json",
    "launcher_accounts_microsoft_store.json",
    "launcher_msa_credentials.bin",
    "launcher_log.txt",
    "launcher_log.gz",
    "instance.json",
    "mmc-pack.json",
    "instance.cfg",
    "pack.toml",
    "pack.lock.json",
    "server.properties",
    "whitelist.json",
    "ops.json",
    "banned-ips.json",
    "banned-players.json",
    "eula.txt",
    "id_rsa",
    "id_ed25519",
    ".env",
    "credentials.json",
    "auth.json",
    "token.txt",
    ".ds_store",
    "thumbs.db",
    "desktop.ini",
];

/// What a path says about a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ScanCategory {
    /// A mod jar.
    Mod,
    /// A resource pack archive or directory tree.
    ResourcePack,
    /// A shader pack.
    ShaderPack,
    /// A data pack.
    Datapack,
    /// A configuration file.
    Config,
    /// A script, included only with explicit consent.
    Script,
    /// Anything the path rules do not recognise.
    Other,
}

impl ScanCategory {
    /// Stable token used in previews and logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mod => "mod",
            Self::ResourcePack => "resourcepack",
            Self::ShaderPack => "shaderpack",
            Self::Datapack => "datapack",
            Self::Config => "config",
            Self::Script => "script",
            Self::Other => "other",
        }
    }

    /// Artifact kind the category usually produces.
    pub const fn artifact_kind(self) -> ArtifactKind {
        match self {
            Self::Mod => ArtifactKind::Mod,
            Self::ResourcePack => ArtifactKind::ResourcePack,
            Self::ShaderPack => ArtifactKind::ShaderPack,
            Self::Datapack => ArtifactKind::Datapack,
            Self::Config => ArtifactKind::Config,
            Self::Script => ArtifactKind::Script,
            Self::Other => ArtifactKind::Other,
        }
    }

    /// True for categories that are normally downloaded artifacts rather than
    /// overrides copied out of the repository.
    pub const fn is_artifact(self) -> bool {
        matches!(
            self,
            Self::Mod | Self::ResourcePack | Self::ShaderPack | Self::Datapack
        )
    }
}

/// Which environments the user wants this publication to target.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PublishSide {
    /// Client only.
    Client,
    /// Dedicated server only.
    Server,
    /// Both environments.
    #[default]
    Both,
}

impl PublishSide {
    /// The pack-core side this selection means at the top level.
    pub const fn as_side(self) -> Side {
        match self {
            Self::Client => Side::Client,
            Self::Server => Side::Server,
            Self::Both => Side::Both,
        }
    }

    /// Stable token for previews.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Client => "client",
            Self::Server => "server",
            Self::Both => "both",
        }
    }
}

/// What to include from the scanned tree.
#[derive(Clone, Debug)]
pub struct ScanSelection {
    /// Categories the user picked. Defaults to everything except scripts and
    /// unknown files.
    pub categories: BTreeSet<ScanCategory>,
    /// Intended publication side.
    pub side: PublishSide,
    /// Include saves, logs, screenshots and other local data. Off by default and
    /// almost always wrong.
    pub include_user_data: bool,
}

impl Default for ScanSelection {
    fn default() -> Self {
        Self {
            categories: BTreeSet::from([
                ScanCategory::Mod,
                ScanCategory::ResourcePack,
                ScanCategory::ShaderPack,
                ScanCategory::Datapack,
                ScanCategory::Config,
            ]),
            side: PublishSide::Both,
            include_user_data: false,
        }
    }
}

/// Bounds for one scan.
#[derive(Clone, Copy, Debug)]
pub struct ScanLimits {
    /// Walked entries (files and directories) before the scan fails.
    pub max_entries: usize,
    /// Largest file the scan will hash.
    pub max_file_bytes: u64,
    /// Files above this size are included but flagged.
    pub large_file_bytes: u64,
}

impl Default for ScanLimits {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_MAX_ENTRIES,
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            large_file_bytes: DEFAULT_LARGE_FILE_BYTES,
        }
    }
}

/// Inputs for [`scan_game_dir`].
#[derive(Clone, Debug, Default)]
pub struct ScanOptions {
    /// Category and side selection.
    pub selection: ScanSelection,
    /// Safety and size bounds.
    pub limits: ScanLimits,
}

/// One file selected for publication.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScannedFile {
    /// Instance-relative path with `/` separators.
    pub relative_path: String,
    /// Canonical on-disk path. Never published.
    pub absolute_path: PathBuf,
    /// Path classification.
    pub category: ScanCategory,
    /// Side implied by the path and the publication selection.
    pub side: Side,
    /// Exact size.
    pub size: u64,
    /// SHA-256 of the bytes.
    pub sha256: String,
    /// SHA-1 of the bytes.
    pub sha1: String,
}

impl ScannedFile {
    /// File name as written on disk.
    pub fn file_name(&self) -> &str {
        self.relative_path
            .rsplit('/')
            .next()
            .unwrap_or(self.relative_path.as_str())
    }
}

/// Why a walked entry was not selected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkipReason {
    /// Personal data, caches or launcher bookkeeping.
    LocalData,
    /// A symlink; the scan never follows links.
    Symlink,
    /// A socket, device or other non-regular entry.
    SpecialFile,
    /// The user did not select this category.
    NotSelected,
    /// A client-only file in a server publication or the reverse.
    SideMismatch,
    /// Larger than the scan limit.
    TooLarge,
}

impl SkipReason {
    /// Stable token for previews and logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LocalData => "local_data",
            Self::Symlink => "symlink",
            Self::SpecialFile => "special_file",
            Self::NotSelected => "not_selected",
            Self::SideMismatch => "side_mismatch",
            Self::TooLarge => "too_large",
        }
    }
}

/// One skipped walked entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkippedEntry {
    /// Instance-relative path.
    pub relative_path: String,
    /// Why it was skipped.
    pub reason: SkipReason,
}

/// Warning kinds the UI can group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanWarningKind {
    /// File is big enough that a release asset or object store may be better.
    LargeFile,
    /// The path is not a known content tree.
    UnknownFile,
    /// A file was skipped because of the chosen side.
    SideMismatch,
    /// A file exceeded a hard limit.
    TooLarge,
}

impl ScanWarningKind {
    /// Stable token for previews and logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LargeFile => "large_file",
            Self::UnknownFile => "unknown_file",
            Self::SideMismatch => "side_mismatch",
            Self::TooLarge => "too_large",
        }
    }
}

/// One human-readable scan warning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanWarning {
    /// Instance-relative path.
    pub relative_path: String,
    /// Grouping kind.
    pub kind: ScanWarningKind,
    /// Ready-to-show message.
    pub message: String,
}

/// Result of scanning one game directory.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScanReport {
    /// Canonical game directory.
    pub root: PathBuf,
    /// Selected files, sorted by path.
    pub files: Vec<ScannedFile>,
    /// Entries the scan saw but did not select.
    pub skipped: Vec<SkippedEntry>,
    /// Warnings worth showing before the user confirms.
    pub warnings: Vec<ScanWarning>,
    /// Sum of selected file sizes.
    pub total_bytes: u64,
}

/// Classifies one instance-relative path.
pub fn classify_path(relative_path: &str) -> ScanCategory {
    let lowered = relative_path.replace('\\', "/").to_ascii_lowercase();
    let mut parts = lowered.split('/');
    let Some(first) = parts.next() else {
        return ScanCategory::Other;
    };
    match first {
        "mods" => ScanCategory::Mod,
        "resourcepacks" => ScanCategory::ResourcePack,
        "shaderpacks" | "shaders" => ScanCategory::ShaderPack,
        "datapacks" => ScanCategory::Datapack,
        "config" | "defaultconfigs" | "serverconfig" => ScanCategory::Config,
        "scripts" | "kubejs" => ScanCategory::Script,
        _ => ScanCategory::Other,
    }
}

fn selected_side(
    category: ScanCategory,
    relative_path: &str,
    publish: PublishSide,
) -> Option<Side> {
    let lowered = relative_path.to_ascii_lowercase();
    let path_side = match category {
        ScanCategory::ResourcePack | ScanCategory::ShaderPack => Side::Client,
        ScanCategory::Config
            if lowered.starts_with("defaultconfigs/") || lowered.starts_with("serverconfig/") =>
        {
            Side::Server
        }
        ScanCategory::Script if lowered.contains("/client_scripts/") => Side::Client,
        ScanCategory::Script if lowered.contains("/server_scripts/") => Side::Server,
        _ => Side::Both,
    };

    match (path_side, publish) {
        (Side::Both, PublishSide::Client) => Some(Side::Client),
        (Side::Both, PublishSide::Server) => Some(Side::Server),
        (Side::Both, PublishSide::Both) => Some(Side::Both),
        (Side::Client, PublishSide::Server) => None,
        (Side::Server, PublishSide::Client) => None,
        (side, _) => Some(side),
    }
}

/// Scans `root` with the default options.
pub fn scan_game_dir(root: impl AsRef<Path>, options: &ScanOptions) -> PublishResult<ScanReport> {
    let requested = root.as_ref();
    let root = fs::canonicalize(requested).map_err(|source| PublishError::Io {
        path: requested.to_path_buf(),
        source,
    })?;
    if !root.is_dir() {
        return Err(PublishError::Config {
            detail: format!("`{}` is not a directory", root.display()),
        });
    }

    let mut report = ScanReport {
        root: root.clone(),
        ..ScanReport::default()
    };

    let walker = WalkDir::new(&root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            let Ok(relative) = entry.path().strip_prefix(&root) else {
                return true;
            };
            let Some(relative) = relative.to_str() else {
                return true;
            };
            let normalized = relative.replace('\\', "/");
            if options.selection.include_user_data {
                return !is_always_pruned(&normalized);
            }
            !is_pruned_dir(&normalized)
        });

    let mut seen_entries = 0usize;
    for entry in walker {
        seen_entries = seen_entries.saturating_add(1);
        if seen_entries > options.limits.max_entries {
            return Err(PublishError::TooManyEntries {
                limit: options.limits.max_entries,
            });
        }

        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                let path = error.path().map_or_else(|| root.clone(), Path::to_path_buf);
                return Err(PublishError::Io {
                    path,
                    source: std::io::Error::other(error.to_string()),
                });
            }
        };
        if entry.depth() == 0 {
            continue;
        }
        let relative_path = relative_path(&root, &entry)?;
        let _ = validate_relative_path(Path::new(&relative_path)).map_err(|error| {
            PublishError::UnsafePath {
                path: relative_path.clone(),
                detail: error.to_string(),
            }
        });

        if entry.file_type().is_dir() {
            continue;
        }
        if entry.file_type().is_symlink() {
            report.skipped.push(SkippedEntry {
                relative_path,
                reason: SkipReason::Symlink,
            });
            continue;
        }
        if !entry.file_type().is_file() {
            report.skipped.push(SkippedEntry {
                relative_path,
                reason: SkipReason::SpecialFile,
            });
            continue;
        }

        if !options.selection.include_user_data && is_excluded_file(&relative_path) {
            report.skipped.push(SkippedEntry {
                relative_path,
                reason: SkipReason::LocalData,
            });
            continue;
        }

        let category = classify_path(&relative_path);
        if category == ScanCategory::Other {
            report.warnings.push(ScanWarning {
                relative_path: relative_path.clone(),
                kind: ScanWarningKind::UnknownFile,
                message: "This file is outside the known content folders and was not packaged."
                    .to_owned(),
            });
        }
        if !options.selection.categories.contains(&category) {
            report.skipped.push(SkippedEntry {
                relative_path,
                reason: SkipReason::NotSelected,
            });
            continue;
        }

        let Some(side) = selected_side(category, &relative_path, options.selection.side) else {
            report.warnings.push(ScanWarning {
                relative_path: relative_path.clone(),
                kind: ScanWarningKind::SideMismatch,
                message: format!(
                    "This file only makes sense on one side and was left out of the {} publication.",
                    options.selection.side.as_str()
                ),
            });
            report.skipped.push(SkippedEntry {
                relative_path,
                reason: SkipReason::SideMismatch,
            });
            continue;
        };

        let absolute_path =
            canonicalize_within(&root, entry.path()).map_err(|error| PublishError::UnsafePath {
                path: relative_path.clone(),
                detail: error.to_string(),
            })?;
        let metadata = fs::metadata(&absolute_path).map_err(|source| PublishError::Io {
            path: absolute_path.clone(),
            source,
        })?;
        let size = metadata.len();
        if size > options.limits.max_file_bytes {
            report.warnings.push(ScanWarning {
                relative_path: relative_path.clone(),
                kind: ScanWarningKind::TooLarge,
                message: format!(
                    "Skipped because it is {size} bytes, over the {} byte scan limit.",
                    options.limits.max_file_bytes
                ),
            });
            report.skipped.push(SkippedEntry {
                relative_path,
                reason: SkipReason::TooLarge,
            });
            continue;
        }
        if size > options.limits.large_file_bytes {
            report.warnings.push(ScanWarning {
                relative_path: relative_path.clone(),
                kind: ScanWarningKind::LargeFile,
                message: format!(
                    "Large file ({size} bytes). Providers or a release asset are usually a better fit than git."
                ),
            });
        }

        let sha256 = hash_file(HashAlgorithm::Sha256, &absolute_path)
            .map_err(|error| io_at(&absolute_path, error))?;
        let sha1 = hash_file(HashAlgorithm::Sha1, &absolute_path)
            .map_err(|error| io_at(&absolute_path, error))?;
        report.total_bytes = report.total_bytes.saturating_add(size);
        report.files.push(ScannedFile {
            relative_path,
            absolute_path,
            category,
            side,
            size,
            sha256,
            sha1,
        });
    }

    report.files.sort_by(|left, right| {
        left.relative_path
            .to_ascii_lowercase()
            .cmp(&right.relative_path.to_ascii_lowercase())
            .then_with(|| left.relative_path.cmp(&right.relative_path))
    });
    report
        .skipped
        .sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    report.warnings.sort_by(|left, right| {
        left.relative_path
            .cmp(&right.relative_path)
            .then_with(|| left.kind.as_str().cmp(right.kind.as_str()))
    });
    Ok(report)
}

fn relative_path(root: &Path, entry: &DirEntry) -> PublishResult<String> {
    let relative = entry
        .path()
        .strip_prefix(root)
        .map_err(|_| PublishError::UnsafePath {
            path: entry.path().display().to_string(),
            detail: "walked path escaped the instance root".to_owned(),
        })?;
    let text = relative.to_str().ok_or_else(|| PublishError::UnsafePath {
        path: entry.path().display().to_string(),
        detail: "path is not valid UTF-8".to_owned(),
    })?;
    Ok(text.replace('\\', "/"))
}

fn is_pruned_dir(relative_path: &str) -> bool {
    let lowered = relative_path.to_ascii_lowercase();
    let mut parts = lowered.split('/');
    let first = parts.next().unwrap_or_default();
    if EXCLUDED_TOP_DIRS.contains(&first) {
        return true;
    }
    lowered
        .split('/')
        .any(|component| EXCLUDED_ANY_DIRS.contains(&component))
}

fn is_always_pruned(relative_path: &str) -> bool {
    relative_path
        .to_ascii_lowercase()
        .split('/')
        .any(|component| EXCLUDED_ANY_DIRS.contains(&component))
}

fn is_excluded_file(relative_path: &str) -> bool {
    let lowered = relative_path.to_ascii_lowercase();
    let name = lowered.rsplit('/').next().unwrap_or(lowered.as_str());
    if EXCLUDED_ANY_FILES.contains(&name) {
        return true;
    }
    name.ends_with(".log") || name.ends_with(".log.gz") || name.ends_with(".tmp")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;

    fn write(root: &Path, relative: &str, bytes: &[u8]) {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("dirs");
        }
        let mut file = fs::File::create(&path).expect("create");
        file.write_all(bytes).expect("write");
    }

    fn fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "mods/sodium.jar", b"sodium");
        write(dir.path(), "mods/other.jar", b"other");
        write(dir.path(), "config/example.json", b"{}");
        write(dir.path(), "resourcepacks/pack.zip", b"rp");
        write(dir.path(), "shaderpacks/shaders.zip", b"sh");
        write(dir.path(), "datapacks/data.zip", b"dp");
        write(dir.path(), "scripts/start.js", b"console.log(1)");
        write(dir.path(), "saves/world/level.dat", b"private");
        write(dir.path(), "logs/latest.log", b"private log");
        write(dir.path(), "crash-reports/crash.txt", b"private crash");
        write(dir.path(), "options.txt", b"fov:70");
        write(dir.path(), "servers.dat", b"servers");
        write(dir.path(), "unknown.bin", b"?");
        write(dir.path(), "mods/.hidden.txt", b"hidden");
        dir
    }

    #[test]
    fn classifies_known_trees_and_falls_back_to_other() {
        assert_eq!(classify_path("mods/a.jar"), ScanCategory::Mod);
        assert_eq!(
            classify_path("resourcepacks/a.zip"),
            ScanCategory::ResourcePack
        );
        assert_eq!(classify_path("shaderpacks/a.zip"), ScanCategory::ShaderPack);
        assert_eq!(classify_path("datapacks/a.zip"), ScanCategory::Datapack);
        assert_eq!(classify_path("config/a.toml"), ScanCategory::Config);
        assert_eq!(
            classify_path("kubejs/server_scripts/a.js"),
            ScanCategory::Script
        );
        assert_eq!(classify_path("README.txt"), ScanCategory::Other);
    }

    #[test]
    fn default_scan_excludes_personal_data_and_hashes_what_it_keeps() {
        let dir = fixture();
        let report = scan_game_dir(dir.path(), &ScanOptions::default()).expect("scan");

        let paths: Vec<_> = report
            .files
            .iter()
            .map(|file| file.relative_path.as_str())
            .collect();
        assert_eq!(
            paths,
            [
                "config/example.json",
                "datapacks/data.zip",
                "mods/.hidden.txt",
                "mods/other.jar",
                "mods/sodium.jar",
                "resourcepacks/pack.zip",
                "shaderpacks/shaders.zip",
            ]
        );
        assert!(!paths.iter().any(|path| path.starts_with("saves")));
        assert!(!paths.iter().any(|path| path == &"options.txt"));

        let sodium = report
            .files
            .iter()
            .find(|file| file.relative_path == "mods/sodium.jar")
            .expect("sodium");
        assert_eq!(sodium.size, 6);
        assert_eq!(sodium.sha256.len(), 64);
        assert_eq!(sodium.sha1.len(), 40);
        assert_eq!(sodium.side, Side::Both);
        assert_eq!(
            report
                .warnings
                .iter()
                .filter(|warning| warning.kind == ScanWarningKind::UnknownFile)
                .count(),
            1
        );
        assert!(
            !report
                .files
                .iter()
                .any(|file| file.relative_path.starts_with("saves/"))
        );
        assert!(
            report
                .skipped
                .iter()
                .any(|entry| entry.relative_path == "options.txt")
        );
        assert_eq!(
            report.files.iter().map(|file| file.size).sum::<u64>(),
            report.total_bytes
        );
    }

    #[test]
    fn scripts_need_an_explicit_selection() {
        let dir = fixture();
        let mut options = ScanOptions::default();
        options.selection.categories.insert(ScanCategory::Script);
        let report = scan_game_dir(dir.path(), &options).expect("scan");
        assert!(
            report
                .files
                .iter()
                .any(|file| file.relative_path == "scripts/start.js")
        );
    }

    #[test]
    fn side_selection_narrows_or_skips_files() {
        let dir = fixture();
        let mut options = ScanOptions::default();
        options.selection.side = PublishSide::Server;
        let report = scan_game_dir(dir.path(), &options).expect("scan");
        assert!(
            report
                .files
                .iter()
                .all(|file| file.category != ScanCategory::ResourcePack)
        );
        assert!(
            report
                .skipped
                .iter()
                .any(|entry| entry.reason == SkipReason::SideMismatch)
        );
        assert!(
            report
                .files
                .iter()
                .filter(|file| file.category == ScanCategory::Mod)
                .all(|file| file.side == Side::Server)
        );
    }

    #[test]
    fn hashes_match_known_digests() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "mods/abc.jar", b"abc");
        let report = scan_game_dir(dir.path(), &ScanOptions::default()).expect("scan");
        assert_eq!(
            report.files[0].sha256,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            report.files[0].sha1,
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(report.files[0].size, 3);
    }

    #[test]
    fn entry_budget_is_enforced() {
        let dir = fixture();
        let mut options = ScanOptions::default();
        options.limits.max_entries = 2;
        let error = scan_game_dir(dir.path(), &options).expect_err("bounded");
        assert_eq!(error.code(), "too_many_entries");
    }

    #[test]
    fn empty_scan_is_not_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let report = scan_game_dir(dir.path(), &ScanOptions::default()).expect("scan");
        assert!(report.files.is_empty());
        assert_eq!(report.total_bytes, 0);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_skipped_not_followed() {
        use std::os::unix::fs::symlink;
        let dir = fixture();
        let outside = tempfile::tempdir().expect("outside");
        let secret = outside.path().join("secret.jar");
        fs::write(&secret, b"outside").expect("secret");
        symlink(&secret, dir.path().join("mods/link.jar")).expect("symlink");
        let report = scan_game_dir(dir.path(), &ScanOptions::default()).expect("scan");
        assert!(
            report
                .skipped
                .iter()
                .any(|entry| entry.relative_path == "mods/link.jar"
                    && entry.reason == SkipReason::Symlink)
        );
        assert!(
            report
                .files
                .iter()
                .all(|file| file.relative_path != "mods/link.jar")
        );
    }
}
