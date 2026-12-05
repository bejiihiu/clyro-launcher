//! The runtime facade: discovery, provisioning, verification and selection.
//!
//! One manager owns the runtimes root, the `runtimes` table and the shared
//! download manager. Every install goes through a staging directory, so the
//! database only ever sees a runtime after its bytes were verified. System
//! runtimes are registered in the database but never written to: the launcher
//! does not drop a `runtime.json` into somebody's JDK.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use launcher_cache::{CacheConfig, CacheNamespace, CachePreset, LauncherCache};
use launcher_db::{Database, RuntimeRecord, RuntimeSource, StorageCategory, VerificationStatus};
use launcher_download::DownloadManager;
use launcher_storage::{
    RUNTIME_MANIFEST_FILE, RegisteredRuntime, RuntimeManifest, RuntimeRegistry, StorageManager,
    runtime_path,
};
use launcher_utils::{now_unix, read_json};
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::adoptium::{AdoptiumClient, AdoptiumInstaller, DEFAULT_ADOPTIUM_BASE};
use crate::compat::{RuntimeRequirement, RuntimeSelection, SelectionCandidate, select};
use crate::discover::{DiscoveryConfig, DiscoveryReport, discover};
use crate::error::RuntimeError;
use crate::events::{InstallProgress, RuntimeEvent};
use crate::http::{HttpClient, HttpSettings};
use crate::java::{JavaProbe, JavaRuntime, ProcessJavaProbe, resolve_java_executable};
use crate::managed::{
    DEFAULT_MOJANG_RUNTIME_INDEX, ManagedInstallRequest, ManagedInstaller, MojangRuntimeClient,
};

/// Manager configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeManagerConfig {
    /// `all.json` URL for Mojang-managed runtimes.
    pub mojang_index_url: String,
    /// Adoptium v3 base URL.
    pub adoptium_base_url: String,
    /// HTTP limits for manifest and API calls.
    pub http: HttpSettings,
    /// Broadcast channel capacity; slow subscribers drop the oldest events.
    pub event_buffer: usize,
    /// Cache root for `runtime-staging`. `None` keeps the legacy
    /// `<runtimes>/.staging` directory, which tests and embedders can use.
    pub cache_root: Option<PathBuf>,
}

impl Default for RuntimeManagerConfig {
    fn default() -> Self {
        Self {
            mojang_index_url: DEFAULT_MOJANG_RUNTIME_INDEX.to_owned(),
            adoptium_base_url: DEFAULT_ADOPTIUM_BASE.to_owned(),
            http: HttpSettings::default(),
            event_buffer: 256,
            cache_root: None,
        }
    }
}

/// Result of checking one runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeCheck {
    /// Runtime id.
    pub runtime_id: String,
    /// Whether the runtime is still usable.
    pub healthy: bool,
    /// `bin/java[.exe]`, when it exists.
    pub java_binary: Option<PathBuf>,
    /// Human-readable summary for logs and the UI.
    pub detail: String,
}

/// One group of runtimes that share content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateGroup {
    /// Runtime id that should stay.
    pub kept: String,
    /// Redundant runtime ids.
    pub duplicates: Vec<String>,
    /// Content digest shared by the group.
    pub digest: String,
}

/// What a dedupe pass found and removed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DedupeReport {
    /// Groups with more than one runtime.
    pub groups: Vec<DuplicateGroup>,
    /// Runtime ids whose directories and rows were removed.
    pub removed: Vec<String>,
    /// Duplicates kept because an instance still references them.
    pub skipped_in_use: Vec<String>,
}

/// Facade over discovery, installers, the registry and the database.
#[derive(Clone)]
pub struct RuntimeManager {
    database: Database,
    registry: RuntimeRegistry,
    root: PathBuf,
    probe: Arc<dyn JavaProbe>,
    managed: ManagedInstaller,
    adoptium: AdoptiumInstaller,
    events: broadcast::Sender<RuntimeEvent>,
}

