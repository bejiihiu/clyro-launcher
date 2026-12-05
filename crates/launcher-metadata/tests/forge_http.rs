//! Forge HTTP/cache integration: promotions, maven listing and installer sidecars.

mod support;

use std::time::Duration;

use launcher_db::Database;
use launcher_metadata::{
    ForgeConfig, ForgeMetadata, HttpConfig, MetadataError, PromotionChannel, RetryConfig,
};
use support::zip::zip_bytes;
use support::{Response, TestServer};

const PROMOTIONS: &str = include_str!("fixtures/forge_promotions_slim.json");
const FORGE_MAVEN: &str = include_str!("fixtures/forge_maven_metadata.xml");
const FORGE_1_12_2_PROFILE: &str = include_str!("fixtures/forge_install_profile_1_12_2.json");
const FORGE_1_12_2_VERSION: &str = include_str!("fixtures/forge_version_1_12_2.json");
const INSTALLER_SHA1: &str = "5f2a0b9b0f0d0a8e6c5c3a7e2b6b1e4d9c8f7a6b";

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

fn forge_client(db: &Database, server: &TestServer, attempts: u32, offline: bool) -> ForgeMetadata {
    ForgeMetadata::new(
        db.clone(),
        ForgeConfig {
            maven_url: server.url(""),
            promotions_url: server.url("/promotions_slim.json"),
            cache_ttl: Duration::from_secs(300),
            offline,
            http: http(attempts),
        },
    )
    .expect("forge client")
}

#[tokio::test]
async fn promotions_and_maven_listing_over_http() {
    let server = TestServer::start(|request| match request.path.as_str() {
        "/promotions_slim.json" => Response::json(PROMOTIONS),
        "/net/minecraftforge/forge/maven-metadata.xml" => Response::json(FORGE_MAVEN),
        "/net/minecraftforge/forge/1.20.1-47.4.28/forge-1.20.1-47.4.28-installer.jar.sha1" => {
            Response::new(200).body(INSTALLER_SHA1)
        }
        _ => Response::new(404),
    })
    .await;
    let db = Database::open_in_memory().expect("db");
    let metadata = forge_client(&db, &server, 2, false);

    assert_eq!(
        metadata.recommended("1.20.1").await.expect("recommended"),
        Some("1.20.1-47.4.28".to_owned())
    );
    assert_eq!(
        metadata.latest("1.20.1").await.expect("latest"),
        Some("1.20.1-47.4.29".to_owned())
    );

    let promotions = metadata.promotions().await.expect("promotions");
    assert_eq!(
        promotions.maven_version("1.16.5", PromotionChannel::Recommended),
        Some("1.16.5-36.2.34".to_owned())
    );

    let versions = metadata
        .versions_for_game("1.20.1")
        .await
        .expect("versions");
    assert_eq!(versions, vec!["1.20.1-47.4.29", "1.20.1-47.4.28"]);
    let legacy = metadata.versions_for_game("1.8.9").await.expect("legacy");
    assert_eq!(legacy, vec!["1.8.9-11.15.1.2318-1.8.9"]);

    let installer = metadata
        .installer("1.20.1", "47.4.28")
        .await
        .expect("installer");
    assert_eq!(installer.maven_version, "1.20.1-47.4.28");
    assert_eq!(installer.loader, "47.4.28");
    assert_eq!(installer.installer_sha1, INSTALLER_SHA1);
    assert_eq!(
        installer.installer_url.as_str(),
        server.url("/net/minecraftforge/forge/1.20.1-47.4.28/forge-1.20.1-47.4.28-installer.jar")
    );
    assert_eq!(
        installer.universal_url.as_str(),
        server.url("/net/minecraftforge/forge/1.20.1-47.4.28/forge-1.20.1-47.4.28-universal.jar")
    );
}

#[tokio::test]
async fn promotions_revalidate_with_etag_and_serve_offline() {
    let server = TestServer::start(|request| match request.path.as_str() {
        "/promotions_slim.json" => {
            let validator = request.headers.get("if-none-match").map(String::as_str);
            if validator == Some("\"promos-1\"") {
                Response::new(304)
                    .header("ETag", "\"promos-1\"")
                    .header("Cache-Control", "max-age=0")
            } else {
                Response::json(PROMOTIONS)
                    .header("ETag", "\"promos-1\"")
                    .header("Cache-Control", "max-age=0")
            }
        }
        _ => Response::new(404),
    })
    .await;
    let db = Database::open_in_memory().expect("db");
    let metadata = forge_client(&db, &server, 2, false);

    metadata.promotions().await.expect("first");
    metadata.promotions().await.expect("second");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1].headers.get("if-none-match").map(String::as_str),
        Some("\"promos-1\"")
    );

    let offline = forge_client(&db, &server, 2, true);
    let promotions = offline.promotions().await.expect("offline promotions");
    assert_eq!(promotions.recommended("1.20.1"), Some("47.4.28"));
    assert_eq!(server.request_count(), 2);
}

#[tokio::test]
async fn installer_sidecar_hash_is_checked_before_parsing() {
    let bytes = zip_bytes(&[
        ("install_profile.json", FORGE_1_12_2_PROFILE.as_bytes()),
        ("version.json", FORGE_1_12_2_VERSION.as_bytes()),
    ]);
    let expected =
        launcher_utils::hash_reader(launcher_utils::HashAlgorithm::Sha1, bytes.as_slice())
            .expect("hash fixture");
    let served = expected.clone();
    let server = TestServer::start(move |request| match request.path.as_str() {
        "/net/minecraftforge/forge/1.12.2-14.23.5.2860/\
         forge-1.12.2-14.23.5.2860-installer.jar.sha1" => Response::new(200).body(&served),
        _ => Response::new(404),
    })
    .await;
    let db = Database::open_in_memory().expect("db");
    let metadata = forge_client(&db, &server, 2, false);

    let artifact = metadata
        .installer("1.12.2", "14.23.5.2860")
        .await
        .expect("installer");
    assert_eq!(artifact.installer_sha1, expected);
    let archive = artifact.verify_and_open(&bytes).expect("verified archive");
    assert_eq!(archive.install_profile().processors.len(), 0);

    let mut tampered = bytes;
    tampered[0] ^= 0xff;
    assert!(artifact.verify_and_open(&tampered).is_err());
}

#[tokio::test]
async fn missing_installer_sidecar_is_not_found() {
    let server = TestServer::start(|_| Response::new(404)).await;
    let db = Database::open_in_memory().expect("db");
    let metadata = forge_client(&db, &server, 2, false);
    let error = metadata.installer("1.20.1", "47.4.99").await.unwrap_err();
    assert!(matches!(error, MetadataError::NotFound { .. }));
}

#[tokio::test]
async fn incompatible_or_malformed_installer_input_is_typed() {
    let server = TestServer::start(|_| Response::new(404)).await;
    let db = Database::open_in_memory().expect("db");
    let metadata = forge_client(&db, &server, 1, false);

    let error = metadata
        .installer("1.20.1", "1.19.2-47.4.28")
        .await
        .unwrap_err();
    assert!(matches!(error, MetadataError::Schema { .. }));
    let error = metadata
        .installer("1.20.1", "../47.4.28")
        .await
        .unwrap_err();
    assert!(matches!(error, MetadataError::Schema { .. }));
    assert_eq!(server.request_count(), 0);
}
