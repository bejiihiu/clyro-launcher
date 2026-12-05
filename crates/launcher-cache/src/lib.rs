//! The launcher's single registry for temporary resources.
//!
//! This is a thin, typed facade over [`cachegirl`]. It does not reimplement
//! temporary-file management: `cachegirl` owns the registry, namespaces,
//! quotas, ownership modes, leases, cleanup engine and crash recovery. This
//! crate adds the launcher-specific pieces:
//!
//! - a [`CacheConfig`] with sane defaults under `<data root>/cache`;
//! - one flat namespace per subsystem ([`CachePreset`]);
//! - RAII [`TempFileGuard`]/[`TempDirGuard`] values that delete on drop;
//! - [`CacheEntryHandle`] for bounded in-memory cache entries with a TTL;
//! - [`CacheError`], which keeps the original `cachegirl` failure but adds the
//!   operation and namespace that failed;
//! - a [`CacheSnapshot`] shaped for `launcher-diagnostics` metrics.
//!
//! The facade is synchronous and never spawns a thread. The owning task calls
//! [`LauncherCache::cleanup_expired`] on [`CacheConfig::cleanup_interval`] or
//! whenever it makes sense. Startup recovery and shutdown sweep are enabled in
//! [`LauncherCache::open`] and run inside the manager.
//!
//! # Example
//!
//! ```
//! use launcher_cache::{CacheConfig, LauncherCache};
//!
//! # let root = std::env::temp_dir().join(format!("launcher-cache-doc-{}", std::process::id()));
//! let cache = LauncherCache::open(CacheConfig::for_data_root(&root))?;
//! let scratch = cache.preset(launcher_cache::CachePreset::DownloadScratch)?;
//! let file = scratch.temp_file("packet")?;
//! std::fs::write(file.path(), b"hello")?;
//! assert_eq!(std::fs::read(file.path())?, b"hello");
//! drop(file); // deletes the file
//! cache.shutdown()?;
//! # let _ = std::fs::remove_dir_all(&root);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # Safety
//!
//! `cachegirl` confines every path to the canonical root, rejects resource
//! names that traverse, refuses symlinks by default and never overwrites an
//! existing file. This crate additionally asserts that every path it returns
//! starts with the manager root, and maps a containment failure to
//! [`CacheError::Escape`].

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod config;
mod error;
mod preset;

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use cachegirl::{
    CacheEntryResource, CreateOptions, DirectoryResource, FileResource, Namespace, Ownership,
    ResourceKind, SymlinkPolicy, TempManager, TracingSink,
};

pub use cachegirl::{CleanupReport as CacheCleanupReport, RecoveryReport as CacheRecoveryReport};
pub use config::{CacheConfig, CacheQuota};
pub use error::{CacheError, CacheResult};
pub use preset::CachePreset;

/// Shared manager state. A [`LauncherCache`] and every namespace/guard it hands
/// out point at one of these.
struct Inner {
    config: CacheConfig,
    manager: TempManager,
    namespaces: Mutex<HashMap<String, Arc<Namespace>>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        // explicit shutdown is preferred; this is the last-resort release of
        // the instance lock when the last facade/guard goes away
        let _ = self.manager.shutdown();
    }
}

/// The launcher's cache facade.
///
/// Clones share one manager and one namespace table; calling
/// [`LauncherCache::shutdown`] on any clone closes the manager for all of them.
#[derive(Clone)]
pub struct LauncherCache {
    inner: Arc<Inner>,
}

impl LauncherCache {
    /// Open a cache manager at [`CacheConfig::root`].
    ///
    /// This creates the root when missing, reclaims stale instance directories
    /// from crashed runs, writes this instance's lock, and enables the
    /// shutdown sweep. Symlinks are rejected. A byte/count total quota and a
    /// default TTL are applied when configured.
    pub fn open(config: CacheConfig) -> CacheResult<Self> {
        config.validate()?;

        let mut builder = TempManager::builder()
            .root(&config.root)
            .create_if_missing(true)
            .cleanup_on_start(true)
            .cleanup_on_shutdown(true)
            .recovery_policy(cachegirl::RecoveryPolicy::OnStartup)
            .stale_instance_after(config.stale_instance_after)
            .symlink_policy(SymlinkPolicy::Reject)
            .event_sink(Arc::new(TracingSink::new()));

        if let Some(bytes) = config.total_quota.max_bytes {
            builder = builder.max_size(bytes);
        }
        if let Some(count) = config.total_quota.max_resources {
            builder = builder.max_resources(count);
        }
        if let Some(ttl) = config.default_ttl {
            builder = builder.default_ttl(ttl);
        }

        let manager = builder.build().map_err(|source| CacheError::Open {
            root: config.root.clone(),
            source,
        })?;
        tracing::info!(
            root = %manager.root().display(),
            instance = manager.instance_id(),
            "launcher cache opened"
        );

        Ok(Self {
            inner: Arc::new(Inner {
                config,
                manager,
                namespaces: Mutex::new(HashMap::new()),
            }),
        })
    }

