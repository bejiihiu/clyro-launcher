//! End-to-end CurseForge provider tests against a local HTTP origin.
//!
//! No real network is used. The local server speaks real HTTP/1.1, so reqwest,
//! the retry loop, the credential header and JSON parsing all run for real.

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use credential_store::{CredentialId, CredentialStore, MemoryStore, Secret};
use launcher_utils::RetryPolicy;
use pack_core::ArtifactSource;
use pack_resolver::{
    ContentProvider, ProjectType, ProviderDependencyKind, ProviderError, SearchQuery, VersionQuery,
};
use provider_curseforge::{
    ClassIds, CurseForgeClient, CurseForgeConfig, CurseForgeError, CurseForgeProvider, SearchPage,
};
use support::{Request, Response, TestServer};

const PROJECT_ID: u64 = 123;
const FILE_ID: u64 = 456;
const API_KEY: &str = "cf-secret-key-that-must-not-print";

fn config(server: &TestServer) -> CurseForgeConfig {
    CurseForgeConfig {
        base_url: server.url("/v1/"),
        game_id: Some(432),
        class_ids: ClassIds {
            mods: Some(6),
            modpacks: Some(4471),
            resource_packs: Some(12),
            shaders: Some(6552),
            datapacks: Some(6945),
        },
        retry: RetryPolicy {
            max_attempts: 3,
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(5),
            jitter: false,
        },
        ..CurseForgeConfig::default()
    }
}

async fn store_with_key() -> (Arc<MemoryStore>, Arc<dyn CredentialStore>) {
    let store = Arc::new(MemoryStore::new());
    let id = CredentialId::api_key("curseforge").expect("id");
    store
        .set(&id, Secret::new(API_KEY))
        .await
        .expect("store key");
    (store.clone(), store)
}

async fn provider(server: &TestServer) -> (CurseForgeProvider, Arc<MemoryStore>) {
    let (store, credentials) = store_with_key().await;
    let client = CurseForgeClient::new(config(server), credentials).expect("client");
    (CurseForgeProvider::new(client).expect("provider"), store)
}

fn project_json(allow: &str) -> String {
    format!(
        r#"{{
            "id": {PROJECT_ID},
            "gameId": 432,
            "name": "JEI",
            "slug": "jei",
            "links": {{
                "websiteUrl": "https://www.curseforge.com/minecraft/mc-mods/jei",
                "wikiUrl": null,
                "issuesUrl": null,
                "sourceUrl": null
            }},
            "summary": "Item and recipe viewer",
            "status": 4,
            "downloadCount": 1000,
            "isFeatured": false,
            "primaryCategoryId": 423,
            "categories": [],
            "classId": 6,
            "authors": [{{"id": 1, "name": "mezz", "url": ""}}],
            "mainFileId": {FILE_ID},
            "latestFiles": [],
            "latestFilesIndexes": [
                {{"gameVersion": "1.20.1", "fileId": {FILE_ID}, "filename": "jei.jar", "releaseType": 1, "gameVersionTypeId": null, "modLoader": 1}}
            ],
            "dateCreated": "2020-01-01T00:00:00Z",
            "dateModified": "2026-01-01T00:00:00Z",
            "dateReleased": "2026-01-01T00:00:00Z",
            "allowModDistribution": {allow},
            "isAvailable": true,
            "thumbsUpCount": 0
        }}"#
    )
}

fn file_json(download_url: Option<&str>) -> String {
    let download = match download_url {
        Some(url) => format!("\"{url}\""),
        None => "null".to_owned(),
    };
    format!(
        r#"{{
            "id": {FILE_ID},
            "gameId": 432,
            "modId": {PROJECT_ID},
            "isAvailable": true,
            "displayName": "JEI 1.0",
            "fileName": "jei-1.20.1.jar",
            "releaseType": 1,
            "fileStatus": 4,
            "hashes": [
                {{"value": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "algo": 1}},
                {{"value": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "algo": 2}}
            ],
            "fileDate": "2026-01-01T00:00:00Z",
            "fileLength": 12345,
            "downloadCount": 50,
            "downloadUrl": {download},
            "gameVersions": ["1.20.1", "Forge", "Client"],
            "dependencies": [
                {{"modId": 789, "relationType": 3}},
                {{"modId": 790, "relationType": 2}}
            ],
            "fileFingerprint": 42,
            "isServerPack": false,
            "serverPackFileId": null,
            "isEarlyAccessContent": false
        }}"#
    )
}

fn search_json() -> String {
    format!(
        r#"{{"data":[{}],"pagination":{{"index":0,"pageSize":10,"resultCount":1,"totalCount":1}}}}"#,
        project_json("true")
    )
}

