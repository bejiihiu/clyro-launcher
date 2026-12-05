//! End-to-end tests for the launcher cache facade.

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use launcher_cache::{CacheConfig, CacheError, CachePreset, CacheQuota, LauncherCache};
use tempfile::TempDir;

/// A pid no real launcher can have; recovery must treat its lock as stale.
const DEAD_PID: u32 = 0x7FFF_FFFE;

fn open(data: &TempDir) -> LauncherCache {
    let mut config = CacheConfig::for_data_root(data.path());
    config.total_quota = CacheQuota::limited(64 * 1024 * 1024, 10_000);
    config.default_ttl = Some(Duration::from_secs(60 * 60));
    config.cleanup_interval = Some(Duration::from_secs(60));
    LauncherCache::open(config).expect("cache opens")
}

fn plant_stale_instance(root: &std::path::Path, name: &str) -> std::path::PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).expect("stale dir");
    let lock = format!(
        "# cachegirl instance lock — do not edit\nversion=2\npid={DEAD_PID}\ncreated=1763100000\ninstance={name}\n"
    );
    std::fs::write(dir.join(".cachegirl.lock"), lock).expect("lock");
    std::fs::write(dir.join("data.bin"), vec![b'x'; 512]).expect("data");
    dir
}

#[test]
fn temp_files_and_dirs_are_created_read_and_removed() {
    let data = TempDir::new().unwrap();
    let cache = open(&data);

    let file = cache.temp_file("download-scratch", "chunk.bin").unwrap();
    assert!(file.path().starts_with(cache.root()));
    assert!(file.path().is_file());
    std::fs::write(file.path(), b"hello").unwrap();
    assert_eq!(std::fs::read(file.path()).unwrap(), b"hello");
    assert_eq!(file.len().unwrap(), 5);
    assert!(!file.is_empty().unwrap());
    let file_path = file.path().to_path_buf();

    let dir = cache.temp_dir("install-staging", "extract").unwrap();
    assert!(dir.path().starts_with(cache.root()));
    assert!(dir.path().is_dir());
    std::fs::write(dir.path().join("inner.txt"), b"1").unwrap();
    let dir_path = dir.path().to_path_buf();

    drop(file);
    drop(dir);
    assert!(!file_path.exists(), "dropping the guard deletes the file");
    assert!(!dir_path.exists(), "dropping the guard deletes the tree");
    cache.shutdown().unwrap();
}

#[test]
fn hint_cannot_escape_the_cache_root() {
    let data = TempDir::new().unwrap();
    let cache = open(&data);

    let file = cache.temp_file("download-scratch", "../../evil").unwrap();
    assert!(file.path().starts_with(cache.root()));
    let name = file
        .path()
        .file_name()
        .expect("file name")
        .to_string_lossy();
    assert!(!name.contains('/') && !name.contains('\\'));
    assert!(!name.starts_with(".."));

    for bad in ["../escape", "..\\escape", "/absolute", "a//b", "CON"] {
        assert!(
            cache.namespace(bad).is_err(),
            "namespace `{bad}` must be rejected"
        );
    }
    cache.shutdown().unwrap();
}

#[cfg(unix)]
#[test]
fn symlinked_namespace_directory_is_rejected() {
    use std::os::unix::fs::symlink;

    let data = TempDir::new().unwrap();
    let cache = open(&data);
    cache.namespace("symlink-root").unwrap();

    let namespace_dir = cache.root().join(cache.instance_id()).join("symlink-root");
    std::fs::remove_dir_all(&namespace_dir).unwrap();

    let outside = data.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    symlink(&outside, &namespace_dir).unwrap();

    let error = cache.temp_file("symlink-root", "escape").unwrap_err();
    assert!(matches!(
        error,
        CacheError::Resource { .. } | CacheError::Escape { .. }
    ));
    assert!(
        !outside.read_dir().unwrap().any(|entry| entry.is_ok()),
        "nothing may be written through the symlink"
    );
    cache.shutdown().unwrap();
}

#[test]
fn lease_defers_cleanup_until_released() {
    let data = TempDir::new().unwrap();
    let cache = open(&data);

    let entry = cache
        .cache_entry("lease-test", "key", Some(Duration::ZERO))
        .unwrap();
    entry.put(vec![7, 8, 9]).unwrap();
    let lease = entry.lease().unwrap();

    let report = cache.cleanup_expired().unwrap();
    assert_eq!(report.removed, 0);
    assert!(report.deferred >= 1, "{report}");
    assert!(cache.statistics().unwrap().resources >= 1);

    drop(lease);
    let report = cache.cleanup_expired().unwrap();
    assert!(report.removed >= 1, "{report}");
    assert_eq!(entry.get().unwrap(), None);

    cache.shutdown().unwrap();
}

