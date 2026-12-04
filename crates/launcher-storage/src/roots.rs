//! Storage roots: the logical-to-physical mapping every path goes through.
//!
//! A root is one directory that serves exactly one [`StorageCategory`]. Several
//! roots can serve the same category; resolution walks enabled roots by
//! priority, skips unhealthy ones, and (when a size is known) skips roots that
//! cannot fit the write.
//!
//! The JSON file in the data root is the user-facing source of truth. The
//! `storage_roots` table is a queryable mirror kept in sync through the
//! launcher-db repositories, so other components can list and relocate roots
//! without parsing JSON.

use std::collections::HashSet;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};

use launcher_db::{StorageCategory, StorageRootRecord};
use launcher_utils::{
    atomic_write_json, read_json, remove_file_retry, unique_temp_name, validate_relative_path,
};
use serde::{Deserialize, Serialize};

use crate::error::StorageError;
use crate::layout::{STORAGE_CONFIG_FILE, StorageLayout};

/// Schema version written into `storage.json`.
pub const CURRENT_SCHEMA_VERSION: u32 = 1;

/// Longest root id we accept, in bytes.
pub const MAX_ROOT_ID_LEN: usize = 64;

/// Longest human-facing root name we accept, in characters.
pub const MAX_ROOT_NAME_CHARS: usize = 128;

/// A configured physical storage location.
///
/// `path` must be absolute. The root directory may not exist yet; the manager
/// creates it on open when it can, and health checks report it as unavailable
/// until it does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageRoot {
    /// Stable id used by references, relocation jobs and logs.
    pub id: String,
    /// User-visible label.
    pub name: String,
    /// Absolute directory on disk.
    pub path: PathBuf,
    /// Category this root serves.
    pub category: StorageCategory,
    /// Lower values are preferred when several enabled roots serve a category.
    pub priority: i64,
    /// Disabled roots stay configured but are skipped by resolution.
    pub enabled: bool,
}

impl StorageRoot {
    /// Build a root and validate its id, name and path.
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        path: impl Into<PathBuf>,
        category: StorageCategory,
        priority: i64,
    ) -> Result<Self, StorageError> {
        let root = Self {
            id: id.into(),
            name: name.into(),
            path: path.into(),
            category,
            priority,
            enabled: true,
        };
        root.validate()?;
        Ok(root)
    }

    /// Reject an invalid id, name or path.
    pub fn validate(&self) -> Result<(), StorageError> {
        validate_root_id(&self.id)?;
        validate_root_name(&self.name)?;
        if self.path.as_os_str().is_empty() {
            return Err(StorageError::InvalidRoot {
                root: self.id.clone(),
                reason: "path is empty".to_owned(),
            });
        }
        if !self.path.is_absolute() {
            return Err(StorageError::InvalidRoot {
                root: self.id.clone(),
                reason: format!("path `{}` is not absolute", self.path.display()),
            });
        }
        Ok(())
    }

    /// Disable or enable this root in place.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// Convert to the database mirror row.
    pub fn to_record(&self, created_at: i64) -> StorageRootRecord {
        StorageRootRecord {
            id: self.id.clone(),
            name: self.name.clone(),
            path: self.path.to_string_lossy().into_owned(),
            category: self.category,
            priority: self.priority,
            enabled: self.enabled,
            created_at,
        }
    }
}

/// The full configured root set, persisted as JSON in the data root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageConfig {
    /// Config schema version.
    pub schema_version: u32,
    /// Every configured root, enabled or not.
    pub roots: Vec<StorageRoot>,
}

impl StorageConfig {
    /// Build a validated config from roots.
    pub fn new(roots: Vec<StorageRoot>) -> Result<Self, StorageError> {
        let config = Self {
            schema_version: CURRENT_SCHEMA_VERSION,
            roots,
        };
        config.validate()?;
        Ok(config)
    }

    /// Default layout for a data root: one enabled root per category.
    pub fn default_layout(data_root: impl AsRef<Path>) -> Result<Self, StorageError> {
        let roots = StorageLayout::new(data_root.as_ref().to_path_buf())?.default_roots()?;
        Self::new(roots)
    }

