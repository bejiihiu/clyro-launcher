//! The storage manager every other component talks to.
//!
//! Components ask for an instance directory, a library file, an asset object or
//! a runtime directory; they never build an absolute path from the project
//! layout themselves. That keeps multi-root resolution, relocation and health
//! checks in one place.
//!
//! The concrete [`LocalStorage`] reads `storage.json` from the data root, keeps
//! a validated in-memory copy, mirrors the roots into the database and owns a
//! [`CasStore`] sharing the same root configuration.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use launcher_core::InstanceId;
use launcher_db::{ArtifactRecord, Database, StorageCategory};
use launcher_utils::safe_join;
use launcher_utils::{ContentHash, now_unix};

use crate::cas::{CasStore, HashLocks};
use crate::error::StorageError;
use crate::layout::{MavenCoordinate, asset_path, instance_path, library_path, runtime_path};
use crate::roots::{RootHealth, StorageConfig, StorageRoot, choose_destination};

/// Path and capacity queries shared by install, launch, backup and diagnostics.
#[async_trait]
pub trait StorageManager: Send + Sync {
    /// Directory of one instance.
    async fn instance_path(&self, id: &InstanceId) -> Result<PathBuf, StorageError>;

    /// Path of a registered artifact.
    async fn artifact_path(&self, artifact_id: &str) -> Result<PathBuf, StorageError>;

    /// Path of an asset object.
    async fn asset_path(&self, hash: &ContentHash) -> Result<PathBuf, StorageError>;

    /// Path of a maven library file.
    async fn library_path(&self, coordinate: &MavenCoordinate) -> Result<PathBuf, StorageError>;

    /// Directory of a Java runtime.
    async fn runtime_path(&self, platform: &str, java_major: u32) -> Result<PathBuf, StorageError>;

    /// Directory that currently serves a category.
    async fn category_root(&self, category: StorageCategory) -> Result<PathBuf, StorageError>;

    /// Free bytes on the root that would receive the next write.
    async fn available_space(&self, category: StorageCategory)
    -> Result<Option<u64>, StorageError>;

    /// Health snapshot for every configured root.
    async fn health_check(&self) -> Result<Vec<RootHealth>, StorageError>;
}

/// Production storage manager.
#[derive(Clone)]
pub struct LocalStorage {
    data_root: PathBuf,
    config: Arc<RwLock<StorageConfig>>,
    database: Database,
    cas: CasStore,
}

impl LocalStorage {
    /// Open storage for a data root and mirror the roots into the database.
    ///
    /// A missing `storage.json` is replaced with the default layout. Individual
    /// root directories that cannot be created are left for the health check to
    /// report; the launcher still starts and can use another root.
    pub async fn open(
        data_root: impl AsRef<Path>,
        database: Database,
    ) -> Result<Self, StorageError> {
        let data_root = data_root.as_ref().to_path_buf();
        if data_root.as_os_str().is_empty() {
            return Err(StorageError::InvalidRoot {
                root: String::new(),
                reason: "data root is empty".to_owned(),
            });
        }
        let data_root = if data_root.is_absolute() {
            data_root
        } else {
            std::path::absolute(&data_root).map_err(|error| StorageError::io(&data_root, error))?
        };
        std::fs::create_dir_all(&data_root).map_err(|error| StorageError::io(&data_root, error))?;

        let config_path = StorageConfig::path(&data_root);
        let had_config = config_path.exists();
        let config = StorageConfig::load_or_default(&data_root)?;
        if !had_config {
            config.save(&data_root)?;
        }
        ensure_root_directories(&config);

        let config = Arc::new(RwLock::new(config));
        let locks = Arc::new(HashLocks::default());
        let cas = CasStore::with_shared_config(Arc::clone(&config), database.clone(), locks);
        let storage = Self {
            data_root,
            config,
            database,
            cas,
        };
        storage.sync_roots().await?;
        Ok(storage)
    }

    /// Data root containing `storage.json`.
    pub fn data_root(&self) -> &Path {
        &self.data_root
    }

