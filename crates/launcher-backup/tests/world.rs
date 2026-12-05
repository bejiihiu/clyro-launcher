//! Single-world backup scope and staged restore.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use launcher_backup::{
    BackupManager, BackupRequest, NoopObserver, WorldRestoreReport, manifest_targets_world,
    read_backup_manifest, restore_world, world_from_manifest, world_scope,
};
use launcher_core::{
    GameSpec, InstanceId, InstanceManifest, LoaderId, LoaderSpec, MemorySpec, RuntimeSpec,
};
use launcher_db::{Database, InstanceRecord, InstanceState as DbInstanceState};
use launcher_utils::Timestamp;

fn manifest() -> InstanceManifest {
    let mut manifest = InstanceManifest::new(
        InstanceId::parse("survival").expect("id"),
        "Survival".to_owned(),
        GameSpec::release("1.21.1"),
        LoaderSpec::with_version(LoaderId::Fabric, "0.16.9"),
        RuntimeSpec::managed(21),
        MemorySpec::default(),
    );
    manifest.created_at = Timestamp::from_unix(1_700_000_000);
    manifest.installation.status = launcher_core::InstanceState::Ready;
    manifest.installation.generation = 1;
    manifest
}

async fn seed(db: &Database) {
    db.instances()
        .insert(&InstanceRecord {
            id: "survival".to_owned(),
            name: "Survival".to_owned(),
            game_version: "1.21.1".to_owned(),
            game_channel: "release".to_owned(),
            loader_id: Some("fabric".to_owned()),
            loader_version: Some("0.16.9".to_owned()),
            state: DbInstanceState::Ready,
            generation: 1,
            created_at: 1,
            updated_at: 1,
            last_played_at: None,
        })
        .await
        .expect("seed instance");
}

fn write_instance(root: &Path, manifest: &InstanceManifest) {
    for directory in ["game/saves/My World", "game/mods", "state"] {
        fs::create_dir_all(root.join(directory)).expect("mkdir");
    }
    fs::write(root.join("game/saves/My World/level.dat"), b"level").expect("level");
    fs::write(root.join("game/saves/My World/region.bin"), b"region").expect("region");
    fs::write(root.join("game/mods/a.jar"), b"jar").expect("mod");
    fs::write(
        root.join("instance.json"),
        manifest.to_json_vec().expect("json"),
    )
    .expect("manifest");
}

#[tokio::test]
async fn backup_and_restore_one_world_round_trip() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("instances/survival");
    let manifest = manifest();
    write_instance(&root, &manifest);

    let db = Database::open_in_memory().expect("db");
    seed(&db).await;
    let manager = BackupManager::new(db, temp.path().join("backups"), "test").expect("manager");

    let scope = world_scope("game", "My World").expect("scope");
    let summary = manager
        .create(
            &root,
            &manifest,
            BackupRequest {
                scope,
                overwrite: false,
            },
            Arc::new(NoopObserver),
        )
        .await
        .expect("create");

    let archive = read_backup_manifest(&summary.path).expect("manifest");
    assert_eq!(
        world_from_manifest(&archive, "game").as_deref(),
        Some("My World")
    );
    assert!(manifest_targets_world(&archive, "game", "My World").expect("targets"));

    fs::write(root.join("game/saves/My World/level.dat"), b"changed").expect("change");

    let report: WorldRestoreReport =
        restore_world(&summary.path, &root, "game", "My World", &NoopObserver).expect("restore");

    assert!(report.replaced);
    assert_eq!(
        fs::read(root.join("game/saves/My World/level.dat")).expect("read"),
        b"level"
    );
    assert_eq!(
        fs::read(root.join("game/mods/a.jar")).expect("mod untouched"),
        b"jar"
    );
    let rollback = report.rollback.expect("rollback kept");
    assert!(rollback.is_dir());
    assert_eq!(
        fs::read(rollback.join("level.dat")).expect("old level"),
        b"changed"
    );
}

#[tokio::test]
async fn restoring_a_different_world_is_rejected() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("instances/survival");
    let manifest = manifest();
    write_instance(&root, &manifest);

    let db = Database::open_in_memory().expect("db");
    seed(&db).await;
    let manager = BackupManager::new(db, temp.path().join("backups"), "test").expect("manager");
    let summary = manager
        .create(
            &root,
            &manifest,
            BackupRequest {
                scope: world_scope("game", "My World").expect("scope"),
                overwrite: false,
            },
            Arc::new(NoopObserver),
        )
        .await
        .expect("create");

    let error = restore_world(&summary.path, &root, "game", "Other", &NoopObserver)
        .expect_err("wrong world");
    assert!(error.to_string().contains("not a backup"), "{error}");
    // the original save directory is untouched
    assert!(root.join("game/saves/My World/level.dat").is_file());
}

#[test]
fn world_names_and_scopes_reject_traversal() {
    for bad in ["../x", "a/b", "", ".", "C:\\Windows"] {
        assert!(world_scope("game", bad).is_err(), "{bad}");
    }
    let scope = world_scope("game", "My World").expect("scope");
    match scope {
        launcher_backup::BackupScope::Custom(patterns) => {
            assert_eq!(patterns, vec!["game/saves/My World/**".to_owned()]);
        }
        other => panic!("unexpected scope {other:?}"),
    }
}
