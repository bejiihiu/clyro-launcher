//! End-to-end provider tests against a local HTTP origin.
//!
//! No real network is used. The local server speaks real HTTP/1.1, so reqwest,
//! the retry loop, conditional GETs and multipart encoding all run for real.

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use credential_store::{CredentialId, CredentialStore, MemoryStore, Secret};
use launcher_utils::{HashAlgorithm, RetryPolicy};
use pack_core::{ArtifactSource, LoaderType, ReleaseChannel, Side};
use pack_resolver::{
    ContentProvider, ProjectType, ProviderDependencyKind, ProviderError, ProviderRegistry,
    SearchQuery, VersionQuery,
};
use provider_modrinth::{
    ModrinthClient, ModrinthConfig, ModrinthError, ModrinthProvider, PublishClient, PublishFile,
    PublishVersionRequest, register_modrinth,
};
use support::{Request, Response, TestServer};
use url::Url;

const PROJECT_ID: &str = "AABBCCDD";
const VERSION_ID: &str = "VER1";
const SHA1: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SHA512: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn config(server: &TestServer) -> ModrinthConfig {
    ModrinthConfig {
        base_url: server.url("/v2/"),
        requests_per_second: None,
        retry: RetryPolicy {
            max_attempts: 3,
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(5),
            jitter: false,
        },
        // most tests only exercise the HTTP path; the cache tests opt in below
        cache_root: None,
        ..ModrinthConfig::default()
    }
}

fn cached_config(server: &TestServer, root: &std::path::Path) -> ModrinthConfig {
    ModrinthConfig {
        cache_root: Some(root.to_path_buf()),
        ..config(server)
    }
}

fn client(server: &TestServer) -> ModrinthClient {
    ModrinthClient::new(config(server)).expect("client")
}

fn project_json() -> String {
    r#"{
        "id": "AABBCCDD",
        "slug": "sodium",
        "title": "Sodium",
        "description": "Fast renderer",
        "body": "long text",
        "project_type": "mod",
        "categories": ["optimization", "fabric"],
        "additional_categories": [],
        "environment": ["client_and_server"],
        "game_versions": ["1.21.1", "1.20.1"],
        "loaders": ["fabric", "neoforge"],
        "license": {"id": "LGPL-3.0-only", "name": "LGPL", "url": null},
        "versions": ["VER1"],
        "downloads": 100,
        "followers": 5,
        "icon_url": null,
        "source_url": null,
        "issues_url": null,
        "wiki_url": null,
        "discord_url": null
    }"#
    .to_owned()
}

fn version_json() -> String {
    format!(
        r#"{{
            "id": "VER1",
            "project_id": "AABBCCDD",
            "author_id": "USER1",
            "name": "Sodium 0.6",
            "version_number": "0.6.0",
            "changelog": null,
            "date_published": "2026-01-01T00:00:00Z",
            "downloads": 10,
            "version_type": "release",
            "status": "listed",
            "featured": true,
            "game_versions": ["1.21.1"],
            "loaders": ["fabric"],
            "environment": "client_only",
            "files": [
                {{
                    "hashes": {{"sha1": "{SHA1}", "sha512": "{SHA512}"}},
                    "url": "https://cdn.modrinth.com/data/AABBCCDD/versions/VER1/sodium.jar",
                    "filename": "sodium.jar",
                    "primary": true,
                    "size": 1234,
                    "file_type": null
                }},
                {{
                    "hashes": {{"sha1": "cccccccccccccccccccccccccccccccccccccccc"}},
                    "url": "https://cdn.modrinth.com/data/AABBCCDD/versions/VER1/sodium-sources.jar",
                    "filename": "sodium-sources.jar",
                    "primary": false,
                    "size": 99,
                    "file_type": "sources-jar"
                }}
            ],
            "dependencies": [
                {{"version_id": "DEPVER", "project_id": "DEPPROJ", "file_name": "fabric-api.jar", "dependency_type": "required"}},
                {{"version_id": null, "project_id": "OPT", "file_name": null, "dependency_type": "optional"}},
                {{"version_id": null, "project_id": "BAD", "file_name": null, "dependency_type": "incompatible"}},
                {{"version_id": null, "project_id": null, "file_name": "embedded.jar", "dependency_type": "embedded"}}
            ]
        }}"#
    )
}

