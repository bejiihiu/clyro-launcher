//! Cancellation behaviour of the maintenance commands.

mod support;

use std::collections::BTreeMap;
use std::path::Path;

use launcher_api::{
    ApiErrorCode, BackupScope, CancelToken, CreateBackupRequest, CreateInstanceRequest, Launcher,
    LauncherConfig, RelocateRequest, ServicesConfig, StorageCategory,
};
use launcher_db::{ArtifactRecord, VerificationStatus};
use launcher_storage::{RetentionPolicy, object_path, object_relative_path};
use launcher_utils::{ContentHash, HashAlgorithm, hash_reader, now_unix};
use support::TestServer;

fn config(root: &Path, base: &str) -> LauncherConfig {
    let mut config = LauncherConfig {
        data_root: Some(root.to_path_buf()),
        file_logging: false,
        services: ServicesConfig {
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

async fn open(root: &Path) -> (TestServer, Launcher) {
    let server = TestServer::start(BTreeMap::new()).await;
    let launcher = Launcher::open(config(root, server.base()))
        .await
        .expect("open");
    (server, launcher)
}

#[tokio::test]
async fn cancelled_gc_apply_leaves_the_object_in_place() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (_server, launcher) = open(dir.path()).await;

    let roots = launcher.storage_roots().await.expect("roots");
    let objects = roots
        .iter()
        .find(|root| root.category == StorageCategory::Objects)
        .expect("objects root")
        .clone();

    let bytes = b"cancel-gc-object";
    let digest = hash_reader(HashAlgorithm::Sha256, bytes.as_slice()).expect("sha256");
    let hash = ContentHash::new(HashAlgorithm::Sha256, &digest).expect("content hash");
    let relative = object_relative_path(&hash).expect("relative path");
    let absolute = object_path(&objects.path, &hash).expect("object path");
    std::fs::create_dir_all(absolute.parent().expect("parent")).expect("mkdir");
    std::fs::write(&absolute, bytes).expect("write object");

    let now = now_unix();
    launcher
        .database()
        .artifacts()
        .insert(&ArtifactRecord {
            id: "cancel-me".to_owned(),
            hash_algorithm: "sha256".to_owned(),
            hash: digest,
            size: bytes.len() as i64,
            storage_root_id: Some(objects.id.clone()),
            storage_path: relative.to_string_lossy().replace('\\', "/"),
            verification_status: VerificationStatus::Verified,
            verified_at: Some(now - 10_000),
            created_at: now - 10_000,
            last_accessed_at: None,
        })
        .await
        .expect("artifact row");

    let plan = launcher
        .gc_plan(RetentionPolicy {
            grace_seconds: 0,
            keep_newest_unreferenced: 0,
            max_candidates: 100,
        })
        .await
        .expect("gc plan");
    assert!(
        plan.candidates
            .iter()
            .any(|candidate| candidate.artifact_id == "cancel-me"),
        "the object must be a candidate"
    );

    let token = CancelToken::new();
    token.cancel();
    let error = launcher
        .gc_apply_cancellable(&plan, Some(token))
        .await
        .expect_err("cancelled gc must fail");
    assert_eq!(error.code, ApiErrorCode::Cancelled);
    assert!(
        absolute.is_file(),
        "cancelled gc must not delete the object"
    );
    assert!(
        launcher
            .database()
            .artifacts()
            .get("cancel-me")
            .await
            .expect("artifact lookup")
            .is_some(),
        "the artifact row survives a cancelled pass"
    );

    launcher.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn cancelled_backup_leaves_no_archive_and_a_cancelled_row() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (_server, launcher) = open(dir.path()).await;

    let id = launcher
        .create_instance(CreateInstanceRequest::new(
            "backup-cancel",
            "Backup",
            "1.21.1",
        ))
        .await
        .expect("instance");
    let instance_root = launcher.data_root().join("instances").join(id.as_str());
    let saves = instance_root.join("game").join("saves");
    std::fs::create_dir_all(&saves).expect("saves dir");
    std::fs::write(saves.join("level.dat"), b"world data").expect("world file");

    let token = CancelToken::new();
    token.cancel();
    let error = launcher
        .backup_create_cancellable(
            CreateBackupRequest {
                instance_id: id.to_string(),
                scope: BackupScope::Full,
                overwrite: false,
            },
            Some(token),
        )
        .await
        .expect_err("cancelled backup must fail");
    assert_eq!(error.code, ApiErrorCode::Cancelled);

    let backups = launcher.backups(Some(id.as_str())).await.expect("backups");
    assert!(
        backups.iter().all(|backup| backup.state != "completed"),
        "a cancelled backup must not be listed as complete"
    );
    assert!(
        backups.iter().any(|backup| backup.state == "cancelled"),
        "the cancelled attempt stays visible: {backups:?}"
    );

    launcher.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn cancelled_repair_returns_cancelled_without_touching_the_instance() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (_server, launcher) = open(dir.path()).await;

    let id = launcher
        .create_instance(CreateInstanceRequest::new(
            "repair-cancel",
            "Repair",
            "1.21.1",
        ))
        .await
        .expect("instance");
    let instance_root = launcher.data_root().join("instances").join(id.as_str());
    let marker = instance_root.join("game").join("marker.txt");
    std::fs::create_dir_all(marker.parent().expect("parent")).expect("game dir");
    std::fs::write(&marker, b"keep me").expect("marker");

    let token = CancelToken::new();
    token.cancel();
    let error = launcher
        .repair_instance_cancellable(&id, Some(token))
        .await
        .expect_err("cancelled repair must fail");
    assert_eq!(error.code, ApiErrorCode::Cancelled);
    assert_eq!(std::fs::read(&marker).expect("read marker"), b"keep me");
    assert!(
        launcher.instance(&id).await.is_ok(),
        "instance still exists"
    );

    launcher.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn cancelled_relocation_does_not_start_the_copy() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (_server, launcher) = open(dir.path()).await;

    let roots = launcher.storage_roots().await.expect("roots");
    let source = roots
        .iter()
        .find(|root| root.category == StorageCategory::Instances)
        .expect("instances root")
        .clone();
    let target = dir.path().join("relocated-instances");
    launcher
        .add_storage_root(launcher_api::AddStorageRootRequest {
            id: "relocated".to_owned(),
            name: "Relocated".to_owned(),
            path: target.clone(),
            category: StorageCategory::Instances,
            priority: source.priority,
        })
        .await
        .expect("target root");
    let marker = source.path.join("keep.txt");
    std::fs::create_dir_all(&source.path).expect("source dir");
    std::fs::write(&marker, b"keep").expect("marker");

    let plan = launcher
        .relocate_plan(RelocateRequest {
            source_root_id: source.id.clone(),
            target_root_id: "relocated".to_owned(),
            target_path: target.clone(),
        })
        .await
        .expect("relocation plan");

    let token = CancelToken::new();
    token.cancel();
    let error = launcher
        .relocate_apply_cancellable(&plan, Some(token))
        .await
        .expect_err("cancelled relocation must fail");
    assert_eq!(error.code, ApiErrorCode::Cancelled);
    assert!(marker.is_file(), "the source root must stay untouched");
    assert!(
        !target.join("keep.txt").exists(),
        "no file may be copied to the target"
    );

    launcher.shutdown().await.expect("shutdown");
}