    /// Canonical cache root.
    pub fn root(&self) -> &Path {
        self.inner.manager.root()
    }

    /// This manager's instance id (the directory name under the root).
    pub fn instance_id(&self) -> &str {
        self.inner.manager.instance_id()
    }

    /// Configuration this manager was opened with.
    pub fn config(&self) -> &CacheConfig {
        &self.inner.config
    }

    /// Report from the startup recovery pass, when one ran.
    pub fn recovery_report(&self) -> Option<CacheRecoveryReport> {
        self.inner.manager.recovery_report().cloned()
    }

    /// True after [`LauncherCache::shutdown`].
    pub fn is_closed(&self) -> bool {
        self.inner.manager.is_closed()
    }

    /// Open (or return) a namespace by name.
    ///
    /// The first open applies the quota from
    /// [`CacheConfig::namespace_quotas`] when one is configured. Later calls
    /// return the same namespace and never reset a quota the caller changed.
    pub fn namespace(&self, name: &str) -> CacheResult<CacheNamespace> {
        let cached = self
            .inner
            .namespaces
            .lock()
            .map_err(|_| CacheError::config("cache namespace table lock is poisoned"))?
            .get(name)
            .cloned();
        if let Some(namespace) = cached {
            return Ok(CacheNamespace {
                inner: Arc::clone(&self.inner),
                namespace,
            });
        }

        let namespace = self
            .inner
            .manager
            .namespace(name)
            .map_err(|source| CacheError::operation("open namespace", name, source))?;
        if let Some(quota) = self.inner.config.namespace_quotas.get(name) {
            namespace.set_quota(quota.to_namespace_quota());
        }
        self.inner
            .namespaces
            .lock()
            .map_err(|_| CacheError::config("cache namespace table lock is poisoned"))?
            .insert(name.to_owned(), Arc::clone(&namespace));

        Ok(CacheNamespace {
            inner: Arc::clone(&self.inner),
            namespace,
        })
    }

    /// Open a built-in subsystem namespace.
    pub fn preset(&self, preset: CachePreset) -> CacheResult<CacheNamespace> {
        self.namespace(preset.as_str())
    }

    /// Create a uniquely named temporary file in `namespace`.
    ///
    /// `hint` is sanitized into the file name and never becomes a path. The
    /// returned guard deletes the file on drop; a lease acquired from it keeps
    /// the file alive until the lease is released.
    pub fn temp_file(&self, namespace: &str, hint: &str) -> CacheResult<TempFileGuard> {
        self.namespace(namespace)?.temp_file(hint)
    }

    /// Create a uniquely named temporary directory in `namespace`.
    pub fn temp_dir(&self, namespace: &str, hint: &str) -> CacheResult<TempDirGuard> {
        self.namespace(namespace)?.temp_dir(hint)
    }

    /// Create a temporary file after checking a known byte size against quotas.
    ///
    /// `cachegirl` creates an empty file and only learns the real size after
    /// [`TempFileGuard::refresh_size`], so this is a best-effort pre-check, not
    /// an atomic reservation. Use it when the size is known up front (a
    /// download's `Content-Length`, an extracted archive entry) and call
    /// `refresh_size` once the bytes are written.
    pub fn temp_file_with_size(
        &self,
        namespace: &str,
        hint: &str,
        expected_bytes: u64,
    ) -> CacheResult<TempFileGuard> {
        self.namespace(namespace)?
            .temp_file_with_size(hint, expected_bytes)
    }

