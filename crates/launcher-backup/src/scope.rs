//! What a backup captures and which files it skips.
//!
//! Scopes are compiled into two glob sets: an include set (what the scope is
//! about) and a hard exclude set (logs, caches, launcher session files, temp
//! files). Exclusion always wins, even for a custom pattern, because a user
//! asking for `game/**` still should not ship their account tokens.
//!
//! Paths are always relative to the instance root and use `/` as the separator,
//! independent of the host OS.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use launcher_db::BackupKind;
use launcher_utils::paths::{normalize_relative, validate_relative_path};
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::error::{BackupError, Result};

/// Directory names that never belong in a backup.
///
/// These are pruned during the walk, so a multi-gigabyte `logs/` tree does not
/// even get visited.
const EXCLUDED_DIR_NAMES: &[&str] = &[
    "logs",
    "crash-reports",
    "cache",
    ".cache",
    "webcache",
    "natives",
    ".mixin.out",
    "debug",
    ".git",
];

/// Hard excludes applied to every scope after the include match.
///
/// Patterns are relative to the instance root and use `/`. Both the directory
/// and its contents are listed so a file directly under the directory is
/// covered as well as anything nested.
pub const DEFAULT_EXCLUDES: &[&str] = &[
    "**/logs",
    "**/logs/**",
    "**/crash-reports",
    "**/crash-reports/**",
    "**/cache",
    "**/cache/**",
    "**/.cache",
    "**/.cache/**",
    "**/webcache/**",
    "**/natives/**",
    "**/.mixin.out/**",
    "**/debug/**",
    "**/.git/**",
    "**/session.lock",
    "**/usercache.json",
    "**/usercache.json_old",
    "**/launcher_accounts.json",
    "**/launcher_msa_credentials.json",
    "**/launcher_profiles.json",
    "**/launcher_log.txt",
    "**/.DS_Store",
    "**/Thumbs.db",
    "**/desktop.ini",
    "**/.clyro-tmp-*",
    ".clyro-tmp-*",
];

/// What an archive or restore operation is allowed to include.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackupScope {
    /// The whole instance directory, including `instance.json` and `state/`.
    #[default]
    Full,
    /// The game directory: worlds, configs, mods and user files, no launcher state.
    GameData,
    /// `game/saves/` only.
    Worlds,
    /// `game/config/`, `options.txt` and the small per-game settings files.
    Configs,
    /// `game/mods/` only.
    Mods,
    /// A caller-supplied set of instance-relative glob patterns.
    Custom(Vec<String>),
}

impl BackupScope {
    /// Human-readable label used in logs and summaries.
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::GameData => "game_data",
            Self::Worlds => "worlds",
            Self::Configs => "configs",
            Self::Mods => "mods",
            Self::Custom(_) => "custom",
        }
    }

    /// Database kind for `backup_jobs`.
    pub const fn backup_kind(&self) -> BackupKind {
        match self {
            Self::Full => BackupKind::Full,
            Self::GameData => BackupKind::GameData,
            Self::Worlds => BackupKind::Worlds,
            Self::Configs => BackupKind::Configs,
            Self::Mods => BackupKind::Mods,
            Self::Custom(_) => BackupKind::Portable,
        }
    }

    /// Include globs for this scope, relative to the instance root.
    ///
    /// `game_dir` is the manifest's relative game directory. It is validated
    /// separately by the manifest, so this function only normalizes separators.
    pub fn include_patterns(&self, game_dir: &str) -> Vec<String> {
        let game = game_dir.trim_matches('/').replace('\\', "/");
        let game = if game.is_empty() { "game" } else { &game };
        match self {
            Self::Full => vec!["**".to_owned()],
            Self::GameData => vec![format!("{game}/**")],
            Self::Worlds => vec![format!("{game}/saves/**")],
            Self::Configs => vec![
                format!("{game}/config/**"),
                format!("{game}/defaultconfigs/**"),
                format!("{game}/options.txt"),
                format!("{game}/optionsof.txt"),
                format!("{game}/optionsshaders.txt"),
                format!("{game}/servers.dat"),
                format!("{game}/servers.dat_old"),
                format!("{game}/keybindings.txt"),
            ],
            Self::Mods => vec![format!("{game}/mods/**")],
            Self::Custom(patterns) => patterns
                .iter()
                .map(|pattern| pattern.replace('\\', "/"))
                .collect(),
        }
    }
}

