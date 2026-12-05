//! NeoForge HTTP integration: both maven families, era compatibility and sidecars.

mod support;

use std::time::Duration;

use launcher_db::Database;
use launcher_metadata::{HttpConfig, MetadataError, NeoForgeConfig, NeoForgeMetadata, RetryConfig};
use support::{Response, TestServer};

const NEOFORGE_MAVEN: &str = include_str!("fixtures/neoforge_maven_metadata.xml");
const LEGACY_MAVEN: &str = include_str!("fixtures/neoforge_forge_maven_metadata.xml");
const NEOFORGE_SHA1: &str = "1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d";
const LEGACY_SHA1: &str = "9f8e7d6c5b4a39281706f5e4d3c2b1a09f8e7d6c";

fn http(attempts: u32) -> HttpConfig {
    HttpConfig {
        retry: RetryConfig {
            max_attempts: attempts,
            base_delay: Duration::from_millis(2),
            max_delay: Duration::from_millis(20),
        },
        ..HttpConfig::default()
    }
}

fn neoforge_client(db: &Database, server: &TestServer) -> NeoForgeMetadata {
    NeoForgeMetadata::new(
        db.clone(),
        NeoForgeConfig {
            maven_url: server.url(""),
            cache_ttl: Duration::from_secs(300),
            offline: false,
            http: http(2),
        },
    )
    .expect("neoforge client")
}

async fn server() -> TestServer {
    TestServer::start(|request| match request.path.as_str() {
        "/net/neoforged/neoforge/maven-metadata.xml" => Response::json(NEOFORGE_MAVEN),
        "/net/neoforged/forge/maven-metadata.xml" => Response::json(LEGACY_MAVEN),
        "/net/neoforged/neoforge/21.1.268/neoforge-21.1.268-installer.jar.sha1" => {
            Response::new(200).body(NEOFORGE_SHA1)
        }
        "/net/neoforged/neoforge/26.3.0.119/neoforge-26.3.0.119-installer.jar.sha1" => {
            Response::new(200).body(NEOFORGE_SHA1)
        }
        "/net/neoforged/forge/1.20.1-47.1.106/forge-1.20.1-47.1.106-installer.jar.sha1" => {
            Response::new(200).body(LEGACY_SHA1)
        }
        _ => Response::new(404),
    })
    .await
}

#[tokio::test]
async fn both_maven_families_and_era_compatibility() {
    let server = server().await;
    let db = Database::open_in_memory().expect("db");
    let metadata = neoforge_client(&db, &server);

    let games = metadata.game_versions().await.expect("games");
    assert_eq!(games.first().map(String::as_str), Some("26.3"));
    assert!(games.contains(&"1.21.1".to_owned()));
    assert!(games.contains(&"1.20.1".to_owned()));
    assert_eq!(
        games
            .iter()
            .filter(|game| game.as_str() == "1.20.1")
            .count(),
        1
    );

    let modern = metadata.versions_for_game("1.21.1").await.expect("modern");
    assert_eq!(modern, vec!["21.1.268", "21.1.267"]);
    let legacy = metadata.versions_for_game("1.20.1").await.expect("legacy");
    assert_eq!(
        legacy,
        vec!["1.20.1-47.1.106", "1.20.1-47.1.105", "1.20.1-47.1.79"]
    );
    assert_eq!(
        metadata
            .latest_for_game("1.20.1")
            .await
            .expect("latest legacy"),
        Some("1.20.1-47.1.106".to_owned())
    );
    assert_eq!(
        metadata.latest().await.expect("latest"),
        Some("26.3.0.119".to_owned())
    );
}

#[tokio::test]
async fn installers_use_the_right_coordinate_family() {
    let server = server().await;
    let db = Database::open_in_memory().expect("db");
    let metadata = neoforge_client(&db, &server);

    let modern = metadata
        .installer("1.21.1", "21.1.268")
        .await
        .expect("modern");
    assert_eq!(modern.maven_version, "21.1.268");
    assert_eq!(modern.installer_sha1, NEOFORGE_SHA1);
    assert_eq!(
        modern.installer_url.as_str(),
        server.url("/net/neoforged/neoforge/21.1.268/neoforge-21.1.268-installer.jar")
    );
    assert_eq!(
        modern.universal_url.as_str(),
        server.url("/net/neoforged/neoforge/21.1.268/neoforge-21.1.268-universal.jar")
    );

    let legacy = metadata
        .installer("1.20.1", "47.1.106")
        .await
        .expect("legacy");
    assert_eq!(legacy.maven_version, "1.20.1-47.1.106");
    assert_eq!(legacy.loader, "47.1.106");
    assert_eq!(legacy.installer_sha1, LEGACY_SHA1);
    assert_eq!(
        legacy.installer_url.as_str(),
        server.url("/net/neoforged/forge/1.20.1-47.1.106/forge-1.20.1-47.1.106-installer.jar")
    );
    assert_eq!(
        legacy.universal_url.as_str(),
        server.url("/net/neoforged/forge/1.20.1-47.1.106/forge-1.20.1-47.1.106-universal.jar")
    );

    let full = metadata
        .installer("1.20.1", "1.20.1-47.1.106")
        .await
        .expect("full legacy");
    assert_eq!(full.maven_version, "1.20.1-47.1.106");

    let next = metadata
        .installer("26.3", "26.3.0.119")
        .await
        .expect("26.x");
    assert_eq!(next.maven_version, "26.3.0.119");
    assert!(
        next.installer_url
            .as_str()
            .contains("/26.3.0.119/neoforge-26.3.0.119-installer.jar")
    );
}

#[tokio::test]
async fn incompatible_pair_fails_before_the_network() {
    let server = server().await;
    let db = Database::open_in_memory().expect("db");
    let metadata = neoforge_client(&db, &server);

    let error = metadata.installer("1.21.1", "20.4.237").await.unwrap_err();
    assert!(matches!(error, MetadataError::Schema { .. }));
    let error = metadata
        .installer("1.21.1", "../21.1.268")
        .await
        .unwrap_err();
    assert!(matches!(error, MetadataError::Schema { .. }));
    assert_eq!(server.request_count(), 0);
}
