//! HTTP/cache integration for the Fabric and Quilt loader clients.
//!
//! The local server speaks real HTTP and the production client, conditional GET, SQLite cache,
//! retry loop and parsers all run. Only the network boundary is scripted.

mod support;

use std::time::Duration;

use launcher_db::Database;
use launcher_metadata::{
    FabricConfig, FabricMetadata, HttpConfig, MetadataError, QuiltConfig, QuiltMetadata,
    RetryConfig,
};
use support::{Response, TestServer};

const FABRIC_GAME: &str = include_str!("fixtures/fabric_game_versions.json");
const FABRIC_LOADER: &str = include_str!("fixtures/fabric_loader_versions.json");
const FABRIC_INSTALLER: &str = include_str!("fixtures/fabric_installer_versions.json");
const FABRIC_PROFILE: &str = include_str!("fixtures/fabric_profile_26_3.json");
const QUILT_GAME: &str = include_str!("fixtures/quilt_game_versions.json");
const QUILT_LOADER: &str = include_str!("fixtures/quilt_loader_versions.json");
const QUILT_INSTALLER: &str = include_str!("fixtures/quilt_installer_versions.json");
const QUILT_PROFILE: &str = include_str!("fixtures/quilt_profile_26_3.json");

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

fn fabric_client(db: &Database, server: &TestServer, attempts: u32) -> FabricMetadata {
    FabricMetadata::new(
        db.clone(),
        FabricConfig {
            base_url: server.url(""),
            cache_ttl: Duration::from_secs(300),
            offline: false,
            http: http(attempts),
        },
    )
    .unwrap()
}

fn quilt_client(db: &Database, server: &TestServer, attempts: u32) -> QuiltMetadata {
    QuiltMetadata::new(
        db.clone(),
        QuiltConfig {
            base_url: server.url(""),
            cache_ttl: Duration::from_secs(300),
            offline: false,
            http: http(attempts),
        },
    )
    .unwrap()
}

#[tokio::test]
async fn fabric_endpoints_and_profile() {
    let server = TestServer::start(|request| match request.path.as_str() {
        "/v2/versions/game" => Response::json(FABRIC_GAME).header("Cache-Control", "max-age=300"),
        "/v2/versions/loader" => {
            Response::json(FABRIC_LOADER).header("Cache-Control", "max-age=300")
        }
        "/v2/versions/installer" => {
            Response::json(FABRIC_INSTALLER).header("Cache-Control", "max-age=300")
        }
        "/v2/versions/loader/26.3/0.20.1/profile/json" => {
            Response::json(FABRIC_PROFILE).header("Cache-Control", "max-age=86400")
        }
        _ => Response::new(404),
    })
    .await;
    let db = Database::open_in_memory().unwrap();
    let metadata = fabric_client(&db, &server, 2);

    let games = metadata.game_versions().await.unwrap();
    assert!(games.iter().any(|game| game.version == "26.3"));
    let loaders = metadata.loader_versions().await.unwrap();
    assert_eq!(loaders[0].version, "0.20.1");
    let installers = metadata.installer_versions().await.unwrap();
    assert_eq!(installers[0].version, "1.1.2");
    let profile = metadata.profile("26.3", "0.20.1").await.unwrap();
    assert_eq!(profile.libraries.len(), 7);

    let paths = server
        .requests()
        .into_iter()
        .map(|request| request.path)
        .collect::<Vec<_>>();
    assert_eq!(
        paths,
        vec![
            "/v2/versions/game",
            "/v2/versions/loader",
            "/v2/versions/installer",
            "/v2/versions/loader/26.3/0.20.1/profile/json",
        ]
    );
}

