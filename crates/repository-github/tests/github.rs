//! End-to-end GitHub tests against a local HTTP origin.
//!
//! No real network is used. The local server speaks real HTTP/1.1, so reqwest,
//! the retry loop, ETag revalidation, base64 payloads and asset uploads all run
//! for real.

mod support;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use credential_store::{CredentialId, CredentialStore, MemoryStore, Secret};
use launcher_utils::RetryPolicy;
use repository_api::{
    CommitAuthor, FileChange, PublishRequest, ReleaseAsset, ReleaseRequest, ReleaseSelector,
    RepositoryError, RepositoryProvider, RepositoryRef, TagRequest,
};
use repository_github::{API_VERSION, GitHubAuth, GitHubClient, GitHubConfig};
use support::{Request, Response, TestServer};

const BASE_COMMIT: &str = "1111111111111111111111111111111111111111";
const BASE_TREE: &str = "2222222222222222222222222222222222222222";
const NEW_COMMIT: &str = "3333333333333333333333333333333333333333";
const NEW_TREE: &str = "6666666666666666666666666666666666666666";
const TAG_OBJECT: &str = "7777777777777777777777777777777777777777";
const TOKEN: &str = "test-token-value";

fn repository() -> RepositoryRef {
    RepositoryRef::github("acme", "pack").expect("repository")
}

fn retry() -> RetryPolicy {
    RetryPolicy {
        max_attempts: 3,
        base_delay: Duration::from_millis(1),
        max_delay: Duration::from_millis(5),
        jitter: false,
    }
}

async fn store_with_token(token: &str) -> Arc<dyn CredentialStore> {
    let store = Arc::new(MemoryStore::new());
    let id = CredentialId::api_key("github").expect("id");
    store.set(&id, Secret::new(token)).await.expect("set");
    store
}

fn make_client(server: &TestServer, store: Arc<dyn CredentialStore>) -> GitHubClient {
    GitHubClient::new(
        GitHubConfig {
            api_base: server.url("/"),
            upload_base: server.url("/"),
            retry: retry(),
            ..GitHubConfig::default()
        },
        store,
    )
    .expect("client")
}

fn repo_json() -> String {
    r#"{
        "default_branch": "main",
        "private": true,
        "description": "Clyro pack",
        "html_url": "https://github.com/acme/pack"
    }"#
    .to_owned()
}