    /// Path of `storage.json` under a data root.
    pub fn path(data_root: impl AsRef<Path>) -> PathBuf {
        data_root.as_ref().join(STORAGE_CONFIG_FILE)
    }

    /// Read and validate the config file.
    pub fn load(data_root: impl AsRef<Path>) -> Result<Self, StorageError> {
        let path = Self::path(data_root);
        let config: Self = read_json(&path).map_err(|error| StorageError::Config {
            path: path.clone(),
            reason: error.to_string(),
        })?;
        config.validate()?;
        Ok(config)
    }

    /// Read the config file, or build the default layout when it does not exist.
    ///
    /// A missing file is not an error: a fresh install starts with defaults.
    /// The caller is expected to save the returned config afterwards.
    pub fn load_or_default(data_root: impl AsRef<Path>) -> Result<Self, StorageError> {
        let data_root = data_root.as_ref();
        let path = Self::path(data_root);
        if !path.exists() {
            return Self::default_layout(data_root);
        }
        Self::load(data_root)
    }

    /// Write the config atomically.
    pub fn save(&self, data_root: impl AsRef<Path>) -> Result<(), StorageError> {
        self.validate()?;
        let path = Self::path(data_root);
        atomic_write_json(&path, self).map_err(|error| StorageError::Config {
            path,
            reason: error.to_string(),
        })
    }

    /// Reject duplicate ids, duplicate paths and malformed roots.
    pub fn validate(&self) -> Result<(), StorageError> {
        if self.schema_version > CURRENT_SCHEMA_VERSION {
            return Err(StorageError::Config {
                path: PathBuf::from(STORAGE_CONFIG_FILE),
                reason: format!(
                    "schema version {} is newer than the supported version {}",
                    self.schema_version, CURRENT_SCHEMA_VERSION
                ),
            });
        }
        if self.schema_version < CURRENT_SCHEMA_VERSION {
            return Err(StorageError::Config {
                path: PathBuf::from(STORAGE_CONFIG_FILE),
                reason: format!(
                    "schema version {} has no migration to {}",
                    self.schema_version, CURRENT_SCHEMA_VERSION
                ),
            });
        }

        let mut ids = HashSet::new();
        let mut paths = HashSet::new();
        for root in &self.roots {
            root.validate()?;
            if !ids.insert(root.id.clone()) {
                return Err(StorageError::InvalidRoot {
                    root: root.id.clone(),
                    reason: "duplicate root id".to_owned(),
                });
            }
            let folded = root.path.to_string_lossy().to_lowercase();
            if !paths.insert(folded) {
                return Err(StorageError::InvalidRoot {
                    root: root.id.clone(),
                    reason: "duplicate root path".to_owned(),
                });
            }
        }
        Ok(())
    }

    /// Every enabled root for a category, lowest priority first.
    pub fn ordered_roots(&self, category: StorageCategory) -> Vec<&StorageRoot> {
        let mut roots: Vec<&StorageRoot> = self
            .roots
            .iter()
            .filter(|root| root.enabled && root.category == category)
            .collect();
        roots.sort_by(|left, right| {
            left.priority
                .cmp(&right.priority)
                .then_with(|| left.name.cmp(&right.name))
                .then_with(|| left.id.cmp(&right.id))
        });
        roots
    }

    /// Look up a root by id, ignoring its enabled flag.
    pub fn root_by_id(&self, id: &str) -> Option<&StorageRoot> {
        self.roots.iter().find(|root| root.id == id)
    }

    /// Look up a mutable root by id.
    pub fn root_by_id_mut(&mut self, id: &str) -> Option<&mut StorageRoot> {
        self.roots.iter_mut().find(|root| root.id == id)
    }

    /// Add a root, rejecting duplicate ids and paths.
    pub fn add_root(&mut self, root: StorageRoot) -> Result<(), StorageError> {
        root.validate()?;
        if self.root_by_id(&root.id).is_some() {
            return Err(StorageError::InvalidRoot {
                root: root.id,
                reason: "root id is already configured".to_owned(),
            });
        }
        let folded = root.path.to_string_lossy().to_lowercase();
        if self
            .roots
            .iter()
            .any(|existing| existing.path.to_string_lossy().to_lowercase() == folded)
        {
            return Err(StorageError::InvalidRoot {
                root: root.id,
                reason: "root path is already configured".to_owned(),
            });
        }
        self.roots.push(root);
        Ok(())
    }

