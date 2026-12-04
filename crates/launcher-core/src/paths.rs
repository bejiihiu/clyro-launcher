//! On-disk layout of one instance directory.
//!
//! ```text
//! instances/<id>/
//!   instance.json
//!   state/
//!     installation.json
//!     runtime.json
//!   game/
//!     mods/ config/ saves/ resourcepacks/ shaderpacks/
//!     screenshots/ logs/ crash-reports/ options.txt
//! ```
//!
//! The instance root is built with [`launcher_utils::safe_join`]; anything that
//! comes from a manifest (the game directory) goes through the same gate.

use std::path::{Path, PathBuf};

use launcher_utils::UtilsError;
use launcher_utils::fs::create_dir_all;
use launcher_utils::paths::{safe_join, validate_relative_path};

use crate::error::InstanceError;
use crate::ids::InstanceId;

/// Manifest file name.
pub const MANIFEST_FILE: &str = "instance.json";
/// State directory name.
pub const STATE_DIR: &str = "state";
/// Installation state file name.
pub const INSTALLATION_STATE_FILE: &str = "installation.json";
/// Runtime state file name.
pub const RUNTIME_STATE_FILE: &str = "runtime.json";
/// Default game directory name.
pub const GAME_DIR: &str = "game";

/// Game directories created for every instance.
pub const GAME_SUBDIRS: &[&str] = &[
    "mods",
    "config",
    "saves",
    "resourcepacks",
    "shaderpacks",
    "screenshots",
    "logs",
    "crash-reports",
];

/// Absolute paths inside one instance directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstancePaths {
    root: PathBuf,
}

impl InstancePaths {
    /// Build the layout for `id` under an instances root.
    pub fn for_instance(
        instances_root: impl AsRef<Path>,
        id: &InstanceId,
    ) -> Result<Self, InstanceError> {
        let root = safe_join(instances_root, id.as_str()).map_err(map_utils)?;
        Ok(Self { root })
    }

    /// Wrap an already-trusted instance directory (staging, restore, tests).
    pub(crate) fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Instance directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `instance.json`.
    pub fn manifest(&self) -> PathBuf {
        self.root.join(MANIFEST_FILE)
    }

    /// `state/`.
    pub fn state_dir(&self) -> PathBuf {
        self.root.join(STATE_DIR)
    }

    /// `state/installation.json`.
    pub fn installation_state(&self) -> PathBuf {
        self.state_dir().join(INSTALLATION_STATE_FILE)
    }

    /// `state/runtime.json`.
    pub fn runtime_state(&self) -> PathBuf {
        self.state_dir().join(RUNTIME_STATE_FILE)
    }

    /// Default game directory (`game/`).
    pub fn game_dir(&self) -> PathBuf {
        self.root.join(GAME_DIR)
    }

    /// Resolve a manifest game directory relative to the instance root.
    pub fn game_dir_for(&self, relative: &str) -> Result<PathBuf, InstanceError> {
        if validate_relative_path(Path::new(relative)).is_err() {
            return Err(InstanceError::UnsafePath {
                path: relative.to_owned(),
                reason: "game directory must be a safe relative path".to_owned(),
            });
        }
        safe_join(&self.root, relative).map_err(|error| InstanceError::UnsafePath {
            path: relative.to_owned(),
            reason: error.to_string(),
        })
    }

    /// `game/mods/`.
    pub fn mods_dir(&self) -> PathBuf {
        self.game_dir().join("mods")
    }

    /// `game/config/`.
    pub fn config_dir(&self) -> PathBuf {
        self.game_dir().join("config")
    }

    /// `game/saves/`.
    pub fn saves_dir(&self) -> PathBuf {
        self.game_dir().join("saves")
    }

    /// `game/resourcepacks/`.
    pub fn resourcepacks_dir(&self) -> PathBuf {
        self.game_dir().join("resourcepacks")
    }

    /// `game/shaderpacks/`.
    pub fn shaderpacks_dir(&self) -> PathBuf {
        self.game_dir().join("shaderpacks")
    }

    /// `game/screenshots/`.
    pub fn screenshots_dir(&self) -> PathBuf {
        self.game_dir().join("screenshots")
    }

    /// `game/logs/`.
    pub fn logs_dir(&self) -> PathBuf {
        self.game_dir().join("logs")
    }

    /// `game/crash-reports/`.
    pub fn crash_reports_dir(&self) -> PathBuf {
        self.game_dir().join("crash-reports")
    }

    /// `game/options.txt`.
    pub fn options_file(&self) -> PathBuf {
        self.game_dir().join("options.txt")
    }

    /// Create `state/`.
    pub fn ensure_state_dir(&self) -> Result<(), InstanceError> {
        create_dir_all(self.state_dir()).map_err(map_utils)
    }

    /// Create the game directory, the standard subdirectories and an empty
    /// `options.txt` when it is missing.
    pub fn ensure_game_layout(&self, game_directory: &str) -> Result<PathBuf, InstanceError> {
        let game_dir = self.game_dir_for(game_directory)?;
        create_dir_all(&game_dir).map_err(map_utils)?;
        for subdir in GAME_SUBDIRS {
            let path = game_dir.join(subdir);
            create_dir_all(&path).map_err(map_utils)?;
        }

        let options = game_dir.join("options.txt");
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&options)
        {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(source) => {
                return Err(InstanceError::Io {
                    path: options,
                    source,
                });
            }
        }

        Ok(game_dir)
    }
}

fn map_utils(error: UtilsError) -> InstanceError {
    match error {
        UtilsError::Path { path, reason } => InstanceError::UnsafePath {
            path,
            reason: reason.to_string(),
        },
        other => InstanceError::Utils(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_is_built_under_the_instance_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        let id = InstanceId::parse("survival").expect("id");
        let paths = InstancePaths::for_instance(dir.path(), &id).expect("paths");

        assert_eq!(paths.root(), dir.path().join("survival"));
        assert_eq!(paths.manifest(), paths.root().join("instance.json"));
        assert_eq!(
            paths.installation_state(),
            paths.root().join("state/installation.json")
        );
        assert_eq!(paths.mods_dir(), paths.root().join("game/mods"));
    }

    #[test]
    fn game_layout_creates_the_documented_directories() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = InstancePaths::at(dir.path().join("one"));
        let game = paths.ensure_game_layout("game").expect("layout");

        assert!(game.is_dir());
        for subdir in GAME_SUBDIRS {
            assert!(game.join(subdir).is_dir(), "{subdir} missing");
        }
        assert!(paths.options_file().is_file());

        // idempotent, options is not truncated
        std::fs::write(paths.options_file(), b"fov:0.5\n").expect("write options");
        paths.ensure_game_layout("game").expect("second pass");
        assert_eq!(
            std::fs::read_to_string(paths.options_file()).expect("read"),
            "fov:0.5\n"
        );
    }

    #[test]
    fn game_directory_traversal_is_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = InstancePaths::at(dir.path().join("one"));
        for value in ["../outside", "a/../../b", "C:\\Windows", "/etc"] {
            assert!(
                paths.game_dir_for(value).is_err(),
                "expected `{value}` to be rejected"
            );
        }
        assert!(
            paths
                .game_dir_for("a/b")
                .expect("nested path is fine")
                .starts_with(paths.root())
        );
    }
}