impl RuntimeManager {
    /// Open a manager over a storage root and database.
    pub async fn open(
        storage: Arc<dyn StorageManager>,
        database: Database,
        downloads: DownloadManager,
        config: RuntimeManagerConfig,
    ) -> Result<Self, RuntimeError> {
        Self::open_with(
            storage,
            database,
            downloads,
            Arc::new(ProcessJavaProbe),
            config,
        )
        .await
    }

    /// Open with an injected probe (tests and diagnostics).
    pub async fn open_with(
        storage: Arc<dyn StorageManager>,
        database: Database,
        downloads: DownloadManager,
        probe: Arc<dyn JavaProbe>,
        config: RuntimeManagerConfig,
    ) -> Result<Self, RuntimeError> {
        let root = storage.category_root(StorageCategory::Runtimes).await?;
        std::fs::create_dir_all(&root).map_err(|error| RuntimeError::io(&root, error))?;
        let registry = RuntimeRegistry::new(database.clone(), &root)?;
        let http = HttpClient::new(config.http)?;
        let staging = open_staging(config.cache_root.as_deref())?;
        let managed = ManagedInstaller::new(
            &root,
            registry.clone(),
            downloads.clone(),
            MojangRuntimeClient::new(http.clone(), config.mojang_index_url),
        )
        .with_staging(staging.clone());
        let adoptium = AdoptiumInstaller::new(
            &root,
            registry.clone(),
            downloads,
            AdoptiumClient::new(http, config.adoptium_base_url),
        )
        .with_staging(staging);
        let (events, _) = broadcast::channel(config.event_buffer.max(1));
        Ok(Self {
            database,
            registry,
            root,
            probe,
            managed,
            adoptium,
            events,
        })
    }

    /// Runtimes root this manager writes to.
    pub fn runtimes_root(&self) -> &Path {
        &self.root
    }

    /// Subscribe to lifecycle events.
    pub fn subscribe(&self) -> broadcast::Receiver<RuntimeEvent> {
        self.events.subscribe()
    }

    /// Discover runtimes using `JAVA_HOME`, `PATH`, OS defaults and the managed root.
    pub async fn discover(&self) -> Result<DiscoveryReport, RuntimeError> {
        let config = DiscoveryConfig::from_environment(Some(self.root.clone()));
        self.discover_with(&config).await
    }

    /// Discover runtimes with explicit inputs.
    pub async fn discover_with(
        &self,
        config: &DiscoveryConfig,
    ) -> Result<DiscoveryReport, RuntimeError> {
        let _ = self.events.send(RuntimeEvent::DiscoveryStarted);
        let probe = Arc::clone(&self.probe);
        let config = config.clone();
        let report = tokio::task::spawn_blocking(move || discover(&config, probe.as_ref()))
            .await
            .map_err(|error| RuntimeError::Join(error.to_string()))?;

        let now = now_unix();
        for runtime in &report.runtimes {
            let record = RuntimeRecord {
                id: Uuid::new_v4().to_string(),
                vendor: runtime.vendor.clone(),
                version: runtime.full_version.clone(),
                major: i64::from(runtime.major),
                arch: runtime.arch.clone(),
                os: runtime.os.clone(),
                image_type: runtime.image_type(),
                source: runtime.source,
                path: runtime.home.to_string_lossy().into_owned(),
                storage_root_id: None,
                verification_status: VerificationStatus::Verified,
                verified_at: Some(now),
                created_at: runtime.installed_at,
            };
            self.database.runtimes().upsert(&record).await?;
        }
        let _ = self.events.send(RuntimeEvent::DiscoveryFinished {
            found: report.runtimes.len(),
            warnings: report.warnings.len(),
        });
        tracing::debug!(
            found = report.runtimes.len(),
            warnings = report.warnings.len(),
            "java discovery finished"
        );
        Ok(report)
    }

