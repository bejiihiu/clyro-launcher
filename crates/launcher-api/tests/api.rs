//! End-to-end facade tests over temp roots and a real local HTTP socket.

mod support;

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use launcher_api::{
    AddStorageRootRequest, Confirm, CreateInstanceRequest, DownloadRequest, InstallationStage,
    InstanceState, Launcher, LauncherConfig, LauncherEvent, MemorySpec,
};
use launcher_core::DomainEvent;
use launcher_db::{InstallationRecord, InstallationState};
use launcher_download::DownloadState;
use launcher_storage::RetentionPolicy;
use support::TestServer;

fn config(root: &Path, base: &str) -> LauncherConfig {
    let mut config = LauncherConfig {
        data_root: Some(root.to_path_buf()),
        file_logging: false,
        services: launcher_api::ServicesConfig {
            mojang_manifest_url: format!("{base}/version_manifest_v2.json"),
            fabric_base_url: base.to_owned(),
            quilt_base_url: base.to_owned(),
            forge_maven_url: base.to_owned(),
            forge_promotions_url: format!("{base}/promotions.json"),
            neoforge_maven_url: base.to_owned(),
            mojang_java_index_url: format!("{base}/all.json"),
            adoptium_base_url: base.to_owned(),
            asset_resources_base: None,
        },
        ..LauncherConfig::default()
    };
    config.java.discover_on_startup = false;
    config.network.connect_timeout_ms = 5_000;
    config.network.request_timeout_ms = 5_000;
    config.network.allow_loopback_http = true;
    config
}