    /// Remove a root by id.
    pub fn remove_root(&mut self, id: &str) -> Result<StorageRoot, StorageError> {
        let index = self
            .roots
            .iter()
            .position(|root| root.id == id)
            .ok_or_else(|| StorageError::RootNotFound {
                root: id.to_owned(),
            })?;
        Ok(self.roots.remove(index))
    }

    /// Enable or disable a root.
    pub fn set_root_enabled(&mut self, id: &str, enabled: bool) -> Result<(), StorageError> {
        let root = self
            .root_by_id_mut(id)
            .ok_or_else(|| StorageError::RootNotFound {
                root: id.to_owned(),
            })?;
        root.enabled = enabled;
        Ok(())
    }

    /// Change a root's priority.
    pub fn set_root_priority(&mut self, id: &str, priority: i64) -> Result<(), StorageError> {
        let root = self
            .root_by_id_mut(id)
            .ok_or_else(|| StorageError::RootNotFound {
                root: id.to_owned(),
            })?;
        root.priority = priority;
        Ok(())
    }
}

/// Health snapshot for one root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootHealth {
    /// Root id this snapshot belongs to.
    pub root_id: String,
    /// Category the root serves.
    pub category: StorageCategory,
    /// Whether the directory currently exists.
    pub exists: bool,
    /// Whether a probe file could be created in it.
    pub writable: bool,
    /// Free bytes reported by the filesystem, when available.
    pub available_space: Option<u64>,
    /// Why the root is unusable, when it is.
    pub error: Option<String>,
}

impl RootHealth {
    /// Probe a root without creating or clearing anything.
    pub fn probe(root: &StorageRoot) -> Self {
        let exists = root.path.is_dir();
        if !exists {
            return Self {
                root_id: root.id.clone(),
                category: root.category,
                exists: false,
                writable: false,
                available_space: None,
                error: Some("root path does not exist".to_owned()),
            };
        }

        let available_space = fs4::available_space(&root.path).ok();
        let writable = probe_writable(&root.path);
        let error = if writable {
            None
        } else {
            Some("root is not writable".to_owned())
        };
        Self {
            root_id: root.id.clone(),
            category: root.category,
            exists,
            writable,
            available_space,
            error,
        }
    }

    /// True when the root is present and accepts writes.
    pub const fn is_usable(&self) -> bool {
        self.exists && self.writable
    }
}

/// Pick the destination root for a category.
///
/// Priority wins first; if the preferred root cannot fit `required`, the next
/// healthy root is tried. `None` means size does not matter for this call.
pub fn choose_destination(
    config: &StorageConfig,
    category: StorageCategory,
    required: Option<u64>,
) -> Result<&StorageRoot, StorageError> {
    choose_destination_with(config, category, required, RootHealth::probe)
}

/// Injectable version of [`choose_destination`] for tests and preflight UI.
pub fn choose_destination_with<F>(
    config: &StorageConfig,
    category: StorageCategory,
    required: Option<u64>,
    probe: F,
) -> Result<&StorageRoot, StorageError>
where
    F: Fn(&StorageRoot) -> RootHealth,
{
    let candidates = config.ordered_roots(category);
    if candidates.is_empty() {
        return Err(StorageError::NoRootForCategory {
            category: category.as_str().to_owned(),
        });
    }

    let mut saw_usable = false;
    let mut best_available = 0;
    let mut first_error: Option<(String, String)> = None;

    for root in &candidates {
        let health = probe(root);
        if !health.is_usable() {
            first_error.get_or_insert_with(|| {
                (
                    root.id.clone(),
                    health
                        .error
                        .unwrap_or_else(|| "health probe failed".to_owned()),
                )
            });
            continue;
        }
        saw_usable = true;
        let available = health.available_space.unwrap_or(u64::MAX);
        if let Some(required) = required
            && available < required
        {
            best_available = best_available.max(available);
            continue;
        }
        return Ok(*root);
    }

    if saw_usable {
        return Err(StorageError::InsufficientSpace {
            category: category.as_str().to_owned(),
            required: required.unwrap_or(0),
            available: best_available,
        });
    }

    let (root, reason) = first_error.unwrap_or_else(|| {
        (
            candidates
                .first()
                .map(|root| root.id.clone())
                .unwrap_or_default(),
            "no usable root".to_owned(),
        )
    });
    Err(StorageError::RootUnavailable { root, reason })
}