#[test]
fn expired_entries_are_reclaimed() {
    let data = TempDir::new().unwrap();
    let cache = open(&data);

    let entry = cache
        .cache_entry("ttl-test", "key", Some(Duration::ZERO))
        .unwrap();
    entry.put(vec![1, 2, 3]).unwrap();

    let report = cache.cleanup_expired().unwrap();
    assert_eq!(report.removed, 1, "{report}");
    assert!(report.bytes_freed >= 3, "{report}");
    assert_eq!(entry.get().unwrap(), None);

    cache.shutdown().unwrap();
}

#[test]
fn namespace_byte_quota_rejects_an_oversized_entry() {
    let data = TempDir::new().unwrap();
    let cache = open(&data);

    let namespace = cache.namespace("quota-bytes").unwrap();
    namespace.set_quota(CacheQuota::bytes(32));
    let entry = namespace.cache_entry("too-big", None).unwrap();
    let error = entry.put(vec![0u8; 64]).unwrap_err();
    assert!(matches!(error, CacheError::Quota { .. }), "{error:?}");
    assert_eq!(namespace.usage().unwrap().bytes, 0);

    cache.shutdown().unwrap();
}

#[test]
fn sized_temp_file_rejects_a_known_oversized_allocation() {
    let data = TempDir::new().unwrap();
    let cache = open(&data);

    let namespace = cache.namespace("quota-file-bytes").unwrap();
    namespace.set_quota(CacheQuota::bytes(32));
    let error = namespace.temp_file_with_size("archive", 64).unwrap_err();
    assert!(
        matches!(error, CacheError::QuotaExceeded { .. }),
        "{error:?}"
    );

    let file = namespace.temp_file_with_size("archive", 16).unwrap();
    assert!(file.path().is_file());
    drop(file);

    cache.shutdown().unwrap();
}

#[test]
fn namespace_count_quota_rejects_extra_temp_files() {
    let data = TempDir::new().unwrap();
    let cache = open(&data);

    let namespace = cache.namespace("quota-count").unwrap();
    namespace.set_quota(CacheQuota::resources(1));
    let first = namespace.temp_file("one").unwrap();
    let error = namespace.temp_file("two").unwrap_err();
    assert!(matches!(error, CacheError::Quota { .. }), "{error:?}");

    // dropping the owner frees the slot synchronously
    drop(first);
    let third = namespace.temp_file("three").unwrap();
    drop(third);

    cache.shutdown().unwrap();
}

#[test]
fn namespaces_are_isolated() {
    let data = TempDir::new().unwrap();
    let cache = open(&data);

    let a = cache.namespace("iso-a").unwrap();
    let b = cache.namespace("iso-b").unwrap();
    let entry_a = a.cache_entry("same", None).unwrap();
    let entry_b = b.cache_entry("same", None).unwrap();
    entry_a.put(b"a-only".to_vec()).unwrap();

    assert_eq!(entry_b.get().unwrap(), None);
    let report = b.cleanup_expired().unwrap();
    assert_eq!(report.removed, 0);
    assert_eq!(entry_a.get().unwrap(), Some(b"a-only".to_vec()));

    cache.shutdown().unwrap();
}

#[test]
fn startup_recovery_reclaims_a_stale_instance() {
    let data = TempDir::new().unwrap();
    let root = data.path().join("cache");
    std::fs::create_dir_all(&root).unwrap();
    let stale = plant_stale_instance(&root, "instance-crashed");

    let cache = LauncherCache::open(CacheConfig::for_data_root(data.path())).unwrap();
    let report = cache.recovery_report().expect("startup recovery ran");
    assert_eq!(report.removed, 1, "{report}");
    assert!(report.bytes_freed >= 512, "{report}");
    assert!(!stale.exists());
    assert!(cache.root().join(cache.instance_id()).exists());

    cache.shutdown().unwrap();
}

#[test]
fn explicit_recovery_runs_after_open() {
    let data = TempDir::new().unwrap();
    let cache = open(&data);
    let stale = plant_stale_instance(cache.root(), "instance-late-crash");

    let report = cache.recover().unwrap();
    assert_eq!(report.removed, 1, "{report}");
    assert!(!stale.exists());

    cache.shutdown().unwrap();
}

