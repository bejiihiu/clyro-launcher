//! End-to-end backup, restore, export and import behaviour.

use std::fs;
use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;

use launcher_backup::{
    BackupManager, BackupRequest, BackupScope, ExportMode, ExportRequest, ImportRequest,
    NoopObserver, RestoreDestination, RetentionPolicy, ScopeRules, detect, export_instance,
    import_instance, read_backup_manifest, select_files, verify_backup,
};
use launcher_core::{
    GameSpec, InstanceId, InstanceManifest, LoaderId, LoaderSpec, MemorySpec, RuntimeSpec,
};
use launcher_db::{Database, InstanceRecord, InstanceState as DbInstanceState};
use launcher_utils::Timestamp;
use zip::write::SimpleFileOptions;
use zip::{ZipArchive, ZipWriter};

fn manifest(id: &str, name: &str) -> InstanceManifest {
    let mut manifest = InstanceManifest::new(
        InstanceId::parse(id).expect("id"),
        name.to_owned(),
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

fn write_instance(root: &Path, id: &str, name: &str) -> InstanceManifest {
    let manifest = manifest(id, name);
    for directory in [
        "game/mods",
        "game/config",
        "game/saves/world",
        "game/logs",
        "game/crash-reports",
        "state",
    ] {
        fs::create_dir_all(root.join(directory)).expect("mkdir");
    }
    for (path, bytes) in [
        ("game/mods/a.jar", b"jar".as_slice()),
        ("game/config/a.toml", b"a=1\n"),
        ("game/saves/world/level.dat", b"level"),
        ("game/logs/latest.log", b"log"),
        ("game/crash-reports/crash.txt", b"crash"),
        ("game/options.txt", b"fov:0.5\n"),
        ("state/installation.json", b"{}"),
    ] {
        fs::write(root.join(path), bytes).expect("write");
    }
    fs::write(
        root.join("instance.json"),
        manifest.to_json_vec().expect("json"),
    )
    .expect("write");
    manifest
}

async fn seed_instance(db: &Database, id: &str, name: &str) {
    db.instances()
        .insert(&InstanceRecord {
            id: id.to_owned(),
            name: name.to_owned(),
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

fn temp_root() -> tempfile::TempDir {
    tempfile::tempdir().expect("tempdir")
}

fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, bytes) in entries {
        writer
            .start_file(*name, SimpleFileOptions::default())
            .expect("start");
        std::io::Write::write_all(&mut writer, bytes).expect("write");
    }
    let bytes = writer.finish().expect("finish").into_inner();
    fs::write(path, bytes).expect("write zip");
}

#[tokio::test]
async fn create_list_verify_restore_round_trip() {
    let temp = temp_root();
    let instances = temp.path().join("instances");
    let root = instances.join("survival");
    let source = write_instance(&root, "survival", "Survival");
    let db = Database::open_in_memory().expect("db");
    seed_instance(&db, "survival", "Survival").await;
    let manager = BackupManager::new(db, temp.path().join("backups"), "test").expect("manager");

    let summary = manager
        .create(
            &root,
            &source,
            BackupRequest::default(),
            Arc::new(NoopObserver),
        )
        .await
        .expect("create");
    assert_eq!(summary.kind, launcher_db::BackupKind::Full);
    assert!(summary.path.is_file());

    let list = manager.list(Some("survival")).await.expect("list");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, summary.id);
    assert_eq!(list[0].state, launcher_db::JobState::Completed);

    let verification = manager.verify(&summary.id).await.expect("verify");
    assert!(verification.is_valid());
    assert_eq!(verification.manifest.instance_id, "survival");

    let restored_root = temp.path().join("restored-instances");
    let restored = manager
        .restore(
            &summary.id,
            RestoreDestination::NewInstance {
                instances_root: restored_root.clone(),
                id: InstanceId::parse("restored").expect("id"),
                name: Some("Restored".to_owned()),
            },
        )
        .await
        .expect("restore");
    assert_eq!(restored.manifest.id.as_str(), "restored");
    assert_eq!(restored.manifest.name, "Restored");
    assert_eq!(
        fs::read(restored.destination.join("game/mods/a.jar")).expect("read"),
        b"jar"
    );
    assert!(!restored.destination.join("game/logs/latest.log").exists());
    assert!(restored.destination.join("instance.json").is_file());

    manager.delete(&summary.id).await.expect("delete");
    assert!(
        manager
            .list(Some("survival"))
            .await
            .expect("list")
            .is_empty()
    );
    assert!(!summary.path.exists());
}

#[tokio::test]
async fn replace_restore_keeps_a_rollback_snapshot() {
    let temp = temp_root();
    let root = temp.path().join("instances/survival");
    let source = write_instance(&root, "survival", "Survival");
    let db = Database::open_in_memory().expect("db");
    seed_instance(&db, "survival", "Survival").await;
    let manager = BackupManager::new(db, temp.path().join("backups"), "test").expect("manager");
    let summary = manager
        .create(
            &root,
            &source,
            BackupRequest::default(),
            Arc::new(NoopObserver),
        )
        .await
        .expect("create");

    fs::write(root.join("game/mods/a.jar"), b"changed after backup").expect("change");
    let restored = manager
        .restore(
            &summary.id,
            RestoreDestination::ReplaceInstance {
                instance_root: root.clone(),
            },
        )
        .await
        .expect("replace");

    assert_eq!(
        fs::read(root.join("game/mods/a.jar")).expect("read"),
        b"jar"
    );
    let rollback = restored.rollback.expect("rollback snapshot");
    assert!(rollback.is_dir());
    assert_eq!(
        fs::read(rollback.join("game/mods/a.jar")).expect("read"),
        b"changed after backup"
    );
}

#[tokio::test]
async fn retention_keeps_the_configured_number() {
    let temp = temp_root();
    let root = temp.path().join("instances/survival");
    let source = write_instance(&root, "survival", "Survival");
    let db = Database::open_in_memory().expect("db");
    seed_instance(&db, "survival", "Survival").await;
    let manager = BackupManager::new(db, temp.path().join("backups"), "test").expect("manager");

    for _ in 0..3 {
        manager
            .create(
                &root,
                &source,
                BackupRequest::default(),
                Arc::new(NoopObserver),
            )
            .await
            .expect("create");
    }
    let report = manager
        .apply_retention(
            Some("survival"),
            &RetentionPolicy {
                keep_latest: 1,
                max_age_seconds: None,
            },
            &[],
        )
        .await
        .expect("retention");
    assert_eq!(report.kept.len(), 1);
    assert_eq!(report.removed.len(), 2);
    assert_eq!(manager.list(Some("survival")).await.expect("list").len(), 1);
}

#[tokio::test]
async fn a_corrupt_archive_is_rejected() {
    let temp = temp_root();
    let root = temp.path().join("instances/survival");
    let source = write_instance(&root, "survival", "Survival");
    let db = Database::open_in_memory().expect("db");
    seed_instance(&db, "survival", "Survival").await;
    let manager = BackupManager::new(db, temp.path().join("backups"), "test").expect("manager");
    let summary = manager
        .create(
            &root,
            &source,
            BackupRequest::default(),
            Arc::new(NoopObserver),
        )
        .await
        .expect("create");

    let mut broken = read_backup_manifest(&summary.path).expect("manifest");
    if let Some(file) = broken.files.first_mut() {
        file.sha256 = "0".repeat(64);
    }
    let rules = ScopeRules::new(&BackupScope::Full, "game").expect("rules");
    let selection = select_files(&root, &rules).expect("select");
    let bad_path = temp.path().join("broken.zip");
    let mut writer = ZipWriter::new(fs::File::create(&bad_path).expect("create"));
    for file in &selection.files {
        writer
            .start_file(file.relative.as_str(), SimpleFileOptions::default())
            .expect("start");
        let bytes = fs::read(&file.absolute).expect("read");
        std::io::Write::write_all(&mut writer, &bytes).expect("write");
    }
    writer
        .start_file(
            launcher_backup::BACKUP_MANIFEST_FILE,
            SimpleFileOptions::default(),
        )
        .expect("manifest");
    std::io::Write::write_all(&mut writer, &broken.to_bytes().expect("bytes")).expect("write");
    writer.finish().expect("finish");

    let verification = verify_backup(&bad_path, &NoopObserver).expect("verify");
    assert!(!verification.is_valid());

    let staging = temp.path().join("staging");
    assert!(launcher_backup::extract_backup(&bad_path, &staging, &NoopObserver).is_err());
}

#[test]
fn malicious_zip_paths_are_rejected_before_import() {
    let temp = temp_root();
    let path = temp.path().join("evil.zip");
    write_zip(&path, &[("../evil.txt", b"x")]);
    let error = detect(&path).expect_err("must reject");
    assert!(matches!(
        error,
        launcher_backup::BackupError::UnsafeEntry { .. }
    ));
}

#[test]
fn self_contained_export_round_trips_mods_and_worlds() {
    let temp = temp_root();
    let root = temp.path().join("instances/survival");
    let source = write_instance(&root, "survival", "Survival");
    let destination = temp.path().join("export.zip");
    let exported = export_instance(
        ExportRequest {
            destination: &destination,
            instance_root: &root,
            instance: &source,
            mode: ExportMode::SelfContained,
            created_at: "2026-12-04T00:00:00Z".to_owned(),
            launcher_version: "test".to_owned(),
            overwrite: false,
        },
        &NoopObserver,
    )
    .expect("export");
    assert!(exported.manifest.artifacts.is_empty());
    assert!(
        exported
            .manifest
            .files
            .iter()
            .any(|file| file.path == "game/mods/a.jar")
    );
    let serialized = serde_json::to_string(&exported.manifest).expect("json");
    assert!(!serialized.contains(&root.display().to_string()));

    let imported = import_instance(
        ImportRequest::new(&destination, temp.path().join("imported")),
        &NoopObserver,
    )
    .expect("import");
    assert_eq!(
        imported.source_kind,
        launcher_backup::ImportKind::ExportArchive
    );
    assert_eq!(imported.instance.game.version, "1.21.1");
    assert!(imported.root.join("game/mods/a.jar").is_file());
    assert!(imported.root.join("game/saves/world/level.dat").is_file());
}

#[test]
fn portable_export_references_jars_and_reports_the_loss() {
    let temp = temp_root();
    let root = temp.path().join("instances/survival");
    let source = write_instance(&root, "survival", "Survival");
    let destination = temp.path().join("portable.zip");
    let exported = export_instance(
        ExportRequest {
            destination: &destination,
            instance_root: &root,
            instance: &source,
            mode: ExportMode::Portable,
            created_at: "2026-12-04T00:00:00Z".to_owned(),
            launcher_version: "test".to_owned(),
            overwrite: false,
        },
        &NoopObserver,
    )
    .expect("export");
    assert_eq!(exported.manifest.artifacts.len(), 1);
    assert_eq!(exported.manifest.artifacts[0].path, "game/mods/a.jar");
    assert!(
        exported
            .manifest
            .loss
            .iter()
            .any(|loss| loss.reason == launcher_backup::LossReason::NotIncludedInPortable)
    );

    let file = fs::File::open(&destination).expect("open");
    let mut archive = ZipArchive::new(file).expect("zip");
    assert!(archive.by_name("game/mods/a.jar").is_err());
    drop(archive);

    let imported = import_instance(
        ImportRequest::new(&destination, temp.path().join("imported")),
        &NoopObserver,
    )
    .expect("import");
    assert_eq!(
        imported.source_kind,
        launcher_backup::ImportKind::ExportArchive
    );
    assert!(!imported.root.join("game/mods/a.jar").exists());
    assert!(imported.root.join("game/config/a.toml").is_file());
    assert_eq!(imported.omitted_artifacts.len(), 1);
    assert_eq!(
        imported.instance.installation.status,
        launcher_core::InstanceState::Incomplete
    );
}

#[test]
fn manual_game_directory_import_excludes_local_data_and_reports_unknown_files() {
    let temp = temp_root();
    let source = temp.path().join("minecraft");
    for directory in ["mods", "config", "saves/world", "logs", "resourcepacks"] {
        fs::create_dir_all(source.join(directory)).expect("mkdir");
    }
    for (path, bytes) in [
        ("mods/a.jar", b"jar".as_slice()),
        ("config/a.toml", b"a=1\n"),
        ("saves/world/level.dat", b"level"),
        ("logs/latest.log", b"log"),
        ("resourcepacks/p.zip", b"pack"),
        ("options.txt", b"fov:0.5\n"),
        ("unknown.bin", b"unknown"),
    ] {
        fs::write(source.join(path), bytes).expect("write");
    }

    let request = ImportRequest {
        source: source.clone(),
        instances_root: temp.path().join("instances"),
        name: Some("Manual".to_owned()),
        instance_id: None,
        game_version: Some("1.20.1".to_owned()),
        loader: Some(LoaderSpec::with_version(LoaderId::Fabric, "0.15.0")),
        java_major: Some(17),
    };
    let report = import_instance(request, &NoopObserver).expect("import");
    assert_eq!(
        report.source_kind,
        launcher_backup::ImportKind::GameDirectory
    );
    assert_eq!(report.instance.name, "Manual");
    assert_eq!(report.instance.game.version, "1.20.1");
    assert_eq!(report.instance.loader.id, LoaderId::Fabric);
    assert!(report.root.join("game/mods/a.jar").is_file());
    assert!(report.root.join("game/saves/world/level.dat").is_file());
    assert!(!report.root.join("game/logs").exists());
    assert!(report.excluded.iter().any(|entry| entry.path == "logs/"));
    assert!(
        report
            .unknown_files
            .iter()
            .any(|path| path == "game/unknown.bin")
    );
    assert!(
        report
            .classifications
            .contains_key(&launcher_backup::FileClass::Mods)
    );
    assert!(
        report
            .classifications
            .contains_key(&launcher_backup::FileClass::Worlds)
    );
}

#[test]
fn import_detects_an_instance_directory() {
    let temp = temp_root();
    let root = temp.path().join("source/survival");
    let source = write_instance(&root, "survival", "Survival");
    assert_eq!(
        detect(&root).expect("detect"),
        launcher_backup::ImportKind::InstanceDirectory
    );
    let report = import_instance(
        ImportRequest::new(&root, temp.path().join("instances")),
        &NoopObserver,
    )
    .expect("import");
    assert_eq!(report.instance.name, source.name);
    assert_eq!(report.instance.id.as_str(), "survival");
    assert!(report.root.join("game/mods/a.jar").is_file());
}