fn files_json(download_url: Option<&str>) -> String {
    format!(
        r#"{{"data":[{}],"pagination":{{"index":0,"pageSize":50,"resultCount":1,"totalCount":1}}}}"#,
        file_json(download_url)
    )
}

fn route(req: &Request, project: &str, file: &str) -> Response {
    let path = req.path.split('?').next().unwrap_or_default();
    match (req.method.as_str(), path) {
        ("GET", "/v1/mods/search") => Response::json(&search_json()),
        ("GET", "/v1/mods/123") => Response::json(&format!(r#"{{"data":{project}}}"#)),
        ("GET", "/v1/mods/123/files") => Response::json(&files_json(Some(
            "https://edge.forgecdn.net/files/456/jei.jar",
        ))),
        ("GET", "/v1/mods/123/files/456/download-url") => {
            Response::json(r#"{"data":"https://edge.forgecdn.net/files/456/jei.jar"}"#)
        }
        ("GET", "/v1/mods/123/files/456") => Response::json(&format!(r#"{{"data":{file}}}"#)),
        ("POST", "/v1/mods/files") => Response::json(&format!(r#"{{"data":[{file}]}}"#)),
        _ => Response::new(404).body("not found"),
    }
}

#[tokio::test]
async fn search_project_and_files_use_the_expected_endpoints() {
    let project = project_json("true");
    let handler_project = project.clone();
    let server = TestServer::start(move |request| {
        route(
            request,
            &handler_project,
            &file_json(Some("https://edge.forgecdn.net/files/456/jei.jar")),
        )
    })
    .await;
    let (provider, _store) = provider(&server).await;

    let query = SearchQuery {
        text: "jei".into(),
        game_version: Some("1.20.1".into()),
        loader: Some(pack_core::LoaderType::Fabric),
        project_type: Some(ProjectType::Mod),
        limit: 10,
    };
    let results = provider.search(&query).await.expect("search");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].title, "JEI");
    assert_eq!(results[0].project_id, PROJECT_ID.to_string());
    assert_eq!(results[0].project_type, ProjectType::Mod);
    assert_eq!(results[0].loaders, [pack_core::LoaderType::Forge]);
    assert_eq!(results[0].game_versions, ["1.20.1"]);

    let search = server
        .requests()
        .into_iter()
        .find(|request| request.path.starts_with("/v1/mods/search?"))
        .expect("search request");
    assert!(search.path.contains("gameId=432"));
    assert!(search.path.contains("gameVersion=1.20.1"));
    assert!(search.path.contains("modLoaderType=4"));
    assert!(search.path.contains("classId=6"));
    assert!(search.path.contains("searchFilter=jei"));

    let filtered = provider
        .client()
        .search_mods(
            &query,
            None,
            SearchPage {
                category_id: Some(423),
                ..SearchPage::default()
            },
        )
        .await
        .expect("filtered search");
    assert_eq!(filtered.data.len(), 1);
    assert!(
        server
            .requests()
            .iter()
            .any(|request| request.path.contains("categoryId=423"))
    );

    let summary = provider.project("123").await.expect("project");
    assert_eq!(summary.slug.as_deref(), Some("jei"));
    assert_eq!(summary.authors, ["mezz"]);

    let versions = provider
        .versions(&VersionQuery {
            project_id: "123".into(),
            game_version: Some("1.20.1".into()),
            loader: Some(pack_core::LoaderType::Forge),
        })
        .await
        .expect("versions");
    assert_eq!(versions.len(), 1);
    assert_eq!(versions[0].version_id, FILE_ID.to_string());
    assert_eq!(versions[0].dependencies.len(), 2);
    assert_eq!(
        versions[0].dependencies[0].kind,
        ProviderDependencyKind::Required
    );
    assert_eq!(
        versions[0].dependencies[1].kind,
        ProviderDependencyKind::Optional
    );
    assert_eq!(
        versions[0].files[0].hashes.sha1.as_deref(),
        Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
    );
    assert!(versions[0].files[0].distribution_allowed);

    let files = provider.version_files("456").await.expect("file");
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].filename, "jei-1.20.1.jar");
    assert_eq!(files[0].size, 12345);
}

#[tokio::test]
async fn invalid_key_is_auth_required_and_never_echoed() {
    let server = TestServer::start(|_request| {
        Response::new(403).body("Forbidden: API Key missing or invalid")
    })
    .await;
    let (store, credentials) = store_with_key().await;
    let client = CurseForgeClient::new(config(&server), credentials).expect("client");
    let error = client.search_mods(&query(), None, Default::default()).await;
    assert!(matches!(&error, Err(CurseForgeError::InvalidApiKey { .. })));
    let rendered = error.expect_err("invalid key").to_string();
    assert!(!rendered.contains(API_KEY));
    assert!(!format!("{client:?}").contains(API_KEY));
    let _ = store;

    let provider = CurseForgeProvider::new(client).expect("provider");
    let mapped = provider.search(&query()).await.expect_err("auth");
    assert!(matches!(mapped, ProviderError::AuthRequired { .. }));
}

#[tokio::test]
async fn missing_key_is_a_typed_error_before_the_network() {
    let server = TestServer::start(|_request| Response::json(&search_json())).await;
    let store = Arc::new(MemoryStore::new());
    let credentials: Arc<dyn CredentialStore> = store.clone();
    let client = CurseForgeClient::new(config(&server), credentials).expect("client");
    let error = client.search_mods(&query(), None, Default::default()).await;
    assert!(matches!(error, Err(CurseForgeError::MissingApiKey)));
    assert_eq!(server.request_count(), 0);
}

#[tokio::test]
async fn not_found_is_typed() {
    let server = TestServer::start(|_request| Response::new(404).body("missing")).await;
    let (_store, credentials) = store_with_key().await;
    let client = CurseForgeClient::new(config(&server), credentials).expect("client");
    let error = client.project("999").await;
    assert!(matches!(
        error,
        Err(CurseForgeError::NotFound {
            kind: "project",
            ..
        })
    ));
}

#[tokio::test]
async fn rate_limit_is_retried_with_retry_after() {
    let hits = Arc::new(AtomicUsize::new(0));
    let handler_hits = Arc::clone(&hits);
    let server = TestServer::start(move |_request| {
        if handler_hits.fetch_add(1, Ordering::SeqCst) == 0 {
            Response::new(429).header("Retry-After", "0")
        } else {
            Response::json(&search_json())
        }
    })
    .await;
    let (_store, credentials) = store_with_key().await;
    let client = CurseForgeClient::new(config(&server), credentials).expect("client");
    let results = client
        .search_mods(&query(), None, Default::default())
        .await
        .expect("second attempt");
    assert_eq!(results.data.len(), 1);
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn distribution_false_and_null_are_both_denied() {
    for allow in ["false", "null"] {
        let project = project_json(allow);
        let handler_project = project.clone();
        let server = TestServer::start(move |request| {
            route(
                request,
                &handler_project,
                &file_json(Some("https://edge.forgecdn.net/files/456/jei.jar")),
            )
        })
        .await;
        let (provider, _store) = provider(&server).await;
        let source = ArtifactSource::CurseForge {
            project_id: PROJECT_ID,
            file_id: FILE_ID,
        };
        let error = provider.resolve_file(&source).await.expect_err("denied");
        assert!(
            matches!(error, ProviderError::DistributionDenied { .. }),
            "allow={allow}, got {error:?}"
        );
        assert!(
            !server
                .requests()
                .iter()
                .any(|request| request.path.contains("download-url")),
            "a denied file must never reach the download-url endpoint"
        );
    }
}

fn query() -> SearchQuery {
    SearchQuery {
        text: "jei".into(),
        game_version: None,
        loader: None,
        project_type: None,
        limit: 10,
    }
}

#[tokio::test]
async fn download_url_endpoint_is_the_fallback_for_a_null_file_url() {
    let project = project_json("true");
    let handler_project = project.clone();
    let server =
        TestServer::start(move |request| route(request, &handler_project, &file_json(None))).await;
    let (provider, _store) = provider(&server).await;
    let source = ArtifactSource::CurseForge {
        project_id: PROJECT_ID,
        file_id: FILE_ID,
    };
    let resolved = provider.resolve_file(&source).await.expect("resolved");
    assert_eq!(
        resolved.url.as_deref(),
        Some("https://edge.forgecdn.net/files/456/jei.jar")
    );
    assert!(resolved.distribution_allowed);
    assert!(
        server
            .requests()
            .iter()
            .any(|request| request.path == "/v1/mods/123/files/456/download-url")
    );
}

#[tokio::test]
async fn a_second_null_url_is_a_typed_unavailable_error() {
    let project = project_json("true");
    let handler_project = project.clone();
    let server = TestServer::start(move |request| {
        let path = request.path.split('?').next().unwrap_or_default();
        if path == "/v1/mods/123/files/456/download-url" {
            Response::json(r#"{"data":null}"#)
        } else {
            route(request, &handler_project, &file_json(None))
        }
    })
    .await;
    let (provider, _store) = provider(&server).await;
    let source = ArtifactSource::CurseForge {
        project_id: PROJECT_ID,
        file_id: FILE_ID,
    };
    let error = provider.resolve_file(&source).await.expect_err("no url");
    assert!(matches!(error, ProviderError::InvalidResponse { .. }));
    assert!(error.to_string().contains("no download URL"));
}