    /// Every registered runtime whose java binary still exists.
    pub async fn list(&self) -> Result<Vec<JavaRuntime>, RuntimeError> {
        let records = self.database.runtimes().list().await?;
        let mut runtimes = Vec::new();
        for record in records {
            if let Some(runtime) = runtime_from_record(&record) {
                runtimes.push(runtime);
            }
        }
        Ok(runtimes)
    }

    /// Install a Mojang-managed JRE and return the registered row.
    pub async fn install_managed(
        &self,
        os: &str,
        arch: &str,
        major: u32,
        component: Option<&str>,
    ) -> Result<RegisteredRuntime, RuntimeError> {
        let mut request = ManagedInstallRequest::new(os, arch, major);
        if let Some(component) = component {
            request.component = Some(component.to_owned());
        }
        let emit = self.progress_sink();
        let result = self.managed.install(&request, Some(&emit)).await;
        match result {
            Ok(registered) => {
                tracing::info!(
                    runtime = %registered.record.id,
                    version = %registered.record.version,
                    major = registered.record.major,
                    os = %registered.record.os,
                    arch = %registered.record.arch,
                    "installed mojang java runtime"
                );
                self.announce_installed(&registered);
                Ok(registered)
            }
            Err(error) => {
                tracing::warn!(error = %error, "mojang java runtime install failed");
                self.announce_failed(&error);
                Err(error)
            }
        }
    }

    /// Install a Temurin JDK from Adoptium.
    pub async fn install_adoptium(
        &self,
        os: &str,
        arch: &str,
        feature: u32,
    ) -> Result<RegisteredRuntime, RuntimeError> {
        let emit = self.progress_sink();
        let result = self.adoptium.install(os, arch, feature, Some(&emit)).await;
        match result {
            Ok(registered) => {
                tracing::info!(
                    runtime = %registered.record.id,
                    version = %registered.record.version,
                    major = registered.record.major,
                    "installed adoptium java runtime"
                );
                self.announce_installed(&registered);
                Ok(registered)
            }
            Err(error) => {
                tracing::warn!(error = %error, "adoptium java runtime install failed");
                self.announce_failed(&error);
                Err(error)
            }
        }
    }

    /// Verify one runtime and update its database status.
    pub async fn verify(&self, runtime_id: &str) -> Result<RuntimeCheck, RuntimeError> {
        let record = self
            .database
            .runtimes()
            .get(runtime_id)
            .await?
            .ok_or_else(|| RuntimeError::RuntimeNotFound {
                id: runtime_id.to_owned(),
            })?;
        let check = if record.source == RuntimeSource::Managed {
            let verification = self.registry.verify(runtime_id).await?;
            RuntimeCheck {
                runtime_id: runtime_id.to_owned(),
                healthy: verification.is_valid(),
                java_binary: verification.java_binary,
                detail: format!(
                    "manifest present: {}, digest matches: {}, missing: {}, mismatched: {}",
                    verification.manifest_present,
                    verification.manifest_digest_matches,
                    verification.missing_files.len(),
                    verification.mismatched_files.len()
                ),
            }
        } else {
            let home = PathBuf::from(&record.path);
            let java_binary = resolve_java_executable(&home).ok();
            let healthy = java_binary.is_some();
            let status = if healthy {
                VerificationStatus::Verified
            } else {
                VerificationStatus::Missing
            };
            self.database
                .runtimes()
                .set_verification(runtime_id, status, now_unix())
                .await?;
            RuntimeCheck {
                runtime_id: runtime_id.to_owned(),
                healthy,
                java_binary,
                detail: if healthy {
                    "system runtime has bin/java".to_owned()
                } else {
                    "bin/java is missing".to_owned()
                },
            }
        };
        let _ = self.events.send(RuntimeEvent::Verified {
            id: check.runtime_id.clone(),
            healthy: check.healthy,
        });
        Ok(check)
    }