    /// Open a cache entry handle for `key` with a fixed TTL.
    ///
    /// The entry is inserted by [`CacheEntryHandle::put`]. `ttl` is fixed from
    /// creation; pass `None` to use [`CacheConfig::default_ttl`].
    pub fn cache_entry(
        &self,
        namespace: &str,
        key: &str,
        ttl: Option<Duration>,
    ) -> CacheResult<CacheEntryHandle> {
        self.namespace(namespace)?.cache_entry(key, ttl)
    }

    /// Run one cleanup pass over every namespace.
    ///
    /// Expired resources are reclaimed, quotas are enforced by evicting the
    /// least valuable resources, and leased resources are deferred instead of
    /// deleted.
    pub fn cleanup_expired(&self) -> CacheResult<CacheCleanupReport> {
        self.inner
            .manager
            .cleanup_expired()
            .map_err(|source| CacheError::Cleanup { source })
    }

    /// Run one cleanup pass scoped to a namespace and its descendants.
    pub fn cleanup_namespace(&self, namespace: &str) -> CacheResult<CacheCleanupReport> {
        self.namespace(namespace)?.cleanup_expired()
    }

    /// Reclaim stale instance directories from crashed runs.
    ///
    /// [`LauncherCache::open`] already runs this once with the configured
    /// policy; this method is for an explicit pass later (for example after a
    /// previous launcher process was killed).
    pub fn recover(&self) -> CacheResult<CacheRecoveryReport> {
        cachegirl::RecoveryManager::new(self.inner.manager.root())
            .with_stale_after(self.inner.config.stale_instance_after)
            .recover(
                cachegirl::RecoveryPolicy::OnStartup,
                self.inner.manager.instance_id(),
            )
            .map_err(|source| CacheError::Recovery {
                source: source.into(),
            })
    }

    /// Take a point-in-time snapshot for diagnostics and metrics.
    pub fn statistics(&self) -> CacheResult<CacheSnapshot> {
        let stats = self
            .inner
            .manager
            .stats()
            .map_err(|source| CacheError::Statistics { source })?;
        let names = self
            .inner
            .manager
            .namespaces()
            .map_err(|source| CacheError::Statistics { source })?;
        let mut per_namespace = BTreeMap::new();
        for name in names {
            let namespace = self
                .inner
                .manager
                .namespace(&name)
                .map_err(|source| CacheError::Statistics { source })?;
            let (bytes, resources) = namespace
                .usage()
                .map_err(|source| CacheError::Statistics { source })?;
            per_namespace.insert(name, NamespaceUsage { bytes, resources });
        }
        Ok(CacheSnapshot {
            instance_id: stats.instance_id,
            captured_at: stats.captured_at,
            namespaces: stats.namespaces,
            resources: stats.resources,
            bytes_tracked: stats.bytes_tracked,
            expired: stats.expired,
            pending_cleanup: stats.pending_cleanup,
            gc_runs: stats.gc_runs,
            resources_released: stats.resources_released,
            bytes_freed: stats.bytes_freed,
            active_leases: stats.active_leases,
            per_namespace,
        })
    }

    /// Shut the manager down. Idempotent: later calls return an empty report.
    ///
    /// Blocks new namespace/resource creation and runs the configured shutdown
    /// sweep. Leased resources stay in `PendingCleanup` for a later pass.
    pub fn shutdown(&self) -> CacheResult<CacheCleanupReport> {
        let report = self
            .inner
            .manager
            .shutdown()
            .map_err(|source| CacheError::Cleanup { source })?;
        tracing::info!(
            removed = report.removed,
            bytes_freed = report.bytes_freed,
            "launcher cache shut down"
        );
        Ok(report)
    }
}

/// One subsystem's view of the cache.
///
/// Cloning is cheap. Every method is scoped to this namespace; another
/// namespace can never see or release these resources.
#[derive(Clone)]
pub struct CacheNamespace {
    inner: Arc<Inner>,
    namespace: Arc<Namespace>,
}

impl CacheNamespace {
    /// Namespace name.
    pub fn name(&self) -> &str {
        self.namespace.name()
    }

    /// Create a uniquely named temporary file. See
    /// [`LauncherCache::temp_file`].
    pub fn temp_file(&self, hint: &str) -> CacheResult<TempFileGuard> {
        let name = launcher_utils::unique_temp_name(hint);
        let resource = self
            .namespace
            .create_file_with(
                &name,
                CreateOptions::new()
                    .ownership(Ownership::Owned)
                    .owner("launcher-cache")
                    .metadata("cache_role", "temp-file"),
            )
            .map_err(|source| CacheError::operation("create temp file", self.name(), source))?;
        let path = resource.path().to_path_buf();
        ensure_contained(&path, self.inner.manager.root())?;
        Ok(TempFileGuard {
            resource: Some(resource),
            namespace: self.clone(),
            path,
        })
    }

