//! Single-world archives: a custom scope that captures one save directory and a
//! staged restore that swaps the save back in without touching the rest of the
//! instance.
//!
//! The manager already knows how to write and verify archives; this module only
//! adds the "which directory is a world" and "put exactly this world back"
//! parts. Everything still goes through the same path, duplicate, symlink and
//! size gates as a full instance backup.

use std::path::{Path, PathBuf};

use globset::escape;
use launcher_utils::{normalize_relative, remove_dir_all_retry, safe_join, validate_relative_path};

use crate::archive::{BackupManifest, BackupObserver, extract_backup, read_backup_manifest};
use crate::error::{BackupError, Result};
use crate::scope::BackupScope;

/// What a staged world restore did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorldRestoreReport {
    /// Final save directory inside the instance.
    pub destination: PathBuf,
    /// Files written.
    pub files: u64,
    /// Bytes written.
    pub bytes: u64,
    /// Whether an existing save directory was moved aside.
    pub replaced: bool,
    /// Where the previous save directory went, when one was replaced.
    pub rollback: Option<PathBuf>,
}

/// Validate a world name and require it to be exactly one path component.
///
/// Minecraft world names are directory names; they may contain spaces and most
/// punctuation, but never a separator, a device name or `..`.
pub fn validate_world_name(world: &str) -> Result<()> {
    let components =
        normalize_relative(Path::new(world)).map_err(|error| BackupError::UnsafeEntry {
            entry: world.to_owned(),
            reason: error.to_string(),
        })?;
    if components.len() != 1 {
        return Err(BackupError::UnsafeEntry {
            entry: world.to_owned(),
            reason: "a world name is a single directory name".to_owned(),
        });
    }
    Ok(())
}

/// Build the custom scope that captures exactly one world directory.
///
/// The world name is glob-escaped, so a save called `[my] world` matches itself
/// instead of turning into a character class.
pub fn world_scope(game_dir: &str, world: &str) -> Result<BackupScope> {
    validate_world_name(world)?;
    Ok(BackupScope::Custom(vec![format!(
        "{}/**",
        escape(&world_prefix(game_dir, world))
    )]))
}

/// True when every payload member of the archive lives inside one world.
///
/// This is stronger than checking the scope pattern: a tampered `backup.json`
/// cannot claim to be a world backup while carrying unrelated files.
pub fn manifest_targets_world(
    manifest: &BackupManifest,
    game_dir: &str,
    world: &str,
) -> Result<bool> {
    validate_world_name(world)?;
    let prefix = format!("{}/", world_prefix(game_dir, world));
    let mut seen = false;
    for file in &manifest.files {
        if !file.path.starts_with(&prefix) {
            return Ok(false);
        }
        seen = true;
    }
    Ok(seen)
}

/// Which world a single-world archive holds, when the payload names exactly one.
pub fn world_from_manifest(manifest: &BackupManifest, game_dir: &str) -> Option<String> {
    let game = normalized_game_dir(game_dir);
    let saves_prefix = format!("{game}/saves/");
    let mut found: Option<String> = None;
    for file in &manifest.files {
        let rest = file.path.strip_prefix(&saves_prefix)?;
        let world = rest.split('/').next()?;
        if world.is_empty() || world == "." || world == ".." {
            return None;
        }
        match &found {
            Some(existing) if existing != world => return None,
            Some(_) => {}
            None => found = Some(world.to_owned()),
        }
    }
    found
}