/// One file that survived the scope rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedFile {
    /// Instance-relative path with `/` separators.
    pub relative: String,
    /// Absolute source path.
    pub absolute: PathBuf,
    /// Size in bytes at collection time.
    pub size: u64,
}

/// Why a file was left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    /// The scope include set did not match.
    NotInScope,
    /// A hard exclude matched.
    Excluded,
    /// The entry is a symlink; the archive format never follows or stores them.
    Symlink,
    /// Anything that is not a regular file (sockets, devices, ...).
    SpecialFile,
    /// A path that is not valid UTF-8.
    NonUnicode,
}

/// A file that was deliberately left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedFile {
    /// Instance-relative path with `/` separators, when one can be rendered.
    pub path: String,
    /// Why it was skipped.
    pub reason: SkipReason,
}

/// The result of walking an instance with one scope.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScopeSelection {
    /// Files to archive, sorted by path.
    pub files: Vec<SelectedFile>,
    /// Files left out by policy, sorted by path.
    pub skipped: Vec<SkippedFile>,
    /// Total uncompressed bytes of `files`.
    pub total_bytes: u64,
}

impl ScopeSelection {
    /// Number of selected files.
    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    /// Small summary used by preflight and the UI.
    pub fn estimate(&self) -> ScopeEstimate {
        ScopeEstimate {
            files: self.files.len(),
            bytes: self.total_bytes,
            skipped: self.skipped.len(),
        }
    }
}

/// Cheap size estimate for a scope.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScopeEstimate {
    /// Number of files that would be archived.
    pub files: usize,
    /// Uncompressed bytes.
    pub bytes: u64,
    /// Number of files skipped by policy.
    pub skipped: usize,
}

/// Compiled include/exclude rules for one scope.
#[derive(Debug, Clone)]
pub struct ScopeRules {
    scope: BackupScope,
    includes: GlobSet,
    excludes: GlobSet,
}

impl ScopeRules {
    /// Compile a scope against an instance game directory.
    pub fn new(scope: &BackupScope, game_dir: &str) -> Result<Self> {
        let patterns = scope.include_patterns(game_dir);
        if patterns.is_empty() {
            return Err(BackupError::InvalidPattern {
                pattern: String::new(),
                reason: "a custom scope needs at least one pattern".to_owned(),
            });
        }
        for pattern in &patterns {
            if pattern.starts_with('/') {
                return Err(BackupError::InvalidPattern {
                    pattern: pattern.clone(),
                    reason: "patterns are instance-relative".to_owned(),
                });
            }
            if pattern.split('/').any(|component| component == "..") {
                return Err(BackupError::InvalidPattern {
                    pattern: pattern.clone(),
                    reason: "`..` is not allowed in a backup pattern".to_owned(),
                });
            }
        }

        Ok(Self {
            scope: scope.clone(),
            includes: build_set(&patterns)?,
            excludes: build_set(
                &DEFAULT_EXCLUDES
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect::<Vec<_>>(),
            )?,
        })
    }

    /// Scope these rules were compiled from.
    pub fn scope(&self) -> &BackupScope {
        &self.scope
    }

    /// True when `relative` is inside the scope and not hard-excluded.
    pub fn matches(&self, relative: &str) -> bool {
        let path = relative.trim_start_matches("./");
        self.includes.is_match(path) && !self.excludes.is_match(path)
    }

    /// True when a directory can be pruned during the walk.
    pub fn is_excluded_dir(&self, relative: &str) -> bool {
        let lowered = relative.to_ascii_lowercase();
        if lowered
            .split('/')
            .any(|component| EXCLUDED_DIR_NAMES.contains(&component))
        {
            return true;
        }
        self.excludes.is_match(relative)
    }
}

fn build_set(patterns: &[String]) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        let glob = GlobBuilder::new(pattern)
            .literal_separator(true)
            .case_insensitive(false)
            .build()
            .map_err(|error| BackupError::InvalidPattern {
                pattern: pattern.clone(),
                reason: error.to_string(),
            })?;
        builder.add(glob);
    }
    builder
        .build()
        .map_err(|error| BackupError::InvalidPattern {
            pattern: patterns.join(", "),
            reason: error.to_string(),
        })
}