    /// Create a uniquely named temporary directory. See
    /// [`LauncherCache::temp_dir`].
    pub fn temp_dir(&self, hint: &str) -> CacheResult<TempDirGuard> {
        let name = launcher_utils::unique_temp_name(hint);
        let resource = self
            .namespace
            .create_directory_with(
                &name,
                CreateOptions::new()
                    .ownership(Ownership::Owned)
                    .owner("launcher-cache")
                    .metadata("cache_role", "temp-dir"),
            )
            .map_err(|source| CacheError::operation("create temp dir", self.name(), source))?;
        let path = resource.path().to_path_buf();
        ensure_contained(&path, self.inner.manager.root())?;
        Ok(TempDirGuard {
            resource: Some(resource),
            namespace: self.clone(),
            path,
        })
    }

    /// Create a temp file after checking `expected_bytes` against this
    /// namespace and the manager total.
    ///
    /// Best-effort: `cachegirl` tracks a file's real size only after
    /// [`TempFileGuard::refresh_size`], so concurrent writers can still
    /// overshoot between the check and the write.
    pub fn temp_file_with_size(
        &self,
        hint: &str,
        expected_bytes: u64,
    ) -> CacheResult<TempFileGuard> {
        self.ensure_bytes_available(expected_bytes)?;
        self.temp_file(hint)
    }

    /// Open a cache entry handle. See [`LauncherCache::cache_entry`].
    pub fn cache_entry(&self, key: &str, ttl: Option<Duration>) -> CacheResult<CacheEntryHandle> {
        Ok(CacheEntryHandle {
            namespace: self.clone(),
            key: key.to_owned(),
            ttl,
            resource: Arc::new(Mutex::new(None)),
        })
    }

    /// Run one cleanup pass over this namespace and its descendants.
    pub fn cleanup_expired(&self) -> CacheResult<CacheCleanupReport> {
        self.namespace
            .cleanup_expired()
            .map_err(|source| CacheError::Cleanup { source })
    }

    /// Current bytes and live resource count for this namespace only.
    pub fn usage(&self) -> CacheResult<NamespaceUsage> {
        let (bytes, resources) = self
            .namespace
            .usage()
            .map_err(|source| CacheError::operation("read usage", self.name(), source))?;
        Ok(NamespaceUsage { bytes, resources })
    }

    /// Current quota for this namespace.
    pub fn quota(&self) -> CacheQuota {
        let quota = self.namespace.quota();
        CacheQuota {
            max_bytes: quota.max_bytes,
            max_resources: quota.max_resources,
        }
    }

    /// Replace the quota for this namespace.
    pub fn set_quota(&self, quota: CacheQuota) {
        self.namespace.set_quota(quota.to_namespace_quota());
    }

    fn ensure_bytes_available(&self, expected_bytes: u64) -> CacheResult<()> {
        if expected_bytes == 0 {
            return Ok(());
        }
        let usage = self.usage()?;
        if let Some(limit) = self.quota().max_bytes {
            let requested = usage.bytes.saturating_add(expected_bytes);
            if requested > limit {
                return Err(CacheError::QuotaExceeded {
                    namespace: self.name().to_owned(),
                    limit,
                    requested,
                });
            }
        }
        let stats = self
            .inner
            .manager
            .stats()
            .map_err(|source| CacheError::Statistics { source })?;
        if let Some(limit) = self.inner.config.total_quota.max_bytes {
            let requested = stats.bytes_tracked.saturating_add(expected_bytes);
            if requested > limit {
                return Err(CacheError::QuotaExceeded {
                    namespace: self.name().to_owned(),
                    limit,
                    requested,
                });
            }
        }
        Ok(())
    }
}

/// RAII temporary file. Dropping it deletes the file.
pub struct TempFileGuard {
    resource: Option<FileResource>,
    namespace: CacheNamespace,
    path: PathBuf,
}