    /// Remove a managed, unreferenced runtime.
    pub async fn remove(&self, runtime_id: &str) -> Result<bool, RuntimeError> {
        let record = self
            .database
            .runtimes()
            .get(runtime_id)
            .await?
            .ok_or_else(|| RuntimeError::RuntimeNotFound {
                id: runtime_id.to_owned(),
            })?;
        let references = self
            .database
            .runtime_references()
            .count_for_runtime(runtime_id)
            .await?;
        if references > 0 {
            return Err(RuntimeError::RuntimeInUse {
                id: runtime_id.to_owned(),
                references,
            });
        }
        if record.source != RuntimeSource::Managed {
            return Err(RuntimeError::NotRemovable {
                id: runtime_id.to_owned(),
                reason: "only launcher-managed runtimes can be deleted".to_owned(),
            });
        }
        let removed = self.registry.remove(runtime_id).await?;
        if removed {
            tracing::info!(runtime = runtime_id, "removed managed java runtime");
            let _ = self.events.send(RuntimeEvent::Removed {
                id: runtime_id.to_owned(),
            });
        }
        Ok(removed)
    }

    /// Select a runtime for one game/loader requirement.
    pub async fn select_for(
        &self,
        requirement: &RuntimeRequirement,
    ) -> Result<RuntimeSelection, RuntimeError> {
        let records = self.database.runtimes().list().await?;
        let mut candidates = Vec::new();
        for record in records {
            if record.verification_status != VerificationStatus::Verified {
                continue;
            }
            if let Some(runtime) = runtime_from_record(&record) {
                candidates.push(SelectionCandidate {
                    id: record.id,
                    runtime,
                });
            }
        }
        select(requirement, &candidates)
    }

    /// Reinstall a managed runtime from its original vendor.
    pub async fn update(&self, runtime_id: &str) -> Result<RegisteredRuntime, RuntimeError> {
        let record = self
            .database
            .runtimes()
            .get(runtime_id)
            .await?
            .ok_or_else(|| RuntimeError::RuntimeNotFound {
                id: runtime_id.to_owned(),
            })?;
        if record.source != RuntimeSource::Managed {
            return Err(RuntimeError::NotRemovable {
                id: runtime_id.to_owned(),
                reason: "only launcher-managed runtimes can be updated".to_owned(),
            });
        }
        let references = self
            .database
            .runtime_references()
            .list_for_runtime(runtime_id)
            .await?;
        let major = u32::try_from(record.major).map_err(|_| RuntimeError::InvalidVersion {
            value: record.version.clone(),
        })?;
        let registered = match record.vendor.as_str() {
            "mojang" => {
                self.install_managed(&record.os, &record.arch, major, None)
                    .await?
            }
            "temurin" => {
                self.install_adoptium(&record.os, &record.arch, major)
                    .await?
            }
            other => {
                return Err(RuntimeError::UnsupportedUpdate {
                    vendor: other.to_owned(),
                });
            }
        };
        if registered.record.id != runtime_id {
            for reference in references {
                self.database
                    .runtime_references()
                    .add(
                        &registered.record.id,
                        &reference.owner_type,
                        &reference.owner_id,
                        &reference.purpose,
                    )
                    .await?;
            }
        }
        Ok(registered)
    }

