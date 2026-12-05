//! HTTP + cache integration against a real local HTTP server.
//!
//! The server is scripted but the client, conditional GET, retry loop and SQLite cache are the
//! production code paths.

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use launcher_db::Database;
use launcher_metadata::{
    AssetIndexRef, HttpConfig, MetadataError, MojangConfig, MojangMetadata, RetryConfig, VersionId,
};
use support::{Response, TestServer};

const MANIFEST: &str = include_str!("fixtures/version_manifest.json");
const VERSION_26_3: &str = include_str!("fixtures/version_26_3.json");
const ASSETS_26: &str = include_str!("fixtures/asset_index_26.json");

fn config(manifest_url: String, attempts: u32, max_body_bytes: usize) -> MojangConfig {
    MojangConfig {
        manifest_url,
        cache_ttl: Duration::from_secs(300),
        offline: false,
        http: HttpConfig {
            retry: RetryConfig {
                max_attempts: attempts,
                base_delay: Duration::from_millis(2),
                max_delay: Duration::from_millis(20),
            },
            max_body_bytes,
            ..HttpConfig::default()
        },
    }
}

fn client(db: &Database, server: &TestServer, attempts: u32) -> MojangMetadata {
    MojangMetadata::new(
        db.clone(),
        config(server.url("/manifest"), attempts, 64 * 1024 * 1024),
    )
    .unwrap()
}

#[tokio::test]
async fn conditional_get_sends_validators_and_304_extends_freshness() {
    let body = MANIFEST.to_owned();
    let server = TestServer::start(move |request| {
        let validator = request.headers.get("if-none-match").map(String::as_str);
        if validator == Some("\"manifest-v1\"") {
            Response::new(304)
                .header("ETag", "\"manifest-v1\"")
                .header("cache-control", "max-age=300")
        } else {
            Response::json(&body)
                .header("ETag", "\"manifest-v1\"")
                .header("Last-Modified", "Thu, 03 Dec 2026 12:35:52 GMT")
                .header("Cache-Control", "max-age=0")
        }
    })
    .await;
    let db = Database::open_in_memory().unwrap();
    let metadata = client(&db, &server, 2);

    let first = metadata.manifest().await.unwrap();
    let second = metadata.manifest().await.unwrap();
    assert_eq!(first.latest.release, second.latest.release);

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1].headers.get("if-none-match").map(String::as_str),
        Some("\"manifest-v1\"")
    );
    assert_eq!(
        requests[1]
            .headers
            .get("if-modified-since")
            .map(String::as_str),
        Some("Thu, 03 Dec 2026 12:35:52 GMT")
    );

    // the 304 carried max-age=300, so a third read must not touch the network
    metadata.manifest().await.unwrap();
    assert_eq!(server.request_count(), 2);
}

#[tokio::test]
async fn offline_mode_reads_the_persisted_cache() {
    let body = MANIFEST.to_owned();
    let server = TestServer::start(move |_| {
        Response::json(&body)
            .header("ETag", "\"v1\"")
            .header("Cache-Control", "max-age=300")
    })
    .await;
    let db = Database::open_in_memory().unwrap();
    let online = client(&db, &server, 2);
    online.manifest().await.unwrap();

    let mut offline_config = config(server.url("/manifest"), 2, 64 * 1024 * 1024);
    offline_config.offline = true;
    let offline = MojangMetadata::new(db, offline_config).unwrap();
    assert!(offline.offline());
    let manifest = offline.manifest().await.unwrap();
    assert_eq!(manifest.latest.release, VersionId::new("26.3").unwrap());
    assert_eq!(server.request_count(), 1);
}

#[tokio::test]
async fn offline_without_a_cache_hit_is_typed() {
    let server = TestServer::start(|_| Response::json("{}")).await;
    let db = Database::open_in_memory().unwrap();
    let mut offline_config = config(server.url("/manifest"), 2, 64 * 1024 * 1024);
    offline_config.offline = true;
    let offline = MojangMetadata::new(db, offline_config).unwrap();
    assert!(matches!(
        offline.manifest().await,
        Err(MetadataError::Offline { .. })
    ));
    assert_eq!(server.request_count(), 0);
}

#[tokio::test]
async fn stale_body_is_served_when_the_server_keeps_failing() {
    let body = MANIFEST.to_owned();
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_handler = calls.clone();
    let server = TestServer::start(move |_| {
        let call = calls_for_handler.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            Response::json(&body).header("Cache-Control", "max-age=0")
        } else {
            Response::new(500)
        }
    })
    .await;
    let db = Database::open_in_memory().unwrap();
    let metadata = client(&db, &server, 2);

    let first = metadata.manifest().await.unwrap();
    let stale = metadata.manifest().await.unwrap();
    assert_eq!(first.latest.release, stale.latest.release);
    // one initial fetch plus two failed attempts inside the retry budget
    assert_eq!(server.request_count(), 3);
}

#[tokio::test]
async fn retry_after_429_then_success() {
    let body = MANIFEST.to_owned();
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_handler = calls.clone();
    let server = TestServer::start(move |_| {
        if calls_for_handler.fetch_add(1, Ordering::SeqCst) == 0 {
            Response::new(429).header("Retry-After", "0")
        } else {
            Response::json(&body).header("Cache-Control", "max-age=300")
        }
    })
    .await;
    let db = Database::open_in_memory().unwrap();
    let metadata = client(&db, &server, 3);
    let manifest = metadata.manifest().await.unwrap();
    assert_eq!(manifest.latest.release, VersionId::new("26.3").unwrap());
    assert_eq!(server.request_count(), 2);
}

