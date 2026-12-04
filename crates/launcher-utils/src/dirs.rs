//! Operating-system directories for launcher data, config and cache.
//!
//! Nothing here hard-codes `%APPDATA%`, `~/.local/share` or `~/Library`. The
//! `directories` crate asks the platform (Known Folder API on Windows, XDG on
//! Linux, Standard Directories on macOS), so portable installs and roaming
//! profiles behave correctly.
//!
//! Data lives in the *local* data directory, not the roaming one: instances,
//! assets and runtimes are large and should not sync between machines.

use std::path::PathBuf;

use directories::ProjectDirs;

use crate::error::{Result, UtilsError};

/// Application name registered with the OS directory APIs.
pub const APPLICATION_NAME: &str = "ClyroLauncher";

/// Project directories for this application.
pub fn project_dirs() -> Result<ProjectDirs> {
    ProjectDirs::from("io", "Clyro", APPLICATION_NAME)
        .ok_or(UtilsError::MissingOsDir { kind: "project" })
}

/// Root for large, machine-local data (instances, objects, runtimes).
pub fn default_data_root() -> Result<PathBuf> {
    Ok(project_dirs()?.data_local_dir().to_path_buf())
}

/// Root for configuration files.
pub fn default_config_dir() -> Result<PathBuf> {
    Ok(project_dirs()?.config_dir().to_path_buf())
}

/// Root for disposable caches.
pub fn default_cache_dir() -> Result<PathBuf> {
    Ok(project_dirs()?.cache_dir().to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_dirs_are_absolute_and_named() {
        let dirs = project_dirs().unwrap();
        assert!(dirs.data_local_dir().is_absolute());
        assert!(dirs.config_dir().is_absolute());
        assert!(dirs.cache_dir().is_absolute());
        assert!(!dirs.data_local_dir().as_os_str().is_empty());
    }

    #[test]
    fn default_roots_are_usable_paths() {
        let data = default_data_root().unwrap();
        let config = default_config_dir().unwrap();
        let cache = default_cache_dir().unwrap();
        assert!(data.is_absolute());
        assert!(config.is_absolute());
        assert!(cache.is_absolute());
        // data and cache must not be the same directory
        assert_ne!(data, cache);
    }
}