/// Walk `instance_root` and collect everything the scope covers.
///
/// Symlinks are never followed and never archived. A file that disappears
/// between `read_dir` and `metadata` is reported as skipped instead of aborting
/// a backup of the rest of the instance.
pub fn select_files(instance_root: &Path, rules: &ScopeRules) -> Result<ScopeSelection> {
    let root = instance_root;
    if !root.is_dir() {
        return Err(BackupError::Io {
            path: root.to_path_buf(),
            source: io::Error::from(io::ErrorKind::NotADirectory),
        });
    }

    let mut selection = ScopeSelection::default();
    let walker = WalkDir::new(root)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| {
            if entry.path() == root {
                return true;
            }
            let relative = relative_string(root, entry.path());
            match relative {
                Some(relative) => !entry.file_type().is_dir() || !rules.is_excluded_dir(&relative),
                None => false,
            }
        });

    for entry in walker {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                let path = error
                    .path()
                    .map(|path| path.display().to_string())
                    .unwrap_or_default();
                selection.skipped.push(SkippedFile {
                    path,
                    reason: SkipReason::SpecialFile,
                });
                continue;
            }
        };
        if entry.path() == root || entry.file_type().is_dir() {
            continue;
        }

        let Some(relative) = relative_string(root, entry.path()) else {
            selection.skipped.push(SkippedFile {
                path: entry.path().display().to_string(),
                reason: SkipReason::NonUnicode,
            });
            continue;
        };

        if entry.file_type().is_symlink() {
            selection.skipped.push(SkippedFile {
                path: relative,
                reason: SkipReason::Symlink,
            });
            continue;
        }
        if !entry.file_type().is_file() {
            selection.skipped.push(SkippedFile {
                path: relative,
                reason: SkipReason::SpecialFile,
            });
            continue;
        }

        if !rules.matches(&relative) {
            let reason = if rules.is_excluded_dir(&relative) {
                SkipReason::Excluded
            } else {
                SkipReason::NotInScope
            };
            selection.skipped.push(SkippedFile {
                path: relative,
                reason,
            });
            continue;
        }

        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(_) => {
                selection.skipped.push(SkippedFile {
                    path: relative,
                    reason: SkipReason::SpecialFile,
                });
                continue;
            }
        };

        if let Err(error) = validate_relative_path(Path::new(&relative)) {
            return Err(BackupError::UnsafeEntry {
                entry: relative,
                reason: error.to_string(),
            });
        }

        selection.total_bytes = selection.total_bytes.saturating_add(metadata.len());
        selection.files.push(SelectedFile {
            relative,
            absolute: entry.path().to_path_buf(),
            size: metadata.len(),
        });
    }

    selection
        .files
        .sort_by(|left, right| left.relative.cmp(&right.relative));
    selection
        .skipped
        .sort_by(|left, right| left.path.cmp(&right.path));
    Ok(selection)
}

fn relative_string(root: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(root).ok()?;
    let text = relative.to_str()?;
    let normalized: Vec<String> = normalize_relative(Path::new(text)).ok()?;
    Some(normalized.join("/"))
}

/// Convenience wrapper for a quick preflight estimate.
pub fn estimate(
    instance_root: &Path,
    scope: &BackupScope,
    game_dir: &str,
) -> Result<ScopeEstimate> {
    let rules = ScopeRules::new(scope, game_dir)?;
    Ok(select_files(instance_root, &rules)?.estimate())
}