    /// Find identical managed runtimes and optionally remove redundant copies.
    pub async fn dedupe(&self, dry_run: bool) -> Result<DedupeReport, RuntimeError> {
        let records = self.database.runtimes().list().await?;
        let mut keyed: BTreeMap<(String, String, String, i64), Vec<RuntimeRecord>> =
            BTreeMap::new();
        for record in records {
            if record.source != RuntimeSource::Managed {
                continue;
            }
            let manifest_path = Path::new(&record.path).join(RUNTIME_MANIFEST_FILE);
            let Ok(manifest) = read_json::<RuntimeManifest>(&manifest_path) else {
                continue;
            };
            if manifest.validate().is_err() {
                continue;
            }
            keyed
                .entry((
                    manifest.digest.hex,
                    record.arch.clone(),
                    record.os.clone(),
                    record.major,
                ))
                .or_default()
                .push(record);
        }

        let mut report = DedupeReport::default();
        for ((digest, _arch, _os, major), group) in keyed {
            if group.len() < 2 {
                continue;
            }
            let canonical = group.first().and_then(|record| {
                let major = u32::try_from(major).ok()?;
                let platform = format!("{}-{}", record.os, record.arch);
                runtime_path(&self.root, &platform, major).ok()
            });
            let mut scored: Vec<(RuntimeRecord, i64, bool)> = Vec::new();
            for record in group {
                let references = self
                    .database
                    .runtime_references()
                    .count_for_runtime(&record.id)
                    .await?;
                let is_canonical = canonical
                    .as_deref()
                    .is_some_and(|path| same_path(&record.path, path));
                scored.push((record, references, is_canonical));
            }
            scored.sort_by(|left, right| {
                right
                    .2
                    .cmp(&left.2)
                    .then_with(|| right.1.cmp(&left.1))
                    .then_with(|| left.0.created_at.cmp(&right.0.created_at))
                    .then_with(|| left.0.id.cmp(&right.0.id))
            });
            let (kept, _, _) = scored.remove(0);
            let mut duplicates = Vec::new();
            for (record, references, _) in scored {
                duplicates.push(record.id.clone());
                if dry_run {
                    continue;
                }
                if references > 0 {
                    report.skipped_in_use.push(record.id);
                    continue;
                }
                if self.registry.remove(&record.id).await? {
                    report.removed.push(record.id);
                }
            }
            report.groups.push(DuplicateGroup {
                kept: kept.id,
                duplicates,
                digest,
            });
        }
        tracing::debug!(
            groups = report.groups.len(),
            removed = report.removed.len(),
            skipped_in_use = report.skipped_in_use.len(),
            dry_run,
            "java runtime dedupe finished"
        );
        Ok(report)
    }

    fn progress_sink(&self) -> impl Fn(InstallProgress) + Send + Sync + 'static {
        let events = self.events.clone();
        move |progress| {
            let _ = events.send(RuntimeEvent::InstallProgress(progress));
        }
    }

    fn announce_installed(&self, registered: &RegisteredRuntime) {
        let _ = self.events.send(RuntimeEvent::Installed {
            id: registered.record.id.clone(),
            version: registered.record.version.clone(),
            major: u32::try_from(registered.record.major).unwrap_or(0),
        });
    }

    fn announce_failed(&self, error: &RuntimeError) {
        let _ = self.events.send(RuntimeEvent::Failed {
            message: error.to_string(),
        });
    }
}

fn open_staging(root: Option<&Path>) -> Result<Option<CacheNamespace>, RuntimeError> {
    let Some(root) = root else {
        return Ok(None);
    };
    let cache = LauncherCache::open(CacheConfig {
        root: root.to_path_buf(),
        ..CacheConfig::default()
    })?;
    Ok(Some(cache.preset(CachePreset::RuntimeStaging)?))
}

fn runtime_from_record(record: &RuntimeRecord) -> Option<JavaRuntime> {
    let home = PathBuf::from(&record.path);
    let path = resolve_java_executable(&home).ok()?;
    Some(JavaRuntime {
        path,
        home: home.clone(),
        major: u32::try_from(record.major).ok()?,
        full_version: record.version.clone(),
        vendor: record.vendor.clone(),
        arch: record.arch.clone(),
        os: record.os.clone(),
        source: record.source,
        installed_at: record.created_at,
    })
}