#[tokio::test]
async fn fabric_conditional_get_sends_last_modified() {
    let server = TestServer::start(|request| {
        let validator = request.headers.get("if-modified-since").map(String::as_str);
        if validator == Some("Thu, 03 Dec 2026 12:35:52 GMT") {
            Response::new(304)
                .header("Last-Modified", "Thu, 03 Dec 2026 12:35:52 GMT")
                .header("Cache-Control", "max-age=300")
        } else {
            Response::json(FABRIC_GAME)
                .header("Last-Modified", "Thu, 03 Dec 2026 12:35:52 GMT")
                .header("Cache-Control", "max-age=0")
        }
    })
    .await;
    let db = Database::open_in_memory().unwrap();
    let metadata = fabric_client(&db, &server, 2);

    metadata.game_versions().await.unwrap();
    metadata.game_versions().await.unwrap();

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1]
            .headers
            .get("if-modified-since")
            .map(String::as_str),
        Some("Thu, 03 Dec 2026 12:35:52 GMT")
    );

    // the 304 carried max-age=300, so a third read stays offline
    metadata.game_versions().await.unwrap();
    assert_eq!(server.request_count(), 2);
}

#[tokio::test]
async fn quilt_conditional_get_sends_etag_and_no_store_revalidates() {
    let server = TestServer::start(|request| {
        let validator = request.headers.get("if-none-match").map(String::as_str);
        if validator == Some("\"quilt-loader-1\"") {
            Response::new(304)
                .header("ETag", "\"quilt-loader-1\"")
                .header("Cache-Control", "no-store")
        } else {
            Response::json(QUILT_LOADER)
                .header("ETag", "\"quilt-loader-1\"")
                .header("Cache-Control", "no-store")
        }
    })
    .await;
    let db = Database::open_in_memory().unwrap();
    let metadata = quilt_client(&db, &server, 2);

    let first = metadata.loader_versions().await.unwrap();
    let second = metadata.loader_versions().await.unwrap();
    assert_eq!(first, second);
    assert_eq!(second[0].version, "0.31.0-beta.6");

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1].headers.get("if-none-match").map(String::as_str),
        Some("\"quilt-loader-1\"")
    );
}

#[tokio::test]
async fn quilt_profile_is_hashless_and_latest_stable_is_unknown() {
    let server = TestServer::start(|request| match request.path.as_str() {
        "/v3/versions/game" => Response::json(QUILT_GAME),
        "/v3/versions/loader" => Response::json(QUILT_LOADER),
        "/v3/versions/loader/26.3/0.31.0-beta.6/profile/json" => Response::json(QUILT_PROFILE),
        _ => Response::new(404),
    })
    .await;
    let db = Database::open_in_memory().unwrap();
    let metadata = quilt_client(&db, &server, 2);

    let latest = metadata.latest_loader().await.unwrap().unwrap();
    assert_eq!(latest.version, "0.31.0-beta.6");
    assert_eq!(latest.channel, launcher_metadata::LoaderChannel::Unknown);
    assert!(!latest.channel.is_stable());
    assert!(metadata.latest_stable_loader().await.unwrap().is_none());

    let profile = metadata.profile("26.3", "0.31.0-beta.6").await.unwrap();
    assert_eq!(profile.libraries.len(), 9);
    assert!(
        profile
            .libraries
            .iter()
            .all(|library| library.needs_sidecar_verification())
    );
    let loader_library = profile
        .libraries
        .iter()
        .find(|library| library.name == "org.quiltmc:quilt-loader:0.31.0-beta.6")
        .unwrap();
    assert_eq!(
        loader_library
            .sidecar_url(launcher_utils::HashAlgorithm::Sha1)
            .unwrap()
            .as_str(),
        "https://maven.quiltmc.org/repository/release/org/quiltmc/quilt-loader/0.31.0-beta.6/\
         quilt-loader-0.31.0-beta.6.jar.sha1"
    );
}

