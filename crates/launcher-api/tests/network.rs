//! Network policy: proxy validation, live limits and persistence.

mod support;

use std::collections::BTreeMap;
use std::path::Path;

use launcher_api::{Launcher, LauncherConfig, NetworkSetting};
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
async fn limits_apply_live_and_persist() {
    let root = tempfile::tempdir().expect("tempdir");
    let server = TestServer::start(BTreeMap::new()).await;
    let launcher = Launcher::open(config(root.path(), server.base()))
        .await
        .expect("open");

    let mut network = launcher.config().network.clone();
    network.concurrency.global = 7;
    network.concurrency.per_host = 3;
    network.concurrency.requests_per_second = Some(25);

    let update = launcher
        .update_network_settings(network.clone())
        .expect("update");
    assert!(update.live.contains(&NetworkSetting::Concurrency));
    assert!(update.live.contains(&NetworkSetting::RequestsPerSecond));
    assert!(update.restart_required.is_empty(), "{update:?}");

    let limits = launcher.download_limits();
    assert_eq!(limits.global, 7);
    assert_eq!(limits.per_host, 3);
    assert_eq!(limits.requests_per_second, Some(25));

    // the running manager really changed, not just the facade mirror
    let snapshot = launcher.network_settings();
    assert_eq!(snapshot.global_concurrency, 7);
    assert_eq!(snapshot.per_host_concurrency, 3);
    assert_eq!(snapshot.requests_per_second, Some(25));
    assert_eq!(
        launcher.config().network.concurrency.global, // startup snapshot untouched
        4
    );

    // persisted for the next open
    let path = LauncherConfig::path_in(root.path());
    let saved = LauncherConfig::load(&path).expect("load saved config");
    assert_eq!(saved.network.concurrency.global, 7);
    assert_eq!(saved.network.concurrency.per_host, 3);
    assert_eq!(saved.network.concurrency.requests_per_second, Some(25));

    launcher.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn proxy_is_restart_bound_and_redacted() {
    let root = tempfile::tempdir().expect("tempdir");
    let server = TestServer::start(BTreeMap::new()).await;
    let launcher = Launcher::open(config(root.path(), server.base()))
        .await
        .expect("open");

    let mut network = launcher.config().network.clone();
    network.proxy = Some("socks5h://user:secret@127.0.0.1:1080".to_owned());
    network.connect_timeout_ms = 8_000;

    let update = launcher
        .update_network_settings(network)
        .expect("update proxy");
    assert!(update.live.is_empty(), "{update:?}");
    assert!(update.restart_required.contains(&NetworkSetting::Proxy));
    assert!(
        update
            .restart_required
            .contains(&NetworkSetting::ConnectTimeout)
    );

    let snapshot = launcher.network_settings();
    assert_eq!(
        snapshot.proxy.as_deref(),
        Some("socks5h://127.0.0.1:1080"),
        "proxy credentials must never reach the snapshot"
    );
    assert_eq!(snapshot.connect_timeout_ms, 8_000);

    launcher.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn invalid_proxy_is_rejected_before_any_apply() {
    let root = tempfile::tempdir().expect("tempdir");
    let server = TestServer::start(BTreeMap::new()).await;
    let launcher = Launcher::open(config(root.path(), server.base()))
        .await
        .expect("open");

    let before = launcher.download_limits();

    let mut network = launcher.config().network.clone();
    network.concurrency.global = 9;
    network.concurrency.per_host = 9;
    network.proxy = Some("ftp://proxy.example".to_owned());

    assert!(
        launcher.update_network_settings(network).is_err(),
        "ftp proxy must be rejected"
    );

    assert_eq!(launcher.download_limits(), before);

    // validation rejected the call before the persist step, so no policy file
    // was written and the previous values are untouched
    let path = LauncherConfig::path_in(root.path());
    if path.exists() {
        let saved = LauncherConfig::load(&path).expect("load saved config");
        assert_eq!(saved.network.concurrency.global, 4);
    }

    launcher.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn socks5h_proxy_is_accepted_by_config_validation() {
    let mut config = LauncherConfig::default();
    for proxy in [
        "http://127.0.0.1:8080",
        "https://proxy.example:8443",
        "socks5://127.0.0.1:1080",
        "socks5h://127.0.0.1:1080",
    ] {
        config.network.proxy = Some(proxy.to_owned());
        config
            .validate()
            .unwrap_or_else(|error| panic!("{proxy} should validate: {}", error.message));
    }

    config.network.proxy = Some("ftp://proxy.example".to_owned());
    assert!(config.validate().is_err());
}