fn probe_writable(path: &Path) -> bool {
    let probe = path.join(unique_temp_name("health"));
    match OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(_) => {
            let _ = remove_file_retry(&probe);
            true
        }
        Err(_) => false,
    }
}

fn validate_root_id(id: &str) -> Result<(), StorageError> {
    if id.is_empty() {
        return Err(StorageError::InvalidRoot {
            root: String::new(),
            reason: "root id is empty".to_owned(),
        });
    }
    if id.len() > MAX_ROOT_ID_LEN {
        return Err(StorageError::InvalidRoot {
            root: id.to_owned(),
            reason: format!("root id is longer than {MAX_ROOT_ID_LEN} bytes"),
        });
    }
    if !id.is_ascii() {
        return Err(StorageError::InvalidRoot {
            root: id.to_owned(),
            reason: "root id must be ASCII".to_owned(),
        });
    }
    let mut chars = id.chars();
    let Some(first) = chars.next() else {
        return Err(StorageError::InvalidRoot {
            root: id.to_owned(),
            reason: "root id is empty".to_owned(),
        });
    };
    if !first.is_ascii_lowercase() && !first.is_ascii_digit() {
        return Err(StorageError::InvalidRoot {
            root: id.to_owned(),
            reason: "root id must start with a lowercase letter or digit".to_owned(),
        });
    }
    for character in chars {
        if !(character.is_ascii_lowercase()
            || character.is_ascii_digit()
            || matches!(character, '.' | '_' | '-'))
        {
            return Err(StorageError::InvalidRoot {
                root: id.to_owned(),
                reason: format!("root id contains `{character}`"),
            });
        }
    }
    validate_relative_path(Path::new(id)).map_err(|error| StorageError::InvalidRoot {
        root: id.to_owned(),
        reason: error.to_string(),
    })?;
    Ok(())
}