    /// Config file path.
    pub fn config_path(&self) -> PathBuf {
        StorageConfig::path(&self.data_root)
    }

    /// Database handle.
    pub fn database(&self) -> &Database {
        &self.database
    }

    /// Content-addressed store sharing this manager's roots.
    pub fn cas(&self) -> &CasStore {
        &self.cas
    }

    /// Snapshot of the configured roots.
    pub fn config(&self) -> StorageConfig {
        self.config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Every configured root.
    pub fn roots(&self) -> Vec<StorageRoot> {
        self.config().roots
    }

    /// Reload `storage.json` and mirror it into the database.
    pub async fn reload(&self) -> Result<(), StorageError> {
        let config = StorageConfig::load(&self.data_root)?;
        ensure_root_directories(&config);
        self.sync_roots_with(&config).await?;
        *self
            .config
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = config;
        Ok(())
    }

    /// Add a root, persist the config and mirror it into the database.
    pub async fn add_root(&self, root: StorageRoot) -> Result<(), StorageError> {
        let mut next = self.config();
        next.add_root(root)?;
        self.commit_config(next).await
    }

    /// Remove a root, persist the config and disable its database mirror.
    pub async fn remove_root(&self, id: &str) -> Result<StorageRoot, StorageError> {
        let mut next = self.config();
        let removed = next.remove_root(id)?;
        self.commit_config(next).await?;
        Ok(removed)
    }

    /// Enable or disable a root.
    pub async fn set_root_enabled(&self, id: &str, enabled: bool) -> Result<(), StorageError> {
        let mut next = self.config();
        next.set_root_enabled(id, enabled)?;
        self.commit_config(next).await
    }

    /// Change a root's priority.
    pub async fn set_root_priority(&self, id: &str, priority: i64) -> Result<(), StorageError> {
        let mut next = self.config();
        next.set_root_priority(id, priority)?;
        self.commit_config(next).await
    }

    async fn commit_config(&self, config: StorageConfig) -> Result<(), StorageError> {
        config.save(&self.data_root)?;
        self.sync_roots_with(&config).await?;
        ensure_root_directories(&config);
        *self
            .config
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = config;
        Ok(())
    }

    async fn sync_roots(&self) -> Result<(), StorageError> {
        let config = self.config();
        self.sync_roots_with(&config).await
    }

    async fn sync_roots_with(&self, config: &StorageConfig) -> Result<(), StorageError> {
        let repository = self.database.storage_roots();
        let existing = repository.list().await?;
        for root in &config.roots {
            repository.upsert(&root.to_record(now_unix())).await?;
        }
        for record in existing {
            if config.root_by_id(&record.id).is_none() {
                // never delete: artifacts may still point at the old root.
                repository.set_enabled(&record.id, false).await?;
            }
        }
        Ok(())
    }

    fn resolve_category_root(&self, category: StorageCategory) -> Result<PathBuf, StorageError> {
        let config = self.config();
        for root in config.ordered_roots(category) {
            let _ = std::fs::create_dir_all(&root.path);
        }
        let root = choose_destination(&config, category, None)?;
        Ok(root.path.clone())
    }

    fn resolve_artifact(&self, record: &ArtifactRecord) -> Result<PathBuf, StorageError> {
        let Some(root_id) = &record.storage_root_id else {
            let path = PathBuf::from(&record.storage_path);
            if path.is_absolute() {
                return Ok(path);
            }
            return Err(StorageError::InvalidPath {
                path: record.storage_path.clone(),
                reason: "unrooted artifact path is not absolute".to_owned(),
            });
        };

        let config = self.config();
        let root = config
            .root_by_id(root_id)
            .ok_or_else(|| StorageError::RootNotFound {
                root: root_id.clone(),
            })?;
        safe_join(&root.path, Path::new(&record.storage_path)).map_err(|error| {
            StorageError::InvalidPath {
                path: record.storage_path.clone(),
                reason: error.to_string(),
            }
        })
    }
}

#[async_trait]
impl StorageManager for LocalStorage {
    async fn instance_path(&self, id: &InstanceId) -> Result<PathBuf, StorageError> {
        let root = self.resolve_category_root(StorageCategory::Instances)?;
        instance_path(root, id)
    }