fn search_json() -> String {
    r#"{
        "hits": [{
            "project_id": "AABBCCDD",
            "project_type": "mod",
            "slug": "sodium",
            "title": "Sodium",
            "description": "Fast renderer",
            "author": "jellysquid",
            "categories": ["optimization", "fabric", "neoforge"],
            "display_categories": ["optimization", "fabric"],
            "versions": ["1.21.1"],
            "downloads": 100,
            "follows": 5,
            "icon_url": null,
            "date_created": "2020-01-01T00:00:00Z",
            "date_modified": "2026-01-01T00:00:00Z",
            "latest_version": "VER1",
            "license": "LGPL-3.0-only",
            "environment": ["client_and_server"]
        }],
        "offset": 0,
        "limit": 20,
        "total_hits": 1
    }"#
    .to_owned()
}

fn query_pairs(request: &Request) -> Vec<(String, String)> {
    let url = Url::parse(&format!("http://example.test{}", request.path)).expect("request url");
    url.query_pairs()
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect()
}

#[tokio::test]
async fn search_sends_facets_and_maps_hits() {
    let server = TestServer::start(|request| {
        assert_eq!(request.method, "GET");
        assert_eq!(request.path.split('?').next(), Some("/v2/search"));
        Response::json(&search_json())
    })
    .await;
    let provider = ModrinthProvider::new(client(&server)).expect("provider");
    let results = provider
        .search(&SearchQuery {
            text: "sodium".into(),
            game_version: Some("1.21.1".into()),
            loader: Some(LoaderType::Fabric),
            project_type: Some(ProjectType::Mod),
            limit: 20,
        })
        .await
        .expect("search");

    let request = &server.requests()[0];
    let pairs = query_pairs(request);
    assert!(pairs.contains(&("query".into(), "sodium".into())));
    assert!(pairs.contains(&(
        "facets".into(),
        r#"[["project_type:mod"],["versions:1.21.1"],["categories:fabric"]]"#.into()
    )));
    assert!(pairs.contains(&("index".into(), "relevance".into())));
    assert!(pairs.contains(&("offset".into(), "0".into())));
    assert!(pairs.contains(&("limit".into(), "20".into())));

    assert_eq!(results.len(), 1);
    let hit = &results[0];
    assert_eq!(hit.project_id, PROJECT_ID);
    assert_eq!(hit.title, "Sodium");
    assert_eq!(hit.authors, ["jellysquid"]);
    assert_eq!(hit.license.as_deref(), Some("LGPL-3.0-only"));
    assert_eq!(hit.game_versions, ["1.21.1"]);
    assert_eq!(hit.loaders, [LoaderType::Fabric, LoaderType::NeoForge]);
}

#[tokio::test]
async fn project_fetch_maps_metadata() {
    let server = TestServer::start(|request| {
        assert_eq!(request.path.split('?').next(), Some("/v2/project/sodium"));
        Response::json(&project_json())
    })
    .await;
    let provider = ModrinthProvider::new(client(&server)).expect("provider");
    let project = provider.project("sodium").await.expect("project");

    assert_eq!(project.project_id, PROJECT_ID);
    assert_eq!(project.slug.as_deref(), Some("sodium"));
    assert_eq!(project.project_type, ProjectType::Mod);
    assert_eq!(project.license.as_deref(), Some("LGPL-3.0-only"));
    assert_eq!(project.game_versions, ["1.21.1", "1.20.1"]);
    assert_eq!(project.loaders, [LoaderType::Fabric, LoaderType::NeoForge]);
    assert_eq!(
        project.project_url.as_deref(),
        Some("https://modrinth.com/mod/sodium")
    );
}