impl TempFileGuard {
    /// Path on disk.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Acquire a lease. The file is not deleted while the lease is held.
    pub fn lease(&self) -> CacheResult<ResourceLease> {
        let Some(resource) = self.resource.as_ref() else {
            return Err(CacheError::NotPresent {
                namespace: self.namespace.name().to_owned(),
                key: self.path.display().to_string(),
            });
        };
        let lease = resource
            .acquire()
            .map_err(|source| CacheError::Lease { source })?;
        Ok(ResourceLease { _lease: lease })
    }

    /// Current size in bytes.
    pub fn len(&self) -> CacheResult<u64> {
        let Some(resource) = self.resource.as_ref() else {
            return Ok(0);
        };
        resource.len().map_err(CacheError::from)
    }

    /// True when the file exists and is empty.
    pub fn is_empty(&self) -> CacheResult<bool> {
        Ok(self.len()? == 0)
    }

    /// Re-stat the file and update its tracked size for quota accounting.
    pub fn refresh_size(&self) -> CacheResult<u64> {
        let Some(resource) = self.resource.as_ref() else {
            return Ok(0);
        };
        self.namespace
            .namespace
            .refresh_size(resource.id())
            .map_err(|source| {
                CacheError::operation("refresh temp file size", self.namespace.name(), source)
            })
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        // Owned resource: dropping the handle asks the backend to delete it.
        // If a lease is still held, cachegirl defers deletion to cleanup.
        drop(self.resource.take());
    }
}

/// RAII temporary directory. Dropping it deletes the tree.
pub struct TempDirGuard {
    resource: Option<DirectoryResource>,
    namespace: CacheNamespace,
    path: PathBuf,
}

impl TempDirGuard {
    /// Path on disk.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Acquire a lease. The directory is not deleted while the lease is held.
    pub fn lease(&self) -> CacheResult<ResourceLease> {
        let Some(resource) = self.resource.as_ref() else {
            return Err(CacheError::NotPresent {
                namespace: self.namespace.name().to_owned(),
                key: self.path.display().to_string(),
            });
        };
        let lease = resource
            .acquire()
            .map_err(|source| CacheError::Lease { source })?;
        Ok(ResourceLease { _lease: lease })
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        drop(self.resource.take());
    }
}

/// RAII lease over a cached resource.
///
/// While this value is alive the resource is never physically deleted:
/// explicit release and cleanup passes move it to `PendingCleanup` instead.
/// Dropping the lease releases that protection; the next cleanup pass can then
/// finish the deletion.
pub struct ResourceLease {
    _lease: cachegirl::Lease,
}

/// Handle to one in-memory cache entry.
///
/// The handle is lazy: [`CacheEntryHandle::put`] inserts or replaces the entry,
/// [`CacheEntryHandle::get`] reads it, and [`CacheEntryHandle::remove`] drops
/// it. Entries use `Managed` ownership, so they survive the handle and are
/// reclaimed by TTL or cleanup.
#[derive(Clone)]
pub struct CacheEntryHandle {
    namespace: CacheNamespace,
    key: String,
    ttl: Option<Duration>,
    resource: Arc<Mutex<Option<CacheEntryResource>>>,
}

impl CacheEntryHandle {
    /// Cache key.
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Fixed TTL for this entry, if one was supplied.
    pub fn ttl(&self) -> Option<Duration> {
        self.ttl
    }

    /// Insert or replace the entry with `value`.
    pub fn put(&self, value: Vec<u8>) -> CacheResult<()> {
        // a cachegirl key is unique per namespace; replace means remove first
        self.remove()?;
        let mut options = CreateOptions::new()
            .ownership(Ownership::Managed)
            .owner("launcher-cache")
            .metadata("cache_role", "cache-entry");
        if let Some(ttl) = self.ttl {
            options = options.ttl(ttl);
        }
        let resource = self
            .namespace
            .namespace
            .create_cache_entry_with(&self.key, value, options)
            .map_err(|source| {
                CacheError::operation("put cache entry", self.namespace.name(), source)
            })?;
        *self
            .resource
            .lock()
            .map_err(|_| CacheError::config("cache entry state lock is poisoned"))? =
            Some(resource);
        Ok(())
    }