fn ref_json(namespace: &str, name: &str, kind: &str, sha: &str) -> String {
    format!(r#"{{"ref":"refs/{namespace}/{name}","object":{{"type":"{kind}","sha":"{sha}"}}}}"#)
}

fn commit_json() -> String {
    format!(r#"{{"sha":"{BASE_COMMIT}","tree":{{"sha":"{BASE_TREE}"}}}}"#)
}

fn publish_request() -> PublishRequest {
    let mut request = PublishRequest::new(
        repository(),
        "main",
        "publish pack 1.0.0",
        CommitAuthor::new("Clyro Publisher", "publisher@example.com"),
    );
    request
        .files
        .push(FileChange::new("pack.toml", "name = \"pack\"\n"));
    request.files.push(FileChange::new(
        "overrides/icon.bin",
        vec![0x00, 0x9f, 0x92, 0x96],
    ));
    request.tag = Some(TagRequest {
        name: "v1.0.0".to_owned(),
        message: "pack 1.0.0".to_owned(),
        annotated: true,
    });
    request.release = Some(ReleaseRequest {
        name: "1.0.0".to_owned(),
        body: "First stable pack release.".to_owned(),
        prerelease: true,
        assets: vec![ReleaseAsset::new(
            "pack.lpack",
            b"archive-bytes".to_vec(),
            "application/zip",
        )],
    });
    request
}

#[derive(Default)]
struct PublishState {
    blob_calls: AtomicUsize,
    /// Zero means "accept the ref update".
    ref_status: AtomicUsize,
    empty_repo: bool,
    retry_first_blob: bool,
}

fn publish_handler(state: Arc<PublishState>) -> impl Fn(&Request) -> Response + Send + Sync {
    move |request| {
        let method = request.method.as_str();
        let path = request.path.as_str();
        match (method, path) {
            ("GET", "/repos/acme/pack/git/ref/heads/main") => {
                if state.empty_repo {
                    Response::json_status(404, r#"{"message":"Not Found"}"#)
                } else {
                    Response::json(&ref_json("heads", "main", "commit", BASE_COMMIT))
                }
            }
            ("GET", "/repos/acme/pack/git/commits/1111111111111111111111111111111111111111") => {
                Response::json(&commit_json())
            }
            ("POST", "/repos/acme/pack/git/blobs") => {
                let call = state.blob_calls.fetch_add(1, Ordering::SeqCst);
                if state.retry_first_blob && call == 0 {
                    return Response::json_status(429, r#"{"message":"slow down"}"#)
                        .header("Retry-After", "0");
                }
                Response::json_status(201, &format!(r#"{{"sha":"{:040}"}}"#, 900 + call))
            }
            ("POST", "/repos/acme/pack/git/trees") => {
                Response::json_status(201, &format!(r#"{{"sha":"{NEW_TREE}"}}"#))
            }
            ("POST", "/repos/acme/pack/git/commits") => {
                Response::json_status(201, &format!(r#"{{"sha":"{NEW_COMMIT}"}}"#))
            }
            ("PATCH", "/repos/acme/pack/git/ref/heads/main") => {
                let status = state.ref_status.load(Ordering::SeqCst);
                if status != 0 {
                    return Response::json_status(
                        status as u16,
                        r#"{"message":"Update is not a fast forward"}"#,
                    );
                }
                Response::json(&ref_json("heads", "main", "commit", NEW_COMMIT))
            }
            ("POST", "/repos/acme/pack/git/tags") => {
                Response::json_status(201, &format!(r#"{{"sha":"{TAG_OBJECT}"}}"#))
            }
            ("POST", "/repos/acme/pack/git/refs") => {
                Response::json_status(201, &ref_json("tags", "v1.0.0", "commit", TAG_OBJECT))
            }
            ("POST", "/repos/acme/pack/releases") => Response::json_status(
                201,
                r#"{
                    "id": 77,
                    "tag_name": "v1.0.0",
                    "name": "1.0.0",
                    "body": "First stable pack release.",
                    "prerelease": true,
                    "html_url": "https://github.com/acme/pack/releases/tag/v1.0.0",
                    "assets": []
                }"#,
            ),
            ("POST", path) if path.starts_with("/repos/acme/pack/releases/77/assets?name=") => {
                let size = request.body.len();
                Response::json_status(
                    201,
                    &format!(
                        r#"{{
                            "name": "pack.lpack",
                            "browser_download_url": "https://github.com/acme/pack/releases/download/v1.0.0/pack.lpack",
                            "size": {size},
                            "content_type": "application/zip"
                        }}"#
                    ),
                )
            }
            _ => Response::json_status(
                404,
                &format!(r#"{{"message":"unexpected {method} {path}"}}"#),
            ),
        }
    }
}

#[tokio::test]
async fn inspect_reads_metadata_and_revalidates_with_etag() {
    let server = TestServer::start(|request| {
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, "/repos/acme/pack");
        assert_eq!(
            request.header("accept"),
            Some("application/vnd.github+json")
        );
        assert_eq!(request.header("x-github-api-version"), Some(API_VERSION));
        assert_eq!(
            request.header("authorization"),
            Some("Bearer test-token-value")
        );
        if request.header("if-none-match") == Some("\"rev1\"") {
            Response::new(304).header("ETag", "\"rev1\"")
        } else {
            Response::json(&repo_json()).header("ETag", "\"rev1\"")
        }
    })
    .await;
    let client = make_client(&server, store_with_token(TOKEN).await);

    let info = client.inspect(&repository()).await.expect("inspect");
    assert_eq!(info.default_branch, "main");
    assert!(info.private);
    assert_eq!(info.description.as_deref(), Some("Clyro pack"));
    assert_eq!(info.web_url.as_str(), "https://github.com/acme/pack");

    let again = client.inspect(&repository()).await.expect("cached inspect");
    assert_eq!(info, again);

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].header("if-none-match"), None);
    assert_eq!(requests[1].header("if-none-match"), Some("\"rev1\""));
}

#[tokio::test]
async fn branches_and_tags_follow_the_next_link() {
    let server = TestServer::start(|request| {
        let host = request.header("host").expect("host header");
        match request.path.as_str() {
            "/repos/acme/pack/branches?per_page=100" => Response::json(
                r#"[
                    {"name":"main","commit":{"sha":"1111111111111111111111111111111111111111"},"protected":true},
                    {"name":"dev","commit":{"sha":"2222222222222222222222222222222222222222"}}
                ]"#,
            )
            .header(
                "Link",
                &format!(
                    "<http://{host}/repos/acme/pack/branches?per_page=100&page=2>; rel=\"next\""
                ),
            ),
            "/repos/acme/pack/branches?per_page=100&page=2" => Response::json(
                r#"[{"name":"feature/x","commit":{"sha":"3333333333333333333333333333333333333333"},"protected":false}]"#,
            ),
            "/repos/acme/pack/tags?per_page=100" => Response::json(
                r#"[{"name":"v1.0.0","commit":{"sha":"4444444444444444444444444444444444444444"}}]"#,
            ),
            other => Response::json_status(404, &format!(r#"{{"message":"unexpected {other}"}}"#)),
        }
    })
    .await;
    let client = make_client(&server, store_with_token(TOKEN).await);

    let branches = client.branches(&repository()).await.expect("branches");
    assert_eq!(branches.len(), 3);
    assert_eq!(branches[0].name, "main");
    assert!(branches[0].protected);
    assert_eq!(branches[2].name, "feature/x");
    assert!(!branches[2].protected);

    let tags = client.tags(&repository()).await.expect("tags");
    assert_eq!(tags.len(), 1);
    assert_eq!(tags[0].name, "v1.0.0");
    assert_eq!(tags[0].commit, "4444444444444444444444444444444444444444");
}

#[tokio::test]
async fn latest_release_includes_assets_and_the_peeled_commit() {
    let server = TestServer::start(|request| match request.path.as_str() {
        "/repos/acme/pack/releases/latest" => Response::json(
            r#"{
                "id": 77,
                "tag_name": "v1.2.0",
                "name": "1.2.0",
                "body": "Changelog",
                "prerelease": true,
                "html_url": "https://github.com/acme/pack/releases/tag/v1.2.0",
                "assets": [
                    {"name":"pack.lpack","browser_download_url":"https://github.com/acme/pack/releases/download/v1.2.0/pack.lpack","size":123,"content_type":"application/zip"}
                ]
            }"#,
        ),
        "/repos/acme/pack/git/ref/tags/v1.2.0" => Response::json(&ref_json(
            "tags",
            "v1.2.0",
            "commit",
            "5555555555555555555555555555555555555555",
        )),
        other => Response::json_status(404, &format!(r#"{{"message":"unexpected {other}"}}"#)),
    })
    .await;
    let client = make_client(&server, store_with_token(TOKEN).await);

    let release = client
        .fetch_release(&repository(), ReleaseSelector::Latest)
        .await
        .expect("release");
    assert_eq!(release.tag, "v1.2.0");
    assert_eq!(release.name, "1.2.0");
    assert_eq!(release.body, "Changelog");
    assert!(release.prerelease);
    assert_eq!(release.commit, "5555555555555555555555555555555555555555");
    assert_eq!(release.assets.len(), 1);
    assert_eq!(release.assets[0].size, 123);
    assert_eq!(
        release.assets[0].download_url.as_str(),
        "https://github.com/acme/pack/releases/download/v1.2.0/pack.lpack"
    );
}

#[tokio::test]
async fn a_repository_without_releases_falls_back_to_git_tags() {
    let server = TestServer::start(|request| match request.path.as_str() {
        "/repos/acme/pack/releases/latest" => {
            Response::json_status(404, r#"{"message":"Not Found"}"#)
        }
        "/repos/acme/pack/tags?per_page=1" => Response::json(
            r#"[{"name":"v0.9.0","commit":{"sha":"6666666666666666666666666666666666666666"}}]"#,
        ),
        "/repos/acme/pack/git/ref/tags/v0.9.0" => Response::json(&ref_json(
            "tags",
            "v0.9.0",
            "commit",
            "6666666666666666666666666666666666666666",
        )),
        other => Response::json_status(404, &format!(r#"{{"message":"unexpected {other}"}}"#)),
    })
    .await;
    let client = make_client(&server, store_with_token(TOKEN).await);

    let release = client
        .fetch_release(&repository(), ReleaseSelector::Latest)
        .await
        .expect("tag fallback");
    assert_eq!(release.tag, "v0.9.0");
    assert_eq!(release.name, "v0.9.0");
    assert!(release.body.is_empty());
    assert!(!release.prerelease);
    assert!(release.assets.is_empty());
    assert_eq!(release.commit, "6666666666666666666666666666666666666666");
}

#[tokio::test]
async fn a_channel_resolves_through_the_pointer_file() {
    let encoded = "eyJzdGFibGUiOiJ2MS4yLjAifQ=="; // {"stable":"v1.2.0"}
    let server = TestServer::start(move |request| match request.path.as_str() {
        "/repos/acme/pack" => Response::json(&repo_json()),
        "/repos/acme/pack/commits/main" => {
            Response::json(r#"{"sha":"8888888888888888888888888888888888888888"}"#)
        }
        "/repos/acme/pack/contents/.clyro/channels.json" => Response::json(&format!(
            r#"{{"type":"file","encoding":"base64","content":"{encoded}","sha":"abc","size":20}}"#
        )),
        "/repos/acme/pack/releases/tags/v1.2.0" => Response::json(
            r#"{
                "id": 5,
                "tag_name": "v1.2.0",
                "name": "1.2.0",
                "body": "",
                "prerelease": false,
                "html_url": "https://github.com/acme/pack/releases/tag/v1.2.0",
                "assets": []
            }"#,
        ),
        "/repos/acme/pack/git/ref/tags/v1.2.0" => Response::json(&ref_json(
            "tags",
            "v1.2.0",
            "commit",
            "9999999999999999999999999999999999999999",
        )),
        other => Response::json_status(404, &format!(r#"{{"message":"unexpected {other}"}}"#)),
    })
    .await;
    let client = make_client(&server, store_with_token(TOKEN).await);

    let release = client
        .fetch_release(
            &repository(),
            ReleaseSelector::Channel(repository_api::ReleaseChannel::Stable),
        )
        .await
        .expect("channel release");
    assert_eq!(release.tag, "v1.2.0");
    assert_eq!(release.commit, "9999999999999999999999999999999999999999");
}

#[tokio::test]
async fn read_file_decodes_base64_and_resolves_the_commit() {
    let encoded = String::from("bmFtZSA9ICJwYWNrIg=="); // name = "pack"
    let server = TestServer::start(move |request| match request.path.as_str() {
        "/repos/acme/pack/contents/pack.toml?ref=v1.0.0" => Response::json(&format!(
            r#"{{"type":"file","encoding":"base64","content":"{encoded}","sha":"blob1","size":14}}"#
        )),
        "/repos/acme/pack/commits/v1.0.0" => {
            Response::json(r#"{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#)
        }
        other => Response::json_status(404, &format!(r#"{{"message":"unexpected {other}"}}"#)),
    })
    .await;
    let client = make_client(&server, store_with_token(TOKEN).await);

    let file = client
        .read_file(&repository(), "pack.toml", Some("v1.0.0"))
        .await
        .expect("read");
    assert_eq!(file.path, "pack.toml");
    assert_eq!(file.bytes, b"name = \"pack\"");
    assert_eq!(file.commit, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
}

#[tokio::test]
async fn read_file_uses_a_full_commit_id_without_an_extra_lookup() {
    let encoded = "eA=="; // x
    let commit = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let server = TestServer::start(move |request| match request.path.as_str() {
        path if path.starts_with("/repos/acme/pack/contents/pack.lock.json?ref=") => {
            Response::json(&format!(
                r#"{{"type":"file","encoding":"base64","content":"{encoded}","sha":"blob2","size":1}}"#
            ))
        }
        other => Response::json_status(404, &format!(r#"{{"message":"unexpected {other}"}}"#)),
    })
    .await;
    let client = make_client(&server, store_with_token(TOKEN).await);

    let file = client
        .read_file(&repository(), "pack.lock.json", Some(commit))
        .await
        .expect("read");
    assert_eq!(file.bytes, b"x");
    assert_eq!(file.commit, commit);
    assert_eq!(server.request_count(), 1, "no commit lookup for a full id");
}

#[tokio::test]
async fn a_directory_path_is_a_typed_parse_error() {
    let server = TestServer::start(|_| Response::json(r#"[{"name":"a.toml"}]"#)).await;
    let client = make_client(&server, store_with_token(TOKEN).await);
    let error = client
        .read_file(&repository(), "overrides", None)
        .await
        .expect_err("directory");
    assert!(matches!(error, RepositoryError::Parse { .. }));
    assert!(error.to_string().contains("directory"));
}

#[tokio::test]
async fn publish_creates_one_commit_tag_and_release() {
    let state = Arc::new(PublishState::default());
    let server = TestServer::start(publish_handler(Arc::clone(&state))).await;
    let client = make_client(&server, store_with_token(TOKEN).await);

    let published = client.publish(&publish_request()).await.expect("publish");
    assert_eq!(published.commit, NEW_COMMIT);
    assert_eq!(published.tag.as_deref(), Some("v1.0.0"));
    assert_eq!(
        published
            .release_url
            .as_ref()
            .map(|url| url.as_str().to_owned()),
        Some("https://github.com/acme/pack/releases/tag/v1.0.0".to_owned())
    );
    assert_eq!(published.assets.len(), 1);
    assert_eq!(published.assets[0].name, "pack.lpack");
    assert_eq!(
        published.assets[0].download_url.as_str(),
        "https://github.com/acme/pack/releases/download/v1.0.0/pack.lpack"
    );

    let requests = server.requests();
    assert!(
        requests
            .iter()
            .all(|request| !request.path.contains("/contents/")),
        "the contents API must never be used to publish"
    );

    let blobs: Vec<&Request> = requests
        .iter()
        .filter(|request| request.path == "/repos/acme/pack/git/blobs")
        .collect();
    assert_eq!(blobs.len(), 2);
    let first = blobs[0].json();
    assert_eq!(first["encoding"], "utf-8");
    assert_eq!(first["content"], "name = \"pack\"\n");
    let second = blobs[1].json();
    assert_eq!(second["encoding"], "base64");
    assert_eq!(second["content"], "AJ+Slg==");

    let tree = requests
        .iter()
        .find(|request| request.path == "/repos/acme/pack/git/trees")
        .expect("tree request")
        .json();
    assert_eq!(tree["base_tree"], BASE_TREE);
    let entries = tree["tree"].as_array().expect("tree entries");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["path"], "pack.toml");
    assert_eq!(entries[0]["mode"], "100644");
    assert_eq!(entries[0]["type"], "blob");
    assert_eq!(entries[0]["sha"], format!("{:040}", 900));
    assert_eq!(entries[1]["path"], "overrides/icon.bin");
    assert_eq!(entries[1]["sha"], format!("{:040}", 901));

    let commit = requests
        .iter()
        .find(|request| request.path == "/repos/acme/pack/git/commits")
        .expect("commit request")
        .json();
    assert_eq!(commit["message"], "publish pack 1.0.0");
    assert_eq!(commit["tree"], NEW_TREE);
    assert_eq!(commit["parents"], serde_json::json!([BASE_COMMIT]));
    assert_eq!(commit["author"]["name"], "Clyro Publisher");
    assert_eq!(commit["author"]["email"], "publisher@example.com");

    let update = requests
        .iter()
        .find(|request| request.method == "PATCH")
        .expect("ref update")
        .json();
    assert_eq!(update["sha"], NEW_COMMIT);
    assert_eq!(update["force"], false);

    let tag = requests
        .iter()
        .find(|request| request.path == "/repos/acme/pack/git/tags")
        .expect("tag object")
        .json();
    assert_eq!(tag["tag"], "v1.0.0");
    assert_eq!(tag["object"], NEW_COMMIT);
    assert_eq!(tag["type"], "commit");
    assert_eq!(tag["tagger"]["name"], "Clyro Publisher");

    let tag_ref = requests
        .iter()
        .find(|request| request.path == "/repos/acme/pack/git/refs")
        .expect("tag ref")
        .json();
    assert_eq!(tag_ref["ref"], "refs/tags/v1.0.0");
    assert_eq!(tag_ref["sha"], TAG_OBJECT);

    let release = requests
        .iter()
        .find(|request| request.path == "/repos/acme/pack/releases")
        .expect("release")
        .json();
    assert_eq!(release["tag_name"], "v1.0.0");
    assert_eq!(release["target_commitish"], NEW_COMMIT);
    assert_eq!(release["draft"], false);
    assert_eq!(release["prerelease"], true);

    let upload = requests
        .iter()
        .find(|request| request.path.contains("/assets?name="))
        .expect("asset upload");
    assert!(upload.path.ends_with("?name=pack.lpack"));
    assert_eq!(upload.header("content-type"), Some("application/zip"));
    assert_eq!(upload.body, b"archive-bytes");
}

#[tokio::test]
async fn publish_emits_null_tree_entries_for_existing_deletions() {
    let server = TestServer::start(|request| {
        let method = request.method.as_str();
        let path = request.path.as_str();
        match (method, path) {
            ("GET", "/repos/acme/pack/git/ref/heads/main") => {
                Response::json(&ref_json("heads", "main", "commit", BASE_COMMIT))
            }
            ("GET", "/repos/acme/pack/git/commits/1111111111111111111111111111111111111111") => {
                Response::json(&commit_json())
            }
            ("GET", "/repos/acme/pack/contents/overrides/old.toml?ref=main") => Response::json(
                r#"{"type":"file","encoding":"base64","content":"b2xk","sha":"abc","size":3}"#,
            ),
            ("GET", "/repos/acme/pack/contents/overrides/gone.toml?ref=main") => {
                Response::json_status(404, r#"{"message":"Not Found"}"#)
            }
            ("POST", "/repos/acme/pack/git/blobs") => {
                Response::json_status(201, &format!(r#"{{"sha":"{:040}"}}"#, 900))
            }
            ("POST", "/repos/acme/pack/git/trees") => {
                Response::json_status(201, &format!(r#"{{"sha":"{NEW_TREE}"}}"#))
            }
            ("POST", "/repos/acme/pack/git/commits") => {
                Response::json_status(201, &format!(r#"{{"sha":"{NEW_COMMIT}"}}"#))
            }
            ("PATCH", "/repos/acme/pack/git/ref/heads/main") => {
                Response::json(&ref_json("heads", "main", "commit", NEW_COMMIT))
            }
            _ => Response::json_status(
                404,
                &format!(r#"{{"message":"unexpected {method} {path}"}}"#),
            ),
        }
    })
    .await;
    let client = make_client(&server, store_with_token(TOKEN).await);

    let mut request = PublishRequest::new(
        repository(),
        "main",
        "prune stale files",
        CommitAuthor::new("Clyro Publisher", "publisher@example.com"),
    );
    request
        .files
        .push(FileChange::new("pack.toml", "name = \"pack\"\n"));
    request.deletions.push(PathBuf::from("overrides/old.toml"));
    request.deletions.push(PathBuf::from("overrides/gone.toml"));
    client.publish(&request).await.expect("publish");

    let requests = server.requests();
    let blobs = requests
        .iter()
        .filter(|request| request.path == "/repos/acme/pack/git/blobs")
        .count();
    assert_eq!(blobs, 1, "a deletion must not create a blob");

    let tree = requests
        .iter()
        .find(|request| request.path == "/repos/acme/pack/git/trees")
        .expect("tree request")
        .json();
    let entries = tree["tree"].as_array().expect("tree entries");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["path"], "pack.toml");
    assert_eq!(entries[0]["sha"], format!("{:040}", 900));
    assert_eq!(entries[1]["path"], "overrides/old.toml");
    assert!(
        entries[1]["sha"].is_null(),
        "GitHub deletes with sha:null, got {}",
        entries[1]["sha"]
    );

    // the missing deletion was skipped instead of failing the whole commit
    assert!(
        !entries
            .iter()
            .any(|entry| entry["path"] == "overrides/gone.toml")
    );
}

#[tokio::test]
async fn publish_refuses_a_stale_base_commit_without_writing() {
    let state = Arc::new(PublishState::default());
    let server = TestServer::start(publish_handler(Arc::clone(&state))).await;
    let client = make_client(&server, store_with_token(TOKEN).await);

    let mut request = publish_request();
    request.base_commit = Some("ffffffffffffffffffffffffffffffffffffffff".to_owned());
    let error = client.publish(&request).await.expect_err("stale base");
    assert!(matches!(error, RepositoryError::Conflict { .. }));
    assert_eq!(server.request_count(), 1, "only the head was read");
}

#[tokio::test]
async fn a_refused_fast_forward_is_a_typed_conflict() {
    let state = Arc::new(PublishState::default());
    state.ref_status.store(422, Ordering::SeqCst);
    let server = TestServer::start(publish_handler(Arc::clone(&state))).await;
    let client = make_client(&server, store_with_token(TOKEN).await);

    let error = client
        .publish(&publish_request())
        .await
        .expect_err("conflict");
    match error {
        RepositoryError::Conflict { detail, .. } => {
            assert!(detail.contains("fast forward"), "detail: {detail}");
        }
        other => panic!("expected a conflict, got {other:?}"),
    }
}

#[tokio::test]
async fn a_429_on_a_blob_is_retried() {
    let state = Arc::new(PublishState {
        retry_first_blob: true,
        ..PublishState::default()
    });
    let server = TestServer::start(publish_handler(Arc::clone(&state))).await;
    let client = make_client(&server, store_with_token(TOKEN).await);

    let published = client.publish(&publish_request()).await.expect("publish");
    assert_eq!(published.commit, NEW_COMMIT);

    let blob_calls = server
        .requests()
        .iter()
        .filter(|request| request.path == "/repos/acme/pack/git/blobs")
        .count();
    assert_eq!(
        blob_calls, 3,
        "one retry for the first blob, then two blobs"
    );
}

#[tokio::test]
async fn publishing_into_an_empty_repository_creates_the_first_branch() {
    let state = Arc::new(PublishState {
        empty_repo: true,
        ..PublishState::default()
    });
    let server = TestServer::start(publish_handler(Arc::clone(&state))).await;
    let client = make_client(&server, store_with_token(TOKEN).await);

    let mut request = publish_request();
    request.tag = None;
    request.release = None;
    let published = client.publish(&request).await.expect("first publish");
    assert_eq!(published.commit, NEW_COMMIT);

    let tree = server
        .requests()
        .iter()
        .find(|request| request.path == "/repos/acme/pack/git/trees")
        .expect("tree")
        .json();
    assert!(
        tree.get("base_tree").is_none(),
        "no base tree in an empty repo"
    );

    let commit = server
        .requests()
        .iter()
        .find(|request| request.path == "/repos/acme/pack/git/commits")
        .expect("commit")
        .json();
    assert_eq!(commit["parents"], serde_json::json!([]));

    let created = server
        .requests()
        .iter()
        .find(|request| request.path == "/repos/acme/pack/git/refs")
        .expect("branch creation")
        .json();
    assert_eq!(created["ref"], "refs/heads/main");
    assert_eq!(created["sha"], NEW_COMMIT);
}

#[tokio::test]
async fn auth_errors_are_typed_and_never_echo_the_token() {
    let server =
        TestServer::start(|_| Response::json_status(401, r#"{"message":"Bad credentials"}"#)).await;
    let client = make_client(&server, store_with_token(TOKEN).await);
    let error = client.inspect(&repository()).await.expect_err("401");
    assert!(matches!(error, RepositoryError::AuthDenied { .. }));
    assert!(!error.to_string().contains(TOKEN));
    assert!(!format!("{error:?}").contains(TOKEN));

    let anonymous = GitHubClient::new(
        GitHubConfig {
            api_base: server.url("/"),
            upload_base: server.url("/"),
            retry: retry(),
            auth: GitHubAuth::Anonymous,
            ..GitHubConfig::default()
        },
        Arc::new(MemoryStore::new()),
    )
    .expect("client");
    let error = anonymous.inspect(&repository()).await.expect_err("401");
    assert!(matches!(error, RepositoryError::AuthRequired { .. }));

    let forbidden = TestServer::start(|_| {
        Response::json_status(403, r#"{"message":"Resource not accessible"}"#)
    })
    .await;
    let client = make_client(&forbidden, store_with_token(TOKEN).await);
    let error = client.inspect(&repository()).await.expect_err("403");
    match error {
        RepositoryError::AuthDenied { message, .. } => {
            assert!(message.contains("not accessible"), "message: {message}");
        }
        other => panic!("expected auth denied, got {other:?}"),
    }
}

#[tokio::test]
async fn a_missing_repository_is_a_typed_not_found() {
    let server =
        TestServer::start(|_| Response::json_status(404, r#"{"message":"Not Found"}"#)).await;
    let client = make_client(&server, store_with_token(TOKEN).await);
    let error = client.inspect(&repository()).await.expect_err("404");
    match error {
        RepositoryError::NotFound { kind, id, .. } => {
            assert_eq!(kind, "repository");
            assert_eq!(id, "acme/pack");
        }
        other => panic!("expected not found, got {other:?}"),
    }
}

#[tokio::test]
async fn create_repository_posts_to_the_user_endpoint() {
    let server = TestServer::start(|request| {
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/user/repos");
        let body = request.json();
        assert_eq!(body["name"], "new-pack");
        assert_eq!(body["private"], true);
        assert_eq!(body["auto_init"], false);
        Response::json_status(201, &repo_json())
    })
    .await;
    let client = make_client(&server, store_with_token(TOKEN).await);

    let request = repository_github::CreateRepositoryRequest::new("new-pack");
    let info = client
        .create_repository(&request)
        .await
        .expect("create repository");
    assert_eq!(info.default_branch, "main");
    assert_eq!(info.web_url.as_str(), "https://github.com/acme/pack");
}

#[tokio::test]
async fn writing_without_a_token_is_an_auth_required_error() {
    let server = TestServer::start(publish_handler(Arc::new(PublishState::default()))).await;
    let client = GitHubClient::new(
        GitHubConfig {
            api_base: server.url("/"),
            upload_base: server.url("/"),
            retry: retry(),
            ..GitHubConfig::default()
        },
        Arc::new(MemoryStore::new()),
    )
    .expect("client");

    let error = client
        .publish(&publish_request())
        .await
        .expect_err("no token");
    assert!(matches!(error, RepositoryError::AuthRequired { .. }));
    assert_eq!(server.request_count(), 0, "no anonymous write is attempted");
}
