//! Content lifecycle, URL install and world backup/restore over the real facade.

mod support;

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use launcher_api::{
    AddContentRequest, AddContentUrlRequest, CheckContentUpdatesRequest, Confirm, ContentKind,
    ContentUpdateStatus, CreateInstanceRequest, Launcher, LauncherConfig,
};
use launcher_core::{InstanceId, LoaderId, LoaderSpec};
use launcher_utils::{HashAlgorithm, hash_file};
use serde::Serialize;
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
    config.modpack.modrinth_base_url = format!("{base}/v2");
    config.modpack.curseforge_base_url = format!("{base}/v1");
    config
}

async fn open(root: &Path, base: &str) -> Launcher {
    Launcher::open(config(root, base)).await.expect("open")
}

async fn instance(launcher: &Launcher, id: &str) -> InstanceId {
    launcher
        .create_instance(
            CreateInstanceRequest::new(id, "Survival", "1.21.1")
                .with_loader(LoaderSpec::with_version(LoaderId::Fabric, "0.16.9")),
        )
        .await
        .expect("create")
}

fn game_dir(root: &Path, id: &str) -> std::path::PathBuf {
    root.join("instances").join(id).join("game")
}

#[tokio::test]
async fn content_scan_add_toggle_replace_and_delete() {
    let temp = tempfile::tempdir().expect("tempdir");
    let server = TestServer::start(BTreeMap::new()).await;
    let launcher = open(temp.path(), server.base()).await;
    let id = instance(&launcher, "survival").await;
    let game = game_dir(temp.path(), "survival");

    let source_dir = temp.path().join("sources");
    std::fs::create_dir_all(&source_dir).expect("sources");
    let jar = source_dir.join("cool-mod.jar");
    std::fs::write(&jar, b"jar v1").expect("jar");
    let zip = source_dir.join("View Pack.zip");
    std::fs::write(&zip, b"zip").expect("zip");

    let outcome = launcher
        .add_content(AddContentRequest {
            instance_id: "survival".to_owned(),
            sources: vec![jar.clone(), zip],
            kind: ContentKind::Mod,
            replace: false,
        })
        .await;
    assert!(outcome.is_err(), "a zip is not a mod");

    let outcome = launcher
        .add_content(AddContentRequest {
            instance_id: "survival".to_owned(),
            sources: vec![jar.clone()],
            kind: ContentKind::Mod,
            replace: false,
        })
        .await
        .expect("add mod");
    assert_eq!(outcome.installed.len(), 1);
    assert!(game.join("mods/cool-mod.jar").is_file());

    // a datapack directory is copied as a directory
    let pack = source_dir.join("my-datapack");
    std::fs::create_dir_all(pack.join("data/example")).expect("pack dirs");
    std::fs::write(pack.join("pack.mcmeta"), b"{}").expect("meta");
    std::fs::write(pack.join("data/example/x.json"), b"{}").expect("data");
    let folder = launcher
        .add_content(AddContentRequest {
            instance_id: "survival".to_owned(),
            sources: vec![pack],
            kind: ContentKind::Datapack,
            replace: false,
        })
        .await
        .expect("add datapack folder");
    assert!(folder.installed[0].directory);
    assert!(game.join("datapacks/my-datapack/pack.mcmeta").is_file());

    let items = launcher.list_content(&id).await.expect("list");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].kind, ContentKind::Mod);
    assert!(items[0].enabled);
    assert!(items[0].sha256.is_some());
    assert_eq!(items[1].kind, ContentKind::Datapack);
    assert!(items[1].sha256.is_none());

    let disabled = launcher
        .toggle_content(&id, "mods/cool-mod.jar")
        .await
        .expect("disable");
    assert!(!disabled.enabled);
    assert!(game.join("mods/cool-mod.jar.disabled").is_file());
    let enabled = launcher
        .toggle_content(&id, "mods/cool-mod.jar.disabled")
        .await
        .expect("enable");
    assert!(enabled.enabled);
    assert!(game.join("mods/cool-mod.jar").is_file());

    // same bytes are idempotent, different bytes need replace
    let again = launcher
        .add_content(AddContentRequest {
            instance_id: "survival".to_owned(),
            sources: vec![jar.clone()],
            kind: ContentKind::Mod,
            replace: false,
        })
        .await
        .expect("idempotent add");
    assert!(again.replaced.is_empty());

    std::fs::write(&jar, b"jar v2").expect("v2");
    let conflict = launcher
        .add_content(AddContentRequest {
            instance_id: "survival".to_owned(),
            sources: vec![jar.clone()],
            kind: ContentKind::Mod,
            replace: false,
        })
        .await;
    assert!(conflict.is_err(), "different bytes need replace");

    let replaced = launcher
        .add_content(AddContentRequest {
            instance_id: "survival".to_owned(),
            sources: vec![jar],
            kind: ContentKind::Mod,
            replace: true,
        })
        .await
        .expect("replace");
    assert_eq!(replaced.replaced, vec!["mods/cool-mod.jar".to_owned()]);
    assert_eq!(
        std::fs::read(game.join("mods/cool-mod.jar")).expect("read"),
        b"jar v2"
    );

    let wrong = Confirm::new("other");
    assert!(
        launcher
            .delete_content(&id, "mods/cool-mod.jar", &wrong)
            .await
            .is_err()
    );
    launcher
        .delete_content(&id, "mods/cool-mod.jar", &Confirm::new("survival"))
        .await
        .expect("delete");
    assert!(!game.join("mods/cool-mod.jar").exists());

    // traversal and non-content paths never resolve
    for path in [
        "../instance.json",
        "options.txt",
        "saves/world/level.dat",
        "/etc/passwd",
    ] {
        assert!(
            launcher
                .delete_content(&id, path, &Confirm::new("survival"))
                .await
                .is_err(),
            "{path}"
        );
    }

    launcher.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn content_add_from_url_verifies_and_installs() {
    let temp = tempfile::tempdir().expect("tempdir");
    let body = b"downloaded jar".to_vec();
    let mut routes = BTreeMap::new();
    routes.insert("/files/cool.jar".to_owned(), body.clone());
    let server = TestServer::start(routes).await;
    let launcher = open(temp.path(), server.base()).await;
    let id = instance(&launcher, "survival").await;
    let game = game_dir(temp.path(), "survival");

    let digest = {
        let path = temp.path().join("expected.bin");
        std::fs::write(&path, &body).expect("write");
        hash_file(HashAlgorithm::Sha256, &path).expect("hash")
    };

    let outcome = launcher
        .add_content_from_url(AddContentUrlRequest {
            instance_id: "survival".to_owned(),
            url: format!("{}/files/cool.jar", server.base()),
            kind: ContentKind::Mod,
            file_name: None,
            expected_sha256: Some(digest),
            replace: false,
        })
        .await
        .expect("install");
    assert_eq!(outcome.item.relative_path, "mods/cool.jar");
    assert_eq!(outcome.item.kind, ContentKind::Mod);
    assert!(outcome.item.source.is_some());
    assert_eq!(
        std::fs::read(game.join("mods/cool.jar")).expect("read"),
        body
    );

    let mismatch = launcher
        .add_content_from_url(AddContentUrlRequest {
            instance_id: "survival".to_owned(),
            url: format!("{}/files/cool.jar", server.base()),
            kind: ContentKind::Mod,
            file_name: Some("other.jar".to_owned()),
            expected_sha256: Some("f".repeat(64)),
            replace: false,
        })
        .await;
    assert!(mismatch.is_err());
    assert!(!game.join("mods/other.jar").exists());

    let _ = id;
    launcher.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn update_lookup_uses_modrinth_hash_index() {
    let temp = tempfile::tempdir().expect("tempdir");
    let jar_bytes = b"the installed jar".to_vec();
    let sha1 = {
        let path = temp.path().join("probe.bin");
        std::fs::write(&path, &jar_bytes).expect("write");
        hash_file(HashAlgorithm::Sha1, &path).expect("hash")
    };

    let version_json =
        r#"{"id":"version-1","project_id":"proj-1","name":"1.0","version_number":"1.0.0","game_versions":["1.21.1"],"loaders":["fabric"],"files":[]}"#
            .to_owned();
    let newer_json =
        r#"{"id":"version-2","project_id":"proj-1","name":"2.0","version_number":"2.0.0","game_versions":["1.21.1"],"loaders":["fabric"],"files":[]}"#
            .to_owned();
    let mut routes = BTreeMap::new();
    routes.insert(
        "/v2/version_files".to_owned(),
        format!("{{\"{sha1}\":{version_json}}}").into_bytes(),
    );
    routes.insert(
        format!("/v2/version_file/{sha1}"),
        version_json.clone().into_bytes(),
    );
    routes.insert(
        "/v2/project/proj-1".to_owned(),
        br#"{"id":"proj-1","slug":"cool-mod","title":"Cool Mod","project_type":"mod"}"#.to_vec(),
    );
    routes.insert(
        "/v2/project/proj-1/version".to_owned(),
        format!("[{newer_json},{version_json}]").into_bytes(),
    );
    let server = TestServer::start(routes).await;
    let launcher = open(temp.path(), server.base()).await;
    let id = instance(&launcher, "survival").await;
    let game = game_dir(temp.path(), "survival");
    std::fs::create_dir_all(game.join("mods")).expect("mods");
    std::fs::write(game.join("mods/cool.jar"), &jar_bytes).expect("jar");

    let rows = launcher
        .check_content_updates(CheckContentUpdatesRequest {
            instance_id: "survival".to_owned(),
            curseforge: Vec::new(),
        })
        .await
        .expect("check");
    assert_eq!(rows.len(), 1, "{rows:#?}");
    let row = &rows[0];
    assert_eq!(row.status, ContentUpdateStatus::UpdateAvailable);
    assert_eq!(row.provider, "modrinth");
    assert_eq!(row.project_title.as_deref(), Some("Cool Mod"));
    assert_eq!(row.installed_version.as_deref(), Some("1.0.0"));
    assert_eq!(row.latest_version.as_deref(), Some("2.0.0"));
    assert_eq!(row.latest_version_id.as_deref(), Some("version-2"));

    let _ = id;
    launcher.shutdown().await.expect("shutdown");
}

#[derive(Serialize)]
struct LevelRoot {
    #[serde(rename = "Data")]
    data: LevelData,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct LevelData {
    level_name: String,
    last_played: i64,
    game_type: i32,
}

fn write_level_dat(path: &Path, name: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
    let bytes = fastnbt::to_bytes(&LevelRoot {
        data: LevelData {
            level_name: name.to_owned(),
            last_played: 1_700_000_000_000,
            game_type: 0,
        },
    })
    .expect("nbt");
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(&bytes).expect("gzip");
    std::fs::write(path, encoder.finish().expect("finish")).expect("write level");
}

#[tokio::test]
async fn worlds_list_backup_and_restore_with_staged_swap() {
    let temp = tempfile::tempdir().expect("tempdir");
    let server = TestServer::start(BTreeMap::new()).await;
    let launcher = open(temp.path(), server.base()).await;
    let id = instance(&launcher, "survival").await;
    let game = game_dir(temp.path(), "survival");
    write_level_dat(&game.join("saves/My World/level.dat"), "My World");
    std::fs::write(game.join("saves/My World/region.mca"), b"region").expect("region");
    std::fs::write(game.join("saves/My World/session.lock"), b"lock").expect("lock");

    let worlds = launcher.list_worlds(&id).await.expect("worlds");
    assert_eq!(worlds.len(), 1);
    assert_eq!(worlds[0].name, "My World");
    assert_eq!(worlds[0].level_name.as_deref(), Some("My World"));
    assert_eq!(worlds[0].game_type, Some(0));
    assert!(worlds[0].size > 0);

    let backup = launcher
        .backup_world(&id, "My World")
        .await
        .expect("backup world");
    let backups = launcher
        .list_world_backups(&id, Some("My World"))
        .await
        .expect("list");
    assert_eq!(backups.len(), 1);
    assert_eq!(backups[0].world, "My World");
    assert_eq!(backups[0].backup.id, backup.id);

    std::fs::write(game.join("saves/My World/level.dat"), b"broken").expect("break");
    let restore = launcher
        .restore_world(&id, "My World", &backup.id)
        .await
        .expect("restore");
    assert!(restore.replaced);
    assert!(restore.rollback.is_some());
    assert_ne!(
        std::fs::read(game.join("saves/My World/level.dat")).expect("read"),
        b"broken"
    );
    assert!(game.join("saves/My World/region.mca").is_file());

    // traversal names never reach the archive or the filesystem
    assert!(launcher.backup_world(&id, "../escape").await.is_err());
    assert!(
        launcher
            .restore_world(&id, "../escape", &backup.id)
            .await
            .is_err()
    );
    assert!(
        launcher
            .list_world_backups(&id, Some("../escape"))
            .await
            .is_err()
    );

    launcher.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn content_symlinks_are_refused() {
    let temp = tempfile::tempdir().expect("tempdir");
    let server = TestServer::start(BTreeMap::new()).await;
    let launcher = open(temp.path(), server.base()).await;
    let id = instance(&launcher, "survival").await;
    let game = game_dir(temp.path(), "survival");
    let outside = temp.path().join("outside.jar");
    std::fs::write(&outside, b"outside").expect("outside");
    let link = game.join("mods/link.jar");

    #[cfg(windows)]
    let created = std::os::windows::fs::symlink_file(&outside, &link).is_ok();
    #[cfg(unix)]
    let created = std::os::unix::fs::symlink(&outside, &link).is_ok();
    #[cfg(not(any(windows, unix)))]
    let created = false;
    if !created {
        launcher.shutdown().await.expect("shutdown");
        return;
    }

    let items = launcher.list_content(&id).await.expect("list");
    assert!(
        items
            .iter()
            .all(|item| item.relative_path != "mods/link.jar")
    );

    let source = temp.path().join("src.jar");
    std::fs::write(&source, b"src").expect("src");
    assert!(
        launcher
            .add_content(AddContentRequest {
                instance_id: "survival".to_owned(),
                sources: vec![link.clone()],
                kind: ContentKind::Mod,
                replace: false,
            })
            .await
            .is_err()
    );
    assert!(launcher.toggle_content(&id, "mods/link.jar").await.is_err());

    launcher.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn world_listing_skips_symlinked_saves() {
    let temp = tempfile::tempdir().expect("tempdir");
    let server = TestServer::start(BTreeMap::new()).await;
    let launcher = open(temp.path(), server.base()).await;
    let id = instance(&launcher, "survival").await;
    let game = game_dir(temp.path(), "survival");
    let outside = temp.path().join("outside-save");
    std::fs::create_dir_all(&outside).expect("outside");
    let link = game.join("saves/Linked");

    #[cfg(windows)]
    let created = std::os::windows::fs::symlink_dir(&outside, &link).is_ok();
    #[cfg(unix)]
    let created = std::os::unix::fs::symlink(&outside, &link).is_ok();
    #[cfg(not(any(windows, unix)))]
    let created = false;
    if created {
        let worlds = launcher.list_worlds(&id).await.expect("worlds");
        assert!(worlds.iter().all(|world| world.name != "Linked"));
    }

    launcher.shutdown().await.expect("shutdown");
}