    async fn artifact_path(&self, artifact_id: &str) -> Result<PathBuf, StorageError> {
        let record = self
            .database
            .artifacts()
            .get(artifact_id)
            .await?
            .ok_or_else(|| StorageError::ArtifactNotRegistered {
                id: artifact_id.to_owned(),
            })?;
        self.resolve_artifact(&record)
    }

    async fn asset_path(&self, hash: &ContentHash) -> Result<PathBuf, StorageError> {
        if let Some(record) = self
            .database
            .artifacts()
            .get_by_hash(hash.algorithm.as_str(), &hash.hex)
            .await?
            && let Ok(path) = self.resolve_artifact(&record)
            && path.is_file()
        {
            return Ok(path);
        }
        let root = self.resolve_category_root(StorageCategory::Assets)?;
        asset_path(root, hash)
    }

    async fn library_path(&self, coordinate: &MavenCoordinate) -> Result<PathBuf, StorageError> {
        let root = self.resolve_category_root(StorageCategory::Libraries)?;
        library_path(root, coordinate)
    }

    async fn runtime_path(&self, platform: &str, java_major: u32) -> Result<PathBuf, StorageError> {
        let root = self.resolve_category_root(StorageCategory::Runtimes)?;
        runtime_path(root, platform, java_major)
    }

    async fn category_root(&self, category: StorageCategory) -> Result<PathBuf, StorageError> {
        self.resolve_category_root(category)
    }