#[tokio::test]
async fn unknown_game_is_typed_and_does_not_fetch_the_profile() {
    let server = TestServer::start(|request| match request.path.as_str() {
        "/v2/versions/game" => Response::json(FABRIC_GAME),
        _ => Response::json(FABRIC_PROFILE),
    })
    .await;
    let db = Database::open_in_memory().unwrap();
    let metadata = fabric_client(&db, &server, 2);

    let error = metadata.profile("99.9", "0.20.1").await.unwrap_err();
    assert!(matches!(
        error,
        MetadataError::UnknownGameVersion {
            loader: "fabric",
            ref game,
        } if game == "99.9"
    ));
    assert_eq!(server.request_count(), 1);
}

#[tokio::test]
async fn missing_loader_version_is_not_found() {
    let server = TestServer::start(|request| match request.path.as_str() {
        "/v2/versions/game" => Response::json(FABRIC_GAME),
        _ => Response::new(404),
    })
    .await;
    let db = Database::open_in_memory().unwrap();
    let metadata = fabric_client(&db, &server, 4);

    let error = metadata.profile("26.3", "9.9.9").await.unwrap_err();
    assert!(matches!(error, MetadataError::NotFound { .. }));
    assert_eq!(server.request_count(), 2);
}

#[tokio::test]
async fn malformed_metadata_is_typed() {
    let server = TestServer::start(|request| match request.path.as_str() {
        "/v2/versions/game" => Response::json(r#"{"oops":true}"#),
        _ => Response::new(404),
    })
    .await;
    let db = Database::open_in_memory().unwrap();
    let metadata = fabric_client(&db, &server, 2);
    assert!(matches!(
        metadata.game_versions().await.unwrap_err(),
        MetadataError::Parse { .. }
    ));

    // a 200 profile for the wrong provider is a schema error, not a launchable profile
    let server = TestServer::start(|request| match request.path.as_str() {
        "/v2/versions/game" => Response::json(FABRIC_GAME),
        _ => Response::json(QUILT_PROFILE),
    })
    .await;
    let db = Database::open_in_memory().unwrap();
    let metadata = fabric_client(&db, &server, 2);
    assert!(matches!(
        metadata.profile("26.3", "0.20.1").await.unwrap_err(),
        MetadataError::Schema { .. }
    ));
}

#[tokio::test]
async fn offline_mode_reads_the_persisted_loader_cache() {
    let server = TestServer::start(|request| match request.path.as_str() {
        "/v2/versions/game" => Response::json(FABRIC_GAME).header("Cache-Control", "max-age=300"),
        "/v2/versions/loader/26.3/0.20.1/profile/json" => {
            Response::json(FABRIC_PROFILE).header("Cache-Control", "max-age=300")
        }
        _ => Response::new(404),
    })
    .await;
    let db = Database::open_in_memory().unwrap();
    let online = fabric_client(&db, &server, 2);
    online.profile("26.3", "0.20.1").await.unwrap();
    assert_eq!(server.request_count(), 2);

    let offline = FabricMetadata::new(
        db,
        FabricConfig {
            base_url: server.url(""),
            cache_ttl: Duration::from_secs(300),
            offline: true,
            http: http(2),
        },
    )
    .unwrap();
    assert!(offline.offline());
    let profile = offline.profile("26.3", "0.20.1").await.unwrap();
    assert_eq!(profile.id, "fabric-loader-0.20.1-26.3");
    assert_eq!(server.request_count(), 2);
}

#[tokio::test]
async fn quilt_installer_list_parses_over_http() {
    let server = TestServer::start(|request| match request.path.as_str() {
        "/v3/versions/installer" => Response::json(QUILT_INSTALLER),
        _ => Response::new(404),
    })
    .await;
    let db = Database::open_in_memory().unwrap();
    let metadata = quilt_client(&db, &server, 2);
    let installers = metadata.installer_versions().await.unwrap();
    assert_eq!(installers[0].version, "0.15.1");
    assert_eq!(
        installers[0].hashes.sha512.as_deref(),
        Some(
            "f001e6e5ee5bed04e8f51a5519fae03874ecf8c7ece0db390896b5a6ea5fdb4a5b43abd77d0c6be5902d846d90cf032167d86af09253e3965be6480181fe07eb"
        )
    );
}