#[tokio::test]
async fn exhausted_429_is_a_rate_limit_error() {
    let server = TestServer::start(|_| Response::new(429).header("Retry-After", "0")).await;
    let db = Database::open_in_memory().unwrap();
    let metadata = client(&db, &server, 2);
    assert!(matches!(
        metadata.manifest().await,
        Err(MetadataError::RateLimited { .. })
    ));
    assert_eq!(server.request_count(), 2);
}

#[tokio::test]
async fn exhausted_5xx_is_an_http_status_error() {
    let server = TestServer::start(|_| Response::new(500)).await;
    let db = Database::open_in_memory().unwrap();
    let metadata = client(&db, &server, 2);
    assert!(matches!(
        metadata.manifest().await,
        Err(MetadataError::HttpStatus { status: 500, .. })
    ));
    assert_eq!(server.request_count(), 2);
}

#[tokio::test]
async fn not_found_is_not_retried() {
    let server = TestServer::start(|_| Response::new(404)).await;
    let db = Database::open_in_memory().unwrap();
    let metadata = client(&db, &server, 4);
    assert!(matches!(
        metadata.manifest().await,
        Err(MetadataError::NotFound { .. })
    ));
    assert_eq!(server.request_count(), 1);
}

#[tokio::test]
async fn malformed_json_is_a_parse_error_and_is_not_cached() {
    let server = TestServer::start(|_| {
        Response::json("{ this is not json").header("Cache-Control", "max-age=300")
    })
    .await;
    let db = Database::open_in_memory().unwrap();
    let metadata = client(&db, &server, 2);
    assert!(matches!(
        metadata.manifest().await,
        Err(MetadataError::Parse { .. })
    ));
    assert_eq!(server.request_count(), 1);
    assert_eq!(db.metadata_cache().count().await.unwrap(), 0);
}

#[tokio::test]
async fn oversized_bodies_are_refused_before_parsing() {
    let server = TestServer::start(|_| Response::json(MANIFEST)).await;
    let db = Database::open_in_memory().unwrap();
    let metadata = MojangMetadata::new(db, config(server.url("/manifest"), 2, 32)).unwrap();
    assert!(matches!(
        metadata.manifest().await,
        Err(MetadataError::BodyTooLarge { .. })
    ));
    assert_eq!(server.request_count(), 1);
}

#[tokio::test]
async fn version_fetch_takes_the_url_from_the_manifest() {
    let server = TestServer::start(|request| match request.path.as_str() {
        "/manifest" => {
            let host = request
                .headers
                .get("host")
                .cloned()
                .unwrap_or_else(|| "127.0.0.1".to_owned());
            let manifest = format!(
                r#"{{"latest":{{"release":"26.3","snapshot":"26.3"}},"versions":[{{"id":"26.3","type":"release","url":"http://{host}/versions/26.3.json","time":"2026-11-24T10:31:42+00:00","releaseTime":"2026-11-24T10:29:10+00:00","sha1":"11223344556677889900aabbccddeeff00112233","complianceLevel":1}}]}}"#
            );
            Response::json(&manifest).header("Cache-Control", "max-age=300")
        }
        "/versions/26.3.json" => {
            Response::json(VERSION_26_3).header("Cache-Control", "max-age=300")
        }
        _ => Response::new(404),
    })
    .await;
    let db = Database::open_in_memory().unwrap();
    let metadata = client(&db, &server, 2);
    let version = metadata
        .version(&VersionId::new("26.3").unwrap())
        .await
        .unwrap();
    assert_eq!(version.id, VersionId::new("26.3").unwrap());
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].path, "/manifest");
    assert_eq!(requests[1].path, "/versions/26.3.json");
}

#[tokio::test]
async fn unknown_version_does_not_fetch_anything_else() {
    let server = TestServer::start(|_| Response::json(MANIFEST)).await;
    let db = Database::open_in_memory().unwrap();
    let metadata = client(&db, &server, 2);
    assert!(matches!(
        metadata
            .version(&VersionId::new("does-not-exist").unwrap())
            .await,
        Err(MetadataError::UnknownVersion { .. })
    ));
    assert_eq!(server.request_count(), 1);
}

#[tokio::test]
async fn asset_index_fetch_and_parse() {
    let server = TestServer::start(|request| {
        if request.path == "/assets/26.json" {
            Response::json(ASSETS_26).header("Cache-Control", "max-age=300")
        } else {
            Response::new(404)
        }
    })
    .await;
    let db = Database::open_in_memory().unwrap();
    let metadata =
        MojangMetadata::new(db, config(server.url("/manifest"), 2, 64 * 1024 * 1024)).unwrap();
    let reference = AssetIndexRef {
        id: "26".to_owned(),
        sha1: None,
        size: None,
        total_size: None,
        url: server.url("/assets/26.json"),
    };
    let index = metadata.asset_index(&reference).await.unwrap();
    assert_eq!(index.objects.len(), 4);
    assert_eq!(server.request_count(), 1);
}