/// Restore one world from an archive into the instance that owns it.
///
/// Steps: verify and extract into `state/`, require every member to belong to
/// the requested world, move any existing save aside, then rename the staged
/// directory into `game/saves/`. A failed rename puts the old save back.
///
/// The previous save directory is kept under `state/` as a rollback instead of
/// being deleted, so a bad restore never destroys the world it replaced.
pub fn restore_world(
    archive: &Path,
    instance_root: &Path,
    game_dir: &str,
    world: &str,
    observer: &dyn BackupObserver,
) -> Result<WorldRestoreReport> {
    validate_world_name(world)?;
    if !instance_root.is_dir() {
        return Err(BackupError::Io {
            path: instance_root.to_path_buf(),
            source: std::io::Error::from(std::io::ErrorKind::NotADirectory),
        });
    }

    let manifest = read_backup_manifest(archive)?;
    if !manifest_targets_world(&manifest, game_dir, world)? {
        return Err(BackupError::invalid_archive(format!(
            "archive `{}` is not a backup of world `{world}`",
            manifest.archive_id
        )));
    }

    let state_dir = instance_root.join("state");
    std::fs::create_dir_all(&state_dir).map_err(|error| BackupError::io(&state_dir, error))?;
    let staging = state_dir.join(launcher_utils::unique_temp_name("world-restore"));
    std::fs::create_dir_all(&staging).map_err(|error| BackupError::io(&staging, error))?;

    let result = (|| {
        let extracted = extract_backup(archive, &staging, observer)?;
        let relative_world = format!("{}/saves/{}", normalized_game_dir(game_dir), world);
        let staged_world = safe_join(&staging, &relative_world)?;
        if !staged_world.is_dir() {
            return Err(BackupError::MissingEntry {
                entry: relative_world,
            });
        }

        let saves_dir = safe_join(
            instance_root,
            format!("{}/saves", normalized_game_dir(game_dir)),
        )?;
        std::fs::create_dir_all(&saves_dir).map_err(|error| BackupError::io(&saves_dir, error))?;
        let destination = safe_join(&saves_dir, world)?;
        launcher_utils::canonicalize_within(instance_root, &destination)?;

        if destination
            .symlink_metadata()
            .is_ok_and(|meta| meta.file_type().is_symlink())
        {
            return Err(BackupError::UnsafeEntry {
                entry: destination.display().to_string(),
                reason: "the destination world is a symlink".to_owned(),
            });
        }

        let mut rollback = None;
        if destination.exists() {
            if !destination.is_dir() {
                return Err(BackupError::UnsafeEntry {
                    entry: destination.display().to_string(),
                    reason: "the destination world exists and is not a directory".to_owned(),
                });
            }
            let moved = state_dir.join(launcher_utils::unique_temp_name("world-rollback"));
            std::fs::rename(&destination, &moved)
                .map_err(|error| BackupError::io(&destination, error))?;
            rollback = Some(moved);
        }

        if let Err(error) = std::fs::rename(&staged_world, &destination) {
            if let Some(rollback) = &rollback {
                let _ = std::fs::rename(rollback, &destination);
            }
            return Err(BackupError::io(&destination, error));
        }

        Ok(WorldRestoreReport {
            destination,
            files: extracted.files,
            bytes: extracted.bytes,
            replaced: rollback.is_some(),
            rollback,
        })
    })();

    let _ = remove_dir_all_retry(&staging);
    result
}

fn normalized_game_dir(game_dir: &str) -> String {
    let game = game_dir.trim_matches('/').replace('\\', "/");
    if game.is_empty() {
        "game".to_owned()
    } else {
        game
    }
}

fn world_prefix(game_dir: &str, world: &str) -> String {
    format!("{}/saves/{}", normalized_game_dir(game_dir), world)
}

/// Re-exported for callers that only have a path string and want the same gate.
pub fn validate_world_relative(relative: &str) -> Result<()> {
    validate_relative_path(Path::new(relative)).map_err(|error| BackupError::UnsafeEntry {
        entry: relative.to_owned(),
        reason: error.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scope::ScopeRules;
    use launcher_core::{
        GameSpec, InstanceId, InstanceManifest, LoaderId, LoaderSpec, MemorySpec, RuntimeSpec,
    };

    fn manifest() -> InstanceManifest {
        InstanceManifest::new(
            InstanceId::parse("survival").expect("id"),
            "Survival".to_owned(),
            GameSpec::release("1.21.1"),
            LoaderSpec::with_version(LoaderId::Fabric, "0.16.9"),
            RuntimeSpec::managed(21),
            MemorySpec::default(),
        )
    }

    fn world_manifest(world: &str) -> BackupManifest {
        BackupManifest::new(
            "id".to_owned(),
            &manifest(),
            BackupScope::Custom(vec![format!("game/saves/{world}/**")]),
            "2024-01-01T00:00:00Z".to_owned(),
            "test".to_owned(),
            vec![crate::archive::ArchiveFile {
                path: format!("game/saves/{world}/level.dat"),
                size: 1,
                sha256: "0000000000000000000000000000000000000000000000000000000000000000"
                    .to_owned(),
            }],
        )
    }

    #[test]
    fn world_names_are_single_components() {
        for good in ["world", "My World", "[bracket]"] {
            assert!(validate_world_name(good).is_ok(), "{good}");
        }
        for bad in ["", ".", "..", "../world", "a/b", "C:\\x", "CON"] {
            assert!(validate_world_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn scope_is_glob_escaped_for_odd_world_names() {
        let scope = world_scope("game", "[my] world").expect("scope");
        let rules = ScopeRules::new(&scope, "game").expect("rules");
        assert!(rules.matches("game/saves/[my] world/level.dat"));
        assert!(!rules.matches("game/saves/x/level.dat"));
    }

    #[test]
    fn manifest_world_detection_requires_one_save() {
        let manifest = world_manifest("world");
        assert_eq!(
            world_from_manifest(&manifest, "game").as_deref(),
            Some("world")
        );
        assert!(manifest_targets_world(&manifest, "game", "world").expect("check"));
        assert!(!manifest_targets_world(&manifest, "game", "other").expect("check"));
    }
}