#[tokio::test]
async fn versions_map_channels_and_every_dependency_kind() {
    let server = TestServer::start(|request| {
        assert_eq!(
            request.path.split('?').next(),
            Some("/v2/project/AABBCCDD/version")
        );
        Response::json(&format!("[{}]", version_json()))
    })
    .await;
    let provider = ModrinthProvider::new(client(&server)).expect("provider");
    let versions = provider
        .versions(&VersionQuery {
            project_id: PROJECT_ID.into(),
            game_version: Some("1.21.1".into()),
            loader: Some(LoaderType::Fabric),
        })
        .await
        .expect("versions");

    let pairs = query_pairs(&server.requests()[0]);
    assert!(pairs.contains(&("loaders".into(), r#"["fabric"]"#.into())));
    assert!(pairs.contains(&("game_versions".into(), r#"["1.21.1"]"#.into())));
    assert!(pairs.contains(&("include_changelog".into(), "false".into())));

    assert_eq!(versions.len(), 1);
    let version = &versions[0];
    assert_eq!(version.version_id, VERSION_ID);
    assert_eq!(version.channel, ReleaseChannel::Stable);
    assert_eq!(version.loaders, [LoaderType::Fabric]);
    let kinds: Vec<_> = version
        .dependencies
        .iter()
        .map(|dependency| dependency.kind)
        .collect();
    assert_eq!(
        kinds,
        [
            ProviderDependencyKind::Required,
            ProviderDependencyKind::Optional,
            ProviderDependencyKind::Incompatible,
            ProviderDependencyKind::Embedded,
        ]
    );
    assert_eq!(version.files.len(), 2);
    assert_eq!(version.files[0].file_id, "sodium.jar");
    assert_eq!(version.files[0].size, 1234);
    assert_eq!(version.files[0].hashes.sha1.as_deref(), Some(SHA1));
    assert!(version.files[0].primary);
}

#[tokio::test]
async fn resolve_file_returns_checksums_and_side() {
    let server = TestServer::start(|request| match request.path.split('?').next() {
        Some("/v2/version/VER1") => Response::json(&version_json()),
        Some("/v2/project/AABBCCDD") => Response::json(&project_json()),
        other => panic!("unexpected path {other:?}"),
    })
    .await;
    let provider = ModrinthProvider::new(client(&server)).expect("provider");

    let file = provider
        .resolve_file(&ArtifactSource::Modrinth {
            project_id: "sodium".into(),
            version_id: VERSION_ID.into(),
            file_id: "sodium.jar".into(),
        })
        .await
        .expect("resolve");

    assert_eq!(file.provider.as_str(), "modrinth");
    assert_eq!(file.project.project_id, PROJECT_ID);
    assert_eq!(file.version.version_id, VERSION_ID);
    assert_eq!(file.version.channel, ReleaseChannel::Stable);
    assert_eq!(file.file_id, "sodium.jar");
    assert_eq!(file.filename, "sodium.jar");
    assert_eq!(file.size, 1234);
    assert_eq!(file.hashes.sha1.as_deref(), Some(SHA1));
    assert_eq!(file.hashes.sha512.as_deref(), Some(SHA512));
    assert!(file.distribution_allowed);
    assert_eq!(file.side, Side::Client);
    assert_eq!(
        file.url.as_deref(),
        Some("https://cdn.modrinth.com/data/AABBCCDD/versions/VER1/sodium.jar")
    );
}

#[tokio::test]
async fn resolve_file_can_match_a_hash_or_url_segment() {
    let server = TestServer::start(|request| match request.path.split('?').next() {
        Some("/v2/version/VER1") => Response::json(&version_json()),
        Some("/v2/project/AABBCCDD") => Response::json(&project_json()),
        other => panic!("unexpected path {other:?}"),
    })
    .await;
    let provider = ModrinthProvider::new(client(&server)).expect("provider");

    for (selector, expected) in [
        (SHA1, "sodium.jar"),
        ("sodium-sources.jar", "sodium-sources.jar"),
        ("", "sodium.jar"),
    ] {
        let file = provider
            .resolve_file(&ArtifactSource::Modrinth {
                project_id: PROJECT_ID.into(),
                version_id: VERSION_ID.into(),
                file_id: selector.into(),
            })
            .await
            .expect("resolve");
        assert_eq!(file.filename, expected);
    }
}

#[tokio::test]
async fn hash_lookup_batches_hashes_and_validates_the_body() {
    let server = TestServer::start(|request| {
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/v2/version_files");
        let body: serde_json::Value = serde_json::from_slice(&request.body).expect("json body");
        assert_eq!(body["algorithm"], "sha1");
        assert_eq!(body["hashes"][0], SHA1);
        Response::json(&format!(r#"{{"{SHA1}": {}}}"#, version_json()))
    })
    .await;
    let client = client(&server);
    let found = client
        .versions_for_hashes(&[SHA1.to_owned()], HashAlgorithm::Sha1)
        .await
        .expect("hash lookup");
    assert_eq!(found.len(), 1);
    assert_eq!(found[SHA1].id, VERSION_ID);
}

#[tokio::test]
async fn single_hash_lookup_uses_the_query_parameter() {
    let server = TestServer::start(|request| {
        let expected = format!("/v2/version_file/{SHA1}");
        assert_eq!(request.path.split('?').next(), Some(expected.as_str()));
        Response::json(&version_json())
    })
    .await;
    let client = client(&server);
    let found = client
        .version_for_hash(SHA1, HashAlgorithm::Sha1)
        .await
        .expect("version");
    assert_eq!(found.id, VERSION_ID);
    let pairs = query_pairs(&server.requests()[0]);
    assert!(pairs.contains(&("algorithm".into(), "sha1".into())));
}

#[tokio::test]
async fn not_found_keeps_kind_and_id() {
    let server = TestServer::start(|_| Response::new(404)).await;
    let provider = ModrinthProvider::new(client(&server)).expect("provider");
    let error = provider.project("missing").await.expect_err("404");
    match error {
        ProviderError::NotFound { provider, kind, id } => {
            assert_eq!(provider, "modrinth");
            assert_eq!(kind, "project");
            assert_eq!(id, "missing");
        }
        other => panic!("expected NotFound, got {other:?}"),
    }
}

#[tokio::test]
async fn rate_limit_is_retried_with_retry_after() {
    let calls = Arc::new(AtomicUsize::new(0));
    let handler_calls = Arc::clone(&calls);
    let server = TestServer::start(move |request| {
        assert_eq!(request.path.split('?').next(), Some("/v2/project/sodium"));
        if handler_calls.fetch_add(1, Ordering::SeqCst) == 0 {
            Response::new(429).header("Retry-After", "0")
        } else {
            Response::json(&project_json())
        }
    })
    .await;
    let client = client(&server);
    let project = client
        .project("sodium")
        .await
        .expect("second attempt succeeds");
    assert_eq!(project.id, PROJECT_ID);
    assert_eq!(server.request_count(), 2);
}

#[tokio::test]
async fn server_error_is_retried() {
    let calls = Arc::new(AtomicUsize::new(0));
    let handler_calls = Arc::clone(&calls);
    let server = TestServer::start(move |_| {
        if handler_calls.fetch_add(1, Ordering::SeqCst) == 0 {
            Response::new(503)
        } else {
            Response::json(&project_json())
        }
    })
    .await;
    let client = client(&server);
    let project = client.project("sodium").await.expect("retry");
    assert_eq!(project.id, PROJECT_ID);
    assert_eq!(server.request_count(), 2);
}

#[tokio::test]
async fn etag_304_reuses_the_cached_body() {
    let cache = tempfile::tempdir().expect("cache root");
    let server = TestServer::start(|request| {
        if request.headers.get("if-none-match").map(String::as_str) == Some("\"v1\"") {
            Response::new(304).header("ETag", "\"v1\"")
        } else {
            Response::json(&project_json()).header("ETag", "\"v1\"")
        }
    })
    .await;
    let client = ModrinthClient::new(cached_config(&server, cache.path())).expect("client");
    let first = client.project("sodium").await.expect("first");
    let second = client.project("sodium").await.expect("second");
    assert_eq!(first.id, PROJECT_ID);
    assert_eq!(second.id, PROJECT_ID);
    assert_eq!(server.request_count(), 2);
    let requests = server.requests();
    assert!(
        requests[1]
            .headers
            .get("if-none-match")
            .is_some_and(|value| value == "\"v1\"")
    );
}

#[tokio::test]
async fn provider_cache_evicts_at_the_configured_capacity() {
    let cache = tempfile::tempdir().expect("cache root");
    let server =
        TestServer::start(|_| Response::json(&project_json()).header("ETag", "\"v1\"")).await;
    let mut config = cached_config(&server, cache.path());
    config.cache_capacity = 1;
    let client = ModrinthClient::new(config).expect("client");

    client.project("sodium").await.expect("first");
    client.project("lithium").await.expect("second");
    client.project("sodium").await.expect("third");

    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert!(
        !requests[2].headers.contains_key("if-none-match"),
        "the first entry must have been evicted by the one-entry quota"
    );
}

#[tokio::test]
async fn provider_cache_ttl_forces_revalidation() {
    let cache = tempfile::tempdir().expect("cache root");
    let server =
        TestServer::start(|_| Response::json(&project_json()).header("ETag", "\"v1\"")).await;
    let mut config = cached_config(&server, cache.path());
    config.cache_ttl = Duration::ZERO;
    let client = ModrinthClient::new(config).expect("client");

    client.project("sodium").await.expect("first");
    client.project("sodium").await.expect("second");

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        !requests[1].headers.contains_key("if-none-match"),
        "a zero TTL entry is never reused"
    );
}

#[tokio::test]
async fn oversized_body_is_a_typed_error() {
    let server = TestServer::start(|_| Response::json(&project_json())).await;
    let mut config = config(&server);
    config.max_body_bytes = 32;
    let client = ModrinthClient::new(config).expect("client");
    let error = client.project("sodium").await.expect_err("too large");
    match error {
        ModrinthError::BodyTooLarge { size, limit, .. } => {
            assert!(size > 32);
            assert_eq!(limit, 32);
        }
        other => panic!("expected BodyTooLarge, got {other:?}"),
    }
}

#[tokio::test]
async fn invalid_json_is_a_typed_parse_error() {
    let server = TestServer::start(|_| Response::json(r#"{"id":"#)).await;
    let client = client(&server);
    let error = client.project("sodium").await.expect_err("invalid json");
    assert!(matches!(error, ModrinthError::Parse { .. }));
}

#[tokio::test]
async fn tags_are_fetched() {
    let server = TestServer::start(|request| match request.path.as_str() {
        "/v2/tag/game_version" => Response::json(
            r#"[{"version":"1.21.1","version_type":"release","date":"2024-08-08T00:00:00Z","major":true}]"#,
        ),
        "/v2/tag/category" => Response::json(
            r#"[{"name":"optimization","project_type":"mod","header":"categories","icon":"gauge"}]"#,
        ),
        other => panic!("unexpected path {other:?}"),
    })
    .await;
    let client = client(&server);
    let versions = client.game_versions().await.expect("game versions");
    assert_eq!(versions[0].version, "1.21.1");
    let categories = client.categories().await.expect("categories");
    assert_eq!(categories[0].name, "optimization");
}

#[tokio::test]
async fn publish_sends_bare_token_and_multipart_payload() {
    let server = TestServer::start(|request| {
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/v2/version");
        assert_eq!(
            request.headers.get("authorization").map(String::as_str),
            Some("pat-abc")
        );
        assert!(
            request
                .headers
                .get("content-type")
                .is_some_and(|value| value.starts_with("multipart/form-data; boundary="))
        );
        let body = request.text();
        assert!(body.contains("name=\"data\""));
        assert!(body.contains("\"project_id\":\"AABBCCDD\""));
        assert!(body.contains("\"file_parts\":[\"file\"]"));
        assert!(body.contains("filename=\"mod.jar\""));
        assert!(body.contains("JARBYTES"));
        assert!(!body.contains("Bearer"));
        Response::json(&version_json())
    })
    .await;

    let store = Arc::new(MemoryStore::new());
    let credential_id = CredentialId::api_key("modrinth").expect("credential id");
    store
        .set(&credential_id, Secret::new("pat-abc"))
        .await
        .expect("store token");
    let publish = PublishClient::new(client(&server), store).expect("publish client");

    let mut request = PublishVersionRequest::new(PROJECT_ID, "Sodium 0.6", "0.6.0");
    request.game_versions.push("1.21.1".into());
    request.loaders.push("fabric".into());
    let file = PublishFile::new("file", "mod.jar", b"JARBYTES".to_vec())
        .with_mime("application/java-archive");

    let version = publish.publish(&request, &[file]).await.expect("publish");
    assert_eq!(version.id, VERSION_ID);
    assert_eq!(server.request_count(), 1);
}

#[tokio::test]
async fn publish_401_maps_to_auth_required() {
    let server = TestServer::start(|_| Response::new(401)).await;
    let store = Arc::new(MemoryStore::new());
    let credential_id = CredentialId::api_key("modrinth").expect("credential id");
    store
        .set(&credential_id, Secret::new("pat-abc"))
        .await
        .expect("store token");
    let publish = PublishClient::new(client(&server), store).expect("publish client");

    let mut request = PublishVersionRequest::new(PROJECT_ID, "Sodium 0.6", "0.6.0");
    request.game_versions.push("1.21.1".into());
    request.loaders.push("fabric".into());
    let error = publish
        .publish(
            &request,
            &[PublishFile::new("file", "mod.jar", vec![1, 2, 3])],
        )
        .await
        .expect_err("401");
    assert!(matches!(error, ModrinthError::AuthRequired { .. }));
    assert_eq!(server.request_count(), 1);
}

#[tokio::test]
async fn provider_registers_once() {
    let server = TestServer::start(|_| Response::json(&project_json())).await;
    let mut registry = ProviderRegistry::new();
    register_modrinth(&mut registry, client(&server)).expect("register");
    assert!(registry.contains("modrinth"));
    let error = register_modrinth(&mut registry, client(&server)).expect_err("duplicate");
    assert!(matches!(error, ModrinthError::Registration { .. }));
}

#[tokio::test]
async fn missing_download_url_is_distribution_denied() {
    let version = version_json().replace(
        "https://cdn.modrinth.com/data/AABBCCDD/versions/VER1/sodium.jar",
        "",
    );
    let server = TestServer::start(move |request| match request.path.split('?').next() {
        Some("/v2/version/VER1") => Response::json(&version),
        Some("/v2/project/AABBCCDD") => Response::json(&project_json()),
        other => panic!("unexpected path {other:?}"),
    })
    .await;
    let provider = ModrinthProvider::new(client(&server)).expect("provider");
    let error = provider
        .resolve_file(&ArtifactSource::Modrinth {
            project_id: PROJECT_ID.into(),
            version_id: VERSION_ID.into(),
            file_id: "sodium.jar".into(),
        })
        .await
        .expect_err("no url");
    assert!(matches!(error, ProviderError::DistributionDenied { .. }));
}