    async fn available_space(
        &self,
        category: StorageCategory,
    ) -> Result<Option<u64>, StorageError> {
        let config = self.config();
        match choose_destination(&config, category, None) {
            Ok(root) => Ok(fs4::available_space(&root.path).ok()),
            Err(StorageError::NoRootForCategory { .. })
            | Err(StorageError::RootUnavailable { .. }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn health_check(&self) -> Result<Vec<RootHealth>, StorageError> {
        let config = self.config();
        Ok(config
            .roots
            .iter()
            .map(RootHealth::probe)
            .collect::<Vec<_>>())
    }
}

fn ensure_root_directories(config: &StorageConfig) {
    for root in &config.roots {
        if root.enabled
            && let Err(error) = std::fs::create_dir_all(&root.path)
        {
            tracing::warn!(root = %root.id, path = %root.path.display(), %error, "storage root is not usable yet");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use launcher_db::Database;
    use launcher_utils::HashAlgorithm;

    async fn storage(dir: &Path) -> LocalStorage {
        let database = Database::open_in_memory().expect("db");
        LocalStorage::open(dir.join("data"), database)
            .await
            .expect("storage")
    }

    #[tokio::test]
    async fn default_layout_serves_every_path_kind() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = storage(dir.path()).await;

        let instance = InstanceId::parse("survival").expect("id");
        let instance_path = storage.instance_path(&instance).await.expect("instance");
        assert!(instance_path.ends_with("survival"));

        let coordinate = MavenCoordinate::new("com.example", "lib", "1.2.3").expect("maven");
        let library = storage.library_path(&coordinate).await.expect("library");
        assert!(library.ends_with("com/example/lib/1.2.3/lib-1.2.3.jar"));

        let hash = ContentHash::new(
            HashAlgorithm::Sha256,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        )
        .expect("hash");
        let asset = storage.asset_path(&hash).await.expect("asset");
        assert!(asset.ends_with(
            "objects/ba/ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        ));

        let runtime = storage
            .runtime_path("windows-x64", 21)
            .await
            .expect("runtime");
        assert!(runtime.ends_with("windows-x64/java-21"));
    }

    #[tokio::test]
    async fn roots_are_mirrored_into_the_database() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = storage(dir.path()).await;

        let rows = storage
            .database()
            .storage_roots()
            .list()
            .await
            .expect("list");
        assert_eq!(rows.len(), StorageCategory::ALL.len());

        let extra = StorageRoot::new(
            "extra-objects",
            "Extra objects",
            dir.path().join("extra-objects"),
            StorageCategory::Objects,
            -1,
        )
        .expect("root");
        storage.add_root(extra).await.expect("add root");

        let row = storage
            .database()
            .storage_roots()
            .get("extra-objects")
            .await
            .expect("get")
            .expect("row");
        assert_eq!(row.priority, -1);

        let picked = storage
            .category_root(StorageCategory::Objects)
            .await
            .expect("objects");
        assert!(picked.ends_with("extra-objects"));
    }

    #[tokio::test]
    async fn disabling_a_root_falls_back_to_the_next_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = storage(dir.path()).await;
        let extra = StorageRoot::new(
            "extra-objects",
            "Extra objects",
            dir.path().join("extra-objects"),
            StorageCategory::Objects,
            -1,
        )
        .expect("root");
        storage.add_root(extra).await.expect("add root");

        assert!(
            storage
                .category_root(StorageCategory::Objects)
                .await
                .expect("objects")
                .ends_with("extra-objects")
        );

        storage
            .set_root_enabled("extra-objects", false)
            .await
            .expect("disable");
        let picked = storage
            .category_root(StorageCategory::Objects)
            .await
            .expect("objects");
        assert!(picked.ends_with("storage/objects"));
    }

    #[tokio::test]
    async fn manager_is_object_safe() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = Arc::new(storage(dir.path()).await);
        let manager: Arc<dyn StorageManager> = storage;
        assert!(
            manager
                .category_root(StorageCategory::Cache)
                .await
                .expect("cache")
                .ends_with("cache")
        );
        assert!(!manager.health_check().await.expect("health").is_empty());
        assert!(
            manager
                .available_space(StorageCategory::Cache)
                .await
                .expect("space")
                .is_some()
        );
    }

    #[tokio::test]
    async fn artifact_paths_reject_traversal_from_the_database() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = storage(dir.path()).await;
        let record = ArtifactRecord {
            id: "bad".to_owned(),
            hash_algorithm: "sha256".to_owned(),
            hash: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".to_owned(),
            size: 1,
            storage_root_id: Some("default-objects".to_owned()),
            storage_path: "../escape".to_owned(),
            verification_status: launcher_db::VerificationStatus::Verified,
            verified_at: None,
            created_at: 0,
            last_accessed_at: None,
        };
        storage
            .database()
            .artifacts()
            .insert(&record)
            .await
            .expect("insert");

        let error = storage.artifact_path("bad").await.expect_err("traversal");
        assert!(matches!(error, StorageError::InvalidPath { .. }));
    }

    #[tokio::test]
    async fn removing_a_root_disables_its_database_mirror() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = storage(dir.path()).await;
        let extra = StorageRoot::new(
            "temporary",
            "Temporary",
            dir.path().join("temporary"),
            StorageCategory::Cache,
            0,
        )
        .expect("root");
        storage.add_root(extra).await.expect("add");

        storage.remove_root("temporary").await.expect("remove");
        let row = storage
            .database()
            .storage_roots()
            .get("temporary")
            .await
            .expect("get")
            .expect("row");
        assert!(!row.enabled);
    }

    #[tokio::test]
    async fn config_and_database_survive_a_reopen() {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_root = dir.path().join("data");
        let db_path = dir.path().join("launcher.db");

        {
            let database = Database::open(&db_path).expect("db");
            let storage = LocalStorage::open(&data_root, database)
                .await
                .expect("storage");
            let extra = StorageRoot::new(
                "kept",
                "Kept",
                dir.path().join("kept"),
                StorageCategory::Backups,
                2,
            )
            .expect("root");
            storage.add_root(extra).await.expect("add");
        }

        let config = StorageConfig::load(&data_root).expect("config");
        assert!(config.root_by_id("kept").is_some());

        let database = Database::open(&db_path).expect("db");
        let storage = LocalStorage::open(&data_root, database)
            .await
            .expect("reopen");
        assert!(storage.config().root_by_id("kept").is_some());
        assert!(
            storage
                .database()
                .storage_roots()
                .get("kept")
                .await
                .expect("get")
                .is_some()
        );
    }
}