/// Sorted, deduplicated list of all hard-excluded names.
///
/// Handy for the UI's "this will not be included" note without exposing the
/// glob implementation.
pub fn default_excludes() -> Vec<String> {
    let mut set = BTreeSet::new();
    for pattern in DEFAULT_EXCLUDES {
        set.insert((*pattern).to_owned());
    }
    set.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        for (path, bytes) in [
            ("instance.json", b"{}".as_slice()),
            ("state/installation.json", b"{}"),
            ("game/options.txt", b"fov:0.5\n"),
            ("game/config/a.toml", b"a=1\n"),
            ("game/mods/a.jar", b"jar"),
            ("game/saves/world/level.dat", b"level"),
            ("game/saves/world/session.lock", b"lock"),
            ("game/logs/latest.log", b"log"),
            ("game/crash-reports/crash.txt", b"crash"),
            ("game/cache/c.bin", b"cache"),
            ("game/launcher_accounts.json", b"secret"),
            ("game/screenshots/shot.png", b"png"),
        ] {
            let path = root.join(path);
            fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            fs::write(path, bytes).expect("write");
        }
        dir
    }

    #[test]
    fn worlds_scope_takes_only_saves_and_drops_session_locks() {
        let dir = tree();
        let rules = ScopeRules::new(&BackupScope::Worlds, "game").expect("rules");
        let selection = select_files(dir.path(), &rules).expect("select");
        let paths: Vec<&str> = selection
            .files
            .iter()
            .map(|file| file.relative.as_str())
            .collect();
        assert_eq!(paths, vec!["game/saves/world/level.dat"]);
        assert!(selection.files.iter().all(|file| file.size > 0));
    }

    #[test]
    fn configs_scope_includes_options_and_config_but_not_mods() {
        let dir = tree();
        let rules = ScopeRules::new(&BackupScope::Configs, "game").expect("rules");
        let selection = select_files(dir.path(), &rules).expect("select");
        let paths: Vec<&str> = selection
            .files
            .iter()
            .map(|file| file.relative.as_str())
            .collect();
        assert_eq!(paths, vec!["game/config/a.toml", "game/options.txt"],);
    }

    #[test]
    fn mods_scope_is_mods_only() {
        let dir = tree();
        let rules = ScopeRules::new(&BackupScope::Mods, "game").expect("rules");
        let selection = select_files(dir.path(), &rules).expect("select");
        assert_eq!(selection.files.len(), 1);
        assert_eq!(selection.files[0].relative, "game/mods/a.jar");
    }

    #[test]
    fn full_scope_keeps_instance_state_but_drops_logs_caches_and_accounts() {
        let dir = tree();
        let rules = ScopeRules::new(&BackupScope::Full, "game").expect("rules");
        let selection = select_files(dir.path(), &rules).expect("select");
        let paths: Vec<&str> = selection
            .files
            .iter()
            .map(|file| file.relative.as_str())
            .collect();
        assert!(paths.contains(&"instance.json"));
        assert!(paths.contains(&"state/installation.json"));
        assert!(paths.contains(&"game/options.txt"));
        assert!(paths.contains(&"game/screenshots/shot.png"));
        assert!(!paths.iter().any(|path| path.contains("/logs/")));
        assert!(!paths.iter().any(|path| path.contains("/crash-reports/")));
        assert!(!paths.iter().any(|path| path.contains("/cache/")));
        assert!(!paths.contains(&"game/launcher_accounts.json"));
        assert!(!paths.contains(&"game/saves/world/session.lock"));
    }

    #[test]
    fn game_data_scope_leaves_the_launcher_manifest_out() {
        let dir = tree();
        let rules = ScopeRules::new(&BackupScope::GameData, "game").expect("rules");
        let selection = select_files(dir.path(), &rules).expect("select");
        assert!(
            !selection
                .files
                .iter()
                .any(|file| file.relative == "instance.json")
        );
        assert!(
            selection
                .files
                .iter()
                .any(|file| file.relative == "game/mods/a.jar")
        );
    }

    #[test]
    fn custom_patterns_are_instance_relative_and_excludes_still_win() {
        let dir = tree();
        let rules = ScopeRules::new(
            &BackupScope::Custom(vec!["game/config/**".to_owned(), "game/logs/**".to_owned()]),
            "game",
        )
        .expect("rules");
        let selection = select_files(dir.path(), &rules).expect("select");
        let paths: Vec<&str> = selection
            .files
            .iter()
            .map(|file| file.relative.as_str())
            .collect();
        assert_eq!(paths, vec!["game/config/a.toml"]);
    }

    #[test]
    fn estimate_reports_selected_and_skipped_counts() {
        let dir = tree();
        let estimate = estimate(dir.path(), &BackupScope::Full, "game").expect("estimate");
        assert!(estimate.files >= 4);
        assert!(estimate.bytes > 0);
        assert!(estimate.skipped > 0);
    }

    #[test]
    fn hostile_patterns_are_rejected() {
        let error = ScopeRules::new(
            &BackupScope::Custom(vec!["../outside/**".to_owned()]),
            "game",
        )
        .expect_err("must reject traversal");
        assert!(matches!(error, BackupError::InvalidPattern { .. }));
        assert!(
            ScopeRules::new(
                &BackupScope::Custom(vec!["/absolute/**".to_owned()]),
                "game"
            )
            .is_err()
        );
        assert!(ScopeRules::new(&BackupScope::Custom(Vec::new()), "game").is_err());
    }

    #[test]
    fn scope_kind_mapping_is_stable() {
        assert_eq!(BackupScope::Full.backup_kind(), BackupKind::Full);
        assert_eq!(
            BackupScope::Custom(vec!["game/**".to_owned()]).backup_kind(),
            BackupKind::Portable
        );
        assert_eq!(BackupScope::Worlds.label(), "worlds");
    }
}