#[tokio::test]
async fn open_create_list_delete_and_events() {
    let root = tempfile::tempdir().expect("tempdir");
    let server = TestServer::start(BTreeMap::new()).await;
    let launcher = Launcher::open(config(root.path(), server.base()))
        .await
        .expect("open");

    let report = launcher.startup_report();
    assert_eq!(report.data_root, root.path());
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);

    let mut events = launcher.subscribe();
    let id = launcher
        .create_instance(CreateInstanceRequest::new("test", "Test", "1.21.1"))
        .await
        .expect("create");

    let created = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match events.recv().await {
                Ok(LauncherEvent::Domain {
                    event: DomainEvent::InstanceCreated { .. },
                    ..
                }) => break true,
                Ok(_) => continue,
                Err(_) => break false,
            }
        }
    })
    .await
    .expect("event timeout");
    assert!(created);

    let list = launcher.list_instances().await.expect("list");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, id);
    assert_eq!(list[0].name, "Test");

    let status = launcher.instance_status(&id).await.expect("status");
    assert!(!status.ready);

    launcher
        .set_instance_state(&id, InstanceState::Resolving)
        .await
        .expect("checked transition");
    let changed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match events.recv().await {
                Ok(LauncherEvent::Domain {
                    event: DomainEvent::InstanceStateChanged { .. },
                    ..
                }) => break true,
                Ok(_) => continue,
                Err(_) => break false,
            }
        }
    })
    .await
    .expect("state event timeout");
    assert!(changed);

    let confirm = Confirm::new("test").force(true);
    assert!(
        launcher
            .delete_instance(&id, &confirm)
            .await
            .expect("delete")
    );
    assert!(launcher.list_instances().await.expect("list").is_empty());

    launcher.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn offline_account_becomes_active_without_tokens() {
    let root = tempfile::tempdir().expect("tempdir");
    let server = TestServer::start(BTreeMap::new()).await;
    let launcher = Launcher::open(config(root.path(), server.base()))
        .await
        .expect("open");

    let account = launcher
        .add_offline_account("Steve")
        .await
        .expect("offline account");
    assert_eq!(account.username, "Steve");
    assert_eq!(account.provider, "offline");

    launcher
        .set_active_account(Some(account.id))
        .await
        .expect("set active");
    let accounts = launcher.accounts().await.expect("accounts");
    assert_eq!(accounts.len(), 1);
    assert!(accounts[0].active);

    let session = launcher
        .active_session()
        .await
        .expect("session")
        .expect("some session");
    assert_eq!(session.account_id, account.id);
    assert_eq!(session.license, "offline");

    launcher.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn download_from_local_http_fixture() {
    let root = tempfile::tempdir().expect("tempdir");
    let mut routes = BTreeMap::new();
    routes.insert(
        "/artifact.bin".to_owned(),
        b"hello from the fixture".to_vec(),
    );
    let server = TestServer::start(routes).await;
    let mut config = config(root.path(), server.base());
    config.network.concurrency.global = 2;
    config.network.concurrency.per_host = 1;
    let launcher = Launcher::open(config).await.expect("open");

    let destination = root.path().join("artifact.bin");
    let task = launcher
        .enqueue_download(DownloadRequest {
            url: format!("{}/artifact.bin", server.base()),
            destination: destination.clone(),
            expected_size: Some(22),
            expected_sha1: None,
            expected_sha256: None,
            priority: Default::default(),
        })
        .await
        .expect("enqueue");

    let state = launcher.wait_download(&task).await.expect("wait");
    assert_eq!(state, DownloadState::Completed);
    assert_eq!(
        std::fs::read(&destination).expect("read artifact"),
        b"hello from the fixture"
    );

    launcher.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn metadata_listing_from_local_http_fixture() {
    let root = tempfile::tempdir().expect("tempdir");
    let mut routes = BTreeMap::new();
    // The manifest body points at this server's own /version.json route.
    let mut server = TestServer::start(BTreeMap::new()).await;
    routes.insert(
        "/version_manifest_v2.json".to_owned(),
        support::manifest(server.base()),
    );
    server = TestServer::start(routes).await;

    let launcher = Launcher::open(config(root.path(), server.base()))
        .await
        .expect("open");
    let versions = launcher.minecraft_versions().await.expect("versions");
    assert_eq!(versions.len(), 1);
    assert_eq!(versions[0].id.as_str(), "1.21.1");

    launcher.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn storage_roots_and_gc_dry_run() {
    let root = tempfile::tempdir().expect("tempdir");
    let server = TestServer::start(BTreeMap::new()).await;
    let launcher = Launcher::open(config(root.path(), server.base()))
        .await
        .expect("open");

    let roots = launcher.storage_roots().await.expect("roots");
    assert!(!roots.is_empty());
    assert!(
        roots
            .iter()
            .any(|root| root.category == launcher_api::StorageCategory::Instances)
    );
    assert!(roots.iter().all(|root| root.exists));

    let plan = launcher
        .gc_plan(RetentionPolicy::default())
        .await
        .expect("gc plan");
    assert_eq!(plan.reclaimable_bytes, 0);
    assert!(plan.candidates.is_empty());

    let extra_path = root.path().join("extra-cache");
    launcher
        .add_storage_root(AddStorageRootRequest {
            id: "extra-cache".to_owned(),
            name: "Extra cache".to_owned(),
            path: extra_path.clone(),
            category: launcher_api::StorageCategory::Cache,
            priority: 10,
        })
        .await
        .expect("add root");
    launcher.shutdown().await.expect("shutdown");

    // Reopening with the default config must not overwrite the saved root set.
    let reopened = Launcher::open(config(root.path(), server.base()))
        .await
        .expect("reopen");
    let roots = reopened.storage_roots().await.expect("roots after reopen");
    assert!(
        roots
            .iter()
            .any(|root| root.id == "extra-cache" && root.path == extra_path)
    );
    reopened.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn instance_memory_override_and_latest_installation_round_trip() {
    let root = tempfile::tempdir().expect("tempdir");
    let server = TestServer::start(BTreeMap::new()).await;
    let launcher = Launcher::open(config(root.path(), server.base()))
        .await
        .expect("open");

    let id = launcher
        .create_instance(CreateInstanceRequest::new("memory", "Memory", "1.21.1"))
        .await
        .expect("create");

    assert_eq!(launcher.instance_memory(&id).await.expect("memory"), None);
    launcher
        .set_instance_memory(&id, MemorySpec::new(2048, 6144))
        .await
        .expect("set memory");
    assert_eq!(
        launcher.instance_memory(&id).await.expect("memory"),
        Some(MemorySpec::new(2048, 6144))
    );

    assert!(
        launcher
            .latest_installation(&id)
            .await
            .expect("latest")
            .is_none()
    );

    let now = launcher_utils::now_unix();
    launcher
        .database()
        .installations()
        .insert(&InstallationRecord {
            id: "attempt-1".to_owned(),
            instance_id: Some(id.to_string()),
            kind: "vanilla".to_owned(),
            game_version: "1.21.1".to_owned(),
            loader_id: None,
            loader_version: None,
            state: InstallationState::Paused,
            generation: 1,
            plan_json: Some("{}".to_owned()),
            staging_path: None,
            created_at: now,
            updated_at: now,
            started_at: Some(now),
            finished_at: None,
            error: None,
        })
        .await
        .expect("journal row");

    let info = launcher
        .latest_installation(&id)
        .await
        .expect("latest")
        .expect("attempt");
    assert_eq!(info.id, "attempt-1");
    assert_eq!(info.state, InstallationStage::Paused);
    assert!(info.is_resumable());
    assert_eq!(
        launcher
            .installation("attempt-1")
            .await
            .expect("by id")
            .map(|info| info.id),
        Some("attempt-1".to_owned())
    );

    launcher.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn clean_startup_report_and_shutdown() {
    let root = tempfile::tempdir().expect("tempdir");
    let server = TestServer::start(BTreeMap::new()).await;
    let launcher = Launcher::open(config(root.path(), server.base()))
        .await
        .expect("open");

    let report = launcher.startup_report();
    assert_eq!(report.transactions.len(), 1);
    assert_eq!(report.installations.len(), 0);
    assert_eq!(report.gc_jobs_recovered, 0);
    assert_eq!(report.stale_locks_removed, 0);

    launcher.shutdown().await.expect("shutdown");
    launcher.shutdown().await.expect("idempotent shutdown");
}
