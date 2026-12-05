//! Scenario: a local asset mirror through the public facade.
//!
//! `asset_resources_base` is the one knob the facade now exposes so a test or a LAN
//! mirror can serve Minecraft objects instead of the public resources host. This test
//! drives a full install through `launcher_api::Launcher` and proves the adapter used
//! the fixture origin for both metadata and content-addressed assets.

#![forbid(unsafe_code)]

use std::time::Duration;

use launcher_api::{
    CreateInstanceRequest, GameChannel, InstallRequest, Launcher, LauncherConfig, LauncherEvent,
    ServicesConfig,
};
use launcher_e2e::fixture::FixtureServer;
use launcher_e2e::fixtures::publish_vanilla;
use launcher_install::{GameRef, InstallEvent};
use launcher_storage::asset_path;
use launcher_utils::{ContentHash, HashAlgorithm};
use tempfile::TempDir;

const GAME: &str = "1.20.7";

fn config(root: &std::path::Path, base: &str) -> LauncherConfig {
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
            asset_resources_base: Some(base.to_owned()),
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
async fn facade_installs_with_a_local_asset_resources_base() {
    let server = FixtureServer::start().await;
    let base = server.base_url();
    let fixture = publish_vanilla(&server, &base, GAME);
    let temp = TempDir::new().expect("temp dir");
    let launcher = Launcher::open(config(temp.path(), &base))
        .await
        .expect("open facade");

    assert_eq!(
        launcher.config().services.asset_resources_base.as_deref(),
        Some(base.as_str())
    );

    let instance = launcher
        .create_instance(CreateInstanceRequest::new("facade", "Facade", GAME))
        .await
        .expect("create instance");

    let mut events = launcher.subscribe();
    launcher
        .install(InstallRequest::vanilla(
            instance.clone(),
            GameRef {
                version: GAME.to_owned(),
                channel: GameChannel::Release,
            },
        ))
        .await
        .expect("start install");

    let committed = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match events.recv().await {
                Ok(LauncherEvent::Installation {
                    event: InstallEvent::Committed { .. },
                    ..
                }) => break Ok(()),
                Ok(LauncherEvent::Installation {
                    event: InstallEvent::Failed { message, .. },
                    ..
                }) => break Err(message),
                Ok(_) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(error) => break Err(error.to_string()),
            }
        }
    })
    .await
    .expect("install event timeout");
    committed.expect("install committed");

    assert!(
        launcher
            .instance_status(&instance)
            .await
            .expect("status")
            .ready,
        "instance should be ready after an install"
    );

    for asset in &fixture.assets {
        let hash = ContentHash::new(HashAlgorithm::Sha1, &asset.sha1).expect("asset hash");
        let path =
            asset_path(launcher.data_root().join("storage/assets"), &hash).expect("asset path");
        assert!(path.is_file(), "missing asset {}", path.display());
        assert_eq!(
            server.count(&asset.route),
            1,
            "asset {} should come from the configured mirror",
            asset.sha1
        );
    }
    assert!(server.count(&fixture.client_route) >= 1);

    launcher.shutdown().await.expect("shutdown");
}