fn validate_root_name(name: &str) -> Result<(), StorageError> {
    if name.trim().is_empty() {
        return Err(StorageError::InvalidRoot {
            root: name.to_owned(),
            reason: "root name is empty".to_owned(),
        });
    }
    if name.chars().count() > MAX_ROOT_NAME_CHARS {
        return Err(StorageError::InvalidRoot {
            root: name.to_owned(),
            reason: format!("root name is longer than {MAX_ROOT_NAME_CHARS} characters"),
        });
    }
    if name.chars().any(char::is_control) {
        return Err(StorageError::InvalidRoot {
            root: name.to_owned(),
            reason: "root name contains control characters".to_owned(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(id: &str, path: PathBuf, category: StorageCategory, priority: i64) -> StorageRoot {
        StorageRoot::new(id, id, path, category, priority).expect("valid root")
    }

    #[test]
    fn ordering_uses_priority_then_name_and_skips_disabled() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = StorageConfig::new(vec![
            root("b", dir.path().join("b"), StorageCategory::Objects, 2),
            root("a", dir.path().join("a"), StorageCategory::Objects, 1),
            root("c", dir.path().join("c"), StorageCategory::Objects, 1),
        ])
        .expect("config");
        config.set_root_enabled("b", false).expect("disable");

        let ids: Vec<&str> = config
            .ordered_roots(StorageCategory::Objects)
            .into_iter()
            .map(|root| root.id.as_str())
            .collect();
        assert_eq!(ids, vec!["a", "c"]);

        config.set_root_enabled("b", true).expect("enable");
        let ids: Vec<&str> = config
            .ordered_roots(StorageCategory::Objects)
            .into_iter()
            .map(|root| root.id.as_str())
            .collect();
        assert_eq!(ids, vec!["a", "c", "b"]);
    }

    #[test]
    fn destination_prefers_priority_but_skips_a_full_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = StorageConfig::new(vec![
            root(
                "small",
                dir.path().join("small"),
                StorageCategory::Objects,
                0,
            ),
            root("big", dir.path().join("big"), StorageCategory::Objects, 1),
        ])
        .expect("config");

        let picked =
            choose_destination_with(&config, StorageCategory::Objects, Some(100), |root| {
                RootHealth {
                    root_id: root.id.clone(),
                    category: root.category,
                    exists: true,
                    writable: true,
                    available_space: Some(if root.id == "small" { 10 } else { 1_000 }),
                    error: None,
                }
            })
            .expect("destination");
        assert_eq!(picked.id, "big");

        let picked = choose_destination_with(&config, StorageCategory::Objects, Some(5), |root| {
            RootHealth {
                root_id: root.id.clone(),
                category: root.category,
                exists: true,
                writable: true,
                available_space: Some(10),
                error: None,
            }
        })
        .expect("destination");
        assert_eq!(picked.id, "small");
    }

    #[test]
    fn destination_reports_missing_and_full_categories() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = StorageConfig::new(vec![root(
            "only",
            dir.path().join("only"),
            StorageCategory::Backups,
            0,
        )])
        .expect("config");

        let error =
            choose_destination_with(&config, StorageCategory::Backups, None, |root| RootHealth {
                root_id: root.id.clone(),
                category: root.category,
                exists: false,
                writable: false,
                available_space: None,
                error: Some("gone".to_owned()),
            })
            .expect_err("must fail");
        assert!(matches!(error, StorageError::RootUnavailable { .. }));

        let error = choose_destination_with(&config, StorageCategory::Backups, Some(100), |root| {
            RootHealth {
                root_id: root.id.clone(),
                category: root.category,
                exists: true,
                writable: true,
                available_space: Some(5),
                error: None,
            }
        })
        .expect_err("must fail");
        assert!(matches!(error, StorageError::InsufficientSpace { .. }));

        let error =
            choose_destination(&config, StorageCategory::Cache, None).expect_err("no cache root");
        assert!(matches!(error, StorageError::NoRootForCategory { .. }));
    }

    #[test]
    fn config_round_trips_through_json_and_rejects_drift() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = StorageConfig::default_layout(dir.path()).expect("default");
        config.save(dir.path()).expect("save");

        let reloaded = StorageConfig::load(dir.path()).expect("load");
        assert_eq!(reloaded, config);
        assert_eq!(reloaded.roots.len(), StorageCategory::ALL.len());

        let mut newer = reloaded.clone();
        newer.schema_version = CURRENT_SCHEMA_VERSION + 1;
        assert!(newer.save(dir.path()).is_err());

        let mut duplicate = reloaded.clone();
        duplicate.roots[1].id = duplicate.roots[0].id.clone();
        assert!(duplicate.save(dir.path()).is_err());
    }

    #[test]
    fn relative_and_duplicate_paths_are_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(
            StorageRoot::new(
                "rel",
                "Relative",
                "relative/path",
                StorageCategory::Cache,
                0
            )
            .is_err()
        );
        let first = root("one", dir.path().join("same"), StorageCategory::Cache, 0);
        let second = StorageRoot::new(
            "two",
            "Two",
            dir.path().join("SAME"),
            StorageCategory::Cache,
            1,
        )
        .expect("root");
        let mut config = StorageConfig::new(vec![first]).expect("config");
        assert!(config.add_root(second).is_err());
    }

    #[test]
    fn health_probe_sees_real_directories() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = root(
            "missing",
            dir.path().join("missing"),
            StorageCategory::Cache,
            0,
        );
        let health = RootHealth::probe(&missing);
        assert!(!health.exists);
        assert!(!health.is_usable());

        let existing = root(
            "existing",
            dir.path().to_path_buf(),
            StorageCategory::Cache,
            0,
        );
        let health = RootHealth::probe(&existing);
        assert!(health.exists);
        assert!(health.writable);
        assert!(health.available_space.is_some());
        assert!(health.is_usable());
    }
}