fn same_path(stored: &str, expected: &Path) -> bool {
    stored.to_lowercase() == expected.to_string_lossy().to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use launcher_db::RuntimeImageType;
    use launcher_storage::{LocalStorage, RuntimeRegistration};
    use std::path::PathBuf;

    use crate::compat::RuntimeStrategy;
    use crate::java::{ProbeError, ProbeOutput, host_arch, host_os};

    struct FailingProbe;

    impl JavaProbe for FailingProbe {
        fn probe(&self, executable: &Path) -> Result<ProbeOutput, ProbeError> {
            Err(ProbeError::Spawn {
                path: executable.to_path_buf(),
                message: "no probe in tests".to_owned(),
            })
        }
    }

    fn java_name() -> &'static str {
        if cfg!(windows) { "java.exe" } else { "java" }
    }

    fn fake_home(home: &Path, version: &str) -> PathBuf {
        std::fs::create_dir_all(home.join("bin")).expect("bin");
        let java = home.join("bin").join(java_name());
        std::fs::write(&java, b"fake java").expect("java");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&java).expect("meta").permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&java, permissions).expect("chmod");
        }
        std::fs::write(
            home.join("release"),
            format!("IMPLEMENTOR=\"Eclipse Adoptium\"\nJAVA_VERSION=\"{version}\"\n"),
        )
        .expect("release");
        home.to_path_buf()
    }

    async fn test_manager(data: &Path) -> (RuntimeManager, Database) {
        let database = Database::open_in_memory().expect("db");
        let storage = LocalStorage::open(data, database.clone())
            .await
            .expect("storage");
        let download_db = Database::open_in_memory().expect("download db");
        let downloads = DownloadManager::open(Default::default(), download_db)
            .await
            .expect("downloads");
        let manager = RuntimeManager::open_with(
            Arc::new(storage),
            database.clone(),
            downloads,
            Arc::new(FailingProbe),
            RuntimeManagerConfig::default(),
        )
        .await
        .expect("manager");
        (manager, database)
    }

    fn registration(major: u32, version: &str) -> RuntimeRegistration {
        RuntimeRegistration {
            vendor: "mojang".to_owned(),
            version: version.to_owned(),
            major,
            arch: "x64".to_owned(),
            os: "windows".to_owned(),
            image_type: RuntimeImageType::Jre,
            source: RuntimeSource::Managed,
            checksum: None,
            files: None,
        }
    }

    #[tokio::test]
    async fn discovery_registers_runtimes_and_selection_sees_them() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (manager, database) = test_manager(dir.path()).await;
        let root = dir.path().join("jvms");
        fake_home(&root.join("jdk-17"), "17.0.13.1+2");
        fake_home(&root.join("jdk-8"), "8u302");

        let report = manager
            .discover_with(&DiscoveryConfig::new().with_roots([root]))
            .await
            .expect("discover");
        assert_eq!(report.runtimes.len(), 2);
        assert_eq!(database.runtimes().count().await.expect("count"), 2);

        let requirement = RuntimeRequirement::new(17, host_os(), host_arch())
            .with_strategy(RuntimeStrategy::System);
        let selection = manager.select_for(&requirement).await.expect("select");
        assert_eq!(selection.runtime.major, 17);
    }

    #[tokio::test]
    async fn removal_guards_references_and_non_managed_sources() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (manager, database) = test_manager(dir.path()).await;
        let home = fake_home(
            &manager.runtimes_root().join("windows-x64").join("java-17"),
            "17.0.13.1+2",
        );
        let registry =
            RuntimeRegistry::new(database.clone(), manager.runtimes_root()).expect("registry");
        let registered = registry
            .register(registration(17, "17.0.13.1+2"))
            .await
            .expect("register");

        database
            .runtime_references()
            .add(&registered.record.id, "instance", "one", "runtime")
            .await
            .expect("reference");
        let error = manager
            .remove(&registered.record.id)
            .await
            .expect_err("in use");
        assert!(matches!(error, RuntimeError::RuntimeInUse { .. }));

        database
            .runtime_references()
            .remove(&registered.record.id, "instance", "one", "runtime")
            .await
            .expect("unreference");
        assert!(manager.remove(&registered.record.id).await.expect("remove"));
        assert!(!home.exists());

        // a system runtime is registered but the launcher must not delete it
        let system_home = fake_home(&dir.path().join("system-jvm"), "8u302");
        let now = launcher_utils::now_unix();
        database
            .runtimes()
            .insert(&RuntimeRecord {
                id: "system-one".to_owned(),
                vendor: "temurin".to_owned(),
                version: "8u302".to_owned(),
                major: 8,
                arch: "x64".to_owned(),
                os: "windows".to_owned(),
                image_type: RuntimeImageType::Jre,
                source: RuntimeSource::System,
                path: system_home.to_string_lossy().into_owned(),
                storage_root_id: None,
                verification_status: VerificationStatus::Verified,
                verified_at: Some(now),
                created_at: now,
            })
            .await
            .expect("insert system");
        let error = manager.remove("system-one").await.expect_err("system");
        assert!(matches!(error, RuntimeError::NotRemovable { .. }));
        assert!(system_home.exists());
    }

    #[tokio::test]
    async fn dedupe_keeps_the_canonical_copy_and_removes_the_rest() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (manager, database) = test_manager(dir.path()).await;
        let canonical = manager.runtimes_root().join("windows-x64").join("java-21");
        fake_home(&canonical, "21.0.13.1+2");
        let registry =
            RuntimeRegistry::new(database.clone(), manager.runtimes_root()).expect("registry");
        let registered = registry
            .register(registration(21, "21.0.13.1+2"))
            .await
            .expect("register");

        let copy = manager
            .runtimes_root()
            .join("windows-x64")
            .join("java-21-copy");
        copy_tree(&canonical, &copy);
        let now = launcher_utils::now_unix();
        database
            .runtimes()
            .insert(&RuntimeRecord {
                id: "copy-row".to_owned(),
                vendor: "mojang".to_owned(),
                version: "21.0.13.1+2-copy".to_owned(),
                major: 21,
                arch: "x64".to_owned(),
                os: "windows".to_owned(),
                image_type: RuntimeImageType::Jre,
                source: RuntimeSource::Managed,
                path: copy.to_string_lossy().into_owned(),
                storage_root_id: None,
                verification_status: VerificationStatus::Verified,
                verified_at: Some(now),
                created_at: now + 1,
            })
            .await
            .expect("insert copy");

        let dry = manager.dedupe(true).await.expect("dry run");
        assert_eq!(dry.groups.len(), 1);
        assert_eq!(dry.groups[0].kept, registered.record.id);
        assert!(dry.removed.is_empty());

        let real = manager.dedupe(false).await.expect("dedupe");
        assert_eq!(real.removed, vec!["copy-row".to_owned()]);
        assert!(!copy.exists());
        assert!(canonical.exists());
        assert_eq!(database.runtimes().count().await.expect("count"), 1);
    }

    #[tokio::test]
    async fn update_rejects_non_managed_runtimes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (manager, database) = test_manager(dir.path()).await;
        let system_home = fake_home(&dir.path().join("system-jvm"), "8u302");
        let now = launcher_utils::now_unix();
        database
            .runtimes()
            .insert(&RuntimeRecord {
                id: "system-one".to_owned(),
                vendor: "temurin".to_owned(),
                version: "8u302".to_owned(),
                major: 8,
                arch: "x64".to_owned(),
                os: "windows".to_owned(),
                image_type: RuntimeImageType::Jre,
                source: RuntimeSource::System,
                path: system_home.to_string_lossy().into_owned(),
                storage_root_id: None,
                verification_status: VerificationStatus::Verified,
                verified_at: Some(now),
                created_at: now,
            })
            .await
            .expect("insert system");
        let error = manager.update("system-one").await.expect_err("system");
        assert!(matches!(error, RuntimeError::NotRemovable { .. }));
    }

    fn copy_tree(source: &Path, destination: &Path) {
        std::fs::create_dir_all(destination).expect("copy dir");
        for entry in std::fs::read_dir(source).expect("read") {
            let entry = entry.expect("entry");
            let target = destination.join(entry.file_name());
            if entry.file_type().expect("type").is_dir() {
                copy_tree(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), target).expect("copy file");
            }
        }
    }
}