#[test]
fn statistics_snapshot_tracks_bytes_resources_and_namespaces() {
    let data = TempDir::new().unwrap();
    let cache = open(&data);

    let file = cache.temp_file("stats", "payload").unwrap();
    std::fs::write(file.path(), vec![b'x'; 100]).unwrap();
    file.refresh_size().unwrap();

    let entry = cache.cache_entry("stats-cache", "blob", None).unwrap();
    entry.put(vec![0u8; 50]).unwrap();

    let snapshot = cache.statistics().unwrap();
    assert!(snapshot.resources >= 2, "{snapshot:?}");
    assert!(snapshot.bytes_tracked >= 150, "{snapshot:?}");
    assert!(snapshot.namespaces >= 2, "{snapshot:?}");
    assert_eq!(snapshot.per_namespace["stats"].bytes, 100);
    assert_eq!(snapshot.per_namespace["stats-cache"].bytes, 50);

    drop(file);
    let after = cache.statistics().unwrap();
    assert!(after.bytes_tracked < snapshot.bytes_tracked);
    assert_eq!(after.per_namespace["stats"].bytes, 0);

    cache.shutdown().unwrap();
}

#[test]
fn concurrent_access_is_safe() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<LauncherCache>();

    let data = TempDir::new().unwrap();
    let cache = Arc::new(open(&data));

    let mut handles = Vec::new();
    for worker in 0..4 {
        let cache = Arc::clone(&cache);
        handles.push(thread::spawn(move || {
            for index in 0..10 {
                let file = cache
                    .temp_file("concurrent", &format!("worker-{worker}-{index}"))
                    .unwrap();
                std::fs::write(file.path(), b"payload").unwrap();
                drop(file);

                let entry = cache
                    .cache_entry("concurrent", &format!("key-{worker}-{index}"), None)
                    .unwrap();
                entry.put(vec![worker as u8, index as u8]).unwrap();
            }
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }

    let snapshot = cache.statistics().unwrap();
    assert!(snapshot.resources >= 40, "{snapshot:?}");
    assert!(snapshot.bytes_tracked >= 40 * 2, "{snapshot:?}");

    cache.shutdown().unwrap();
}

#[test]
fn shutdown_is_idempotent_and_blocks_new_work() {
    let data = TempDir::new().unwrap();
    let cache = open(&data);

    cache.shutdown().unwrap();
    let second = cache.shutdown().unwrap();
    assert_eq!(second.removed, 0);
    assert_eq!(second.scanned, 0);
    assert!(cache.is_closed());

    let error = cache.namespace("after-shutdown").unwrap_err();
    assert!(matches!(error, CacheError::Closed), "{error:?}");
    let error = cache.temp_file("after-shutdown", "x").unwrap_err();
    assert!(matches!(error, CacheError::Closed), "{error:?}");
}

#[test]
fn cache_entry_ttl_is_checked_on_read() {
    let data = TempDir::new().unwrap();
    let cache = open(&data);

    let entry = cache
        .cache_entry("ttl-read", "key", Some(Duration::ZERO))
        .unwrap();
    entry.put(vec![1, 2, 3]).unwrap();
    assert_eq!(entry.get().unwrap(), None);
    assert_eq!(cache.statistics().unwrap().resources, 0);

    cache.shutdown().unwrap();
}

#[test]
fn cache_entry_put_replaces_the_value() {
    let data = TempDir::new().unwrap();
    let cache = open(&data);

    let entry = cache.cache_entry("replace", "key", None).unwrap();
    entry.put(vec![1]).unwrap();
    entry.put(vec![2, 3]).unwrap();
    assert_eq!(entry.get().unwrap(), Some(vec![2, 3]));

    assert!(entry.remove().unwrap());
    assert_eq!(entry.get().unwrap(), None);
    assert!(!entry.remove().unwrap());

    cache.shutdown().unwrap();
}

#[test]
fn presets_are_openable_and_distinct() {
    let data = TempDir::new().unwrap();
    let cache = open(&data);

    for preset in CachePreset::ALL {
        let namespace = cache.preset(preset).unwrap();
        assert_eq!(namespace.name(), preset.as_str());
        assert!(namespace.quota().max_bytes.is_some(), "{preset}");
    }

    cache.shutdown().unwrap();
}