    /// Read the entry, or `None` when absent or expired.
    ///
    /// An expired entry is removed on read so the next cleanup pass does not
    /// have to see it.
    pub fn get(&self) -> CacheResult<Option<Vec<u8>>> {
        let entry = self
            .namespace
            .namespace
            .cache_get(&self.key)
            .map_err(|source| {
                CacheError::operation("get cache entry", self.namespace.name(), source)
            })?;
        let Some(entry) = entry else {
            return Ok(None);
        };
        if let Some(ttl) = self.ttl {
            let expired = entry
                .created_at
                .elapsed()
                .map(|age| age >= ttl)
                .unwrap_or(false);
            if expired {
                self.remove()?;
                return Ok(None);
            }
        }
        Ok(Some(entry.value))
    }

    /// Remove the entry. Returns `true` when a live entry was destroyed.
    ///
    /// With a held lease the removal is deferred and this returns `false`.
    pub fn remove(&self) -> CacheResult<bool> {
        let held = self
            .resource
            .lock()
            .map_err(|_| CacheError::config("cache entry state lock is poisoned"))?
            .take();
        let id = match held {
            Some(resource) => Some(resource.id().clone()),
            None => self.find_id()?,
        };
        let Some(id) = id else {
            return Ok(false);
        };
        self.namespace.namespace.release(&id).map_err(|source| {
            CacheError::operation("remove cache entry", self.namespace.name(), source)
        })
    }

    /// Acquire a lease on the entry inserted by this handle.
    pub fn lease(&self) -> CacheResult<ResourceLease> {
        let guard = self
            .resource
            .lock()
            .map_err(|_| CacheError::config("cache entry state lock is poisoned"))?;
        let Some(resource) = guard.as_ref() else {
            return Err(CacheError::NotPresent {
                namespace: self.namespace.name().to_owned(),
                key: self.key.clone(),
            });
        };
        let lease = resource
            .acquire()
            .map_err(|source| CacheError::Lease { source })?;
        Ok(ResourceLease { _lease: lease })
    }

    fn find_id(&self) -> CacheResult<Option<cachegirl::ResourceId>> {
        let resources = self.namespace.namespace.resources().map_err(|source| {
            CacheError::operation("list cache entries", self.namespace.name(), source)
        })?;
        Ok(resources
            .into_iter()
            .find(|meta| {
                meta.kind == ResourceKind::Cache
                    && meta
                        .metadata
                        .get("cache_key")
                        .is_some_and(|key| key == &self.key)
            })
            .map(|meta| meta.id))
    }
}

/// Bytes and resource count for one namespace.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NamespaceUsage {
    /// Tracked bytes.
    pub bytes: u64,
    /// Live resource count.
    pub resources: u64,
}

/// Point-in-time cache statistics for diagnostics and metrics.
#[derive(Clone, Debug)]
pub struct CacheSnapshot {
    /// Instance the snapshot describes.
    pub instance_id: String,
    /// When the snapshot was taken.
    pub captured_at: Option<SystemTime>,
    /// Live namespaces.
    pub namespaces: u64,
    /// Live registered resources.
    pub resources: u64,
    /// Tracked bytes across all resources.
    pub bytes_tracked: u64,
    /// Resources expired but not yet cleaned.
    pub expired: u64,
    /// Resources queued for pending cleanup (often lease-deferred).
    pub pending_cleanup: u64,
    /// Cleanup passes completed.
    pub gc_runs: u64,
    /// Resources released since startup.
    pub resources_released: u64,
    /// Bytes freed since startup.
    pub bytes_freed: u64,
    /// Leases currently held.
    pub active_leases: u64,
    /// Per-namespace usage, keyed by namespace name.
    pub per_namespace: BTreeMap<String, NamespaceUsage>,
}

impl fmt::Debug for CacheNamespace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CacheNamespace")
            .field("name", &self.name())
            .finish()
    }
}

impl fmt::Debug for TempFileGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TempFileGuard")
            .field("path", &self.path)
            .finish()
    }
}

impl fmt::Debug for TempDirGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TempDirGuard")
            .field("path", &self.path)
            .finish()
    }
}

impl fmt::Debug for CacheEntryHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CacheEntryHandle")
            .field("namespace", &self.namespace.name())
            .field("key", &self.key)
            .field("ttl", &self.ttl)
            .finish()
    }
}

fn ensure_contained(path: &Path, root: &Path) -> CacheResult<()> {
    if path.starts_with(root) {
        Ok(())
    } else {
        Err(CacheError::Escape {
            path: path.to_path_buf(),
            root: root.to_path_buf(),
        })
    }
}
