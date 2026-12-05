//! End-to-end GitLab tests against a local HTTP origin.
//!
//! No real network is used. The local server speaks real HTTP/1.1, so reqwest,
//! the retry loop, percent-encoded project paths, multipart uploads and commit
//! actions all run for real.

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
use repository_gitlab::{GitLabAuth, GitLabClient, GitLabConfig};
use support::{Request, Response, TestServer};

const BASE_COMMIT: &str = "1111111111111111111111111111111111111111";
const NEW_COMMIT: &str = "3333333333333333333333333333333333333333";
const TOKEN: &str = "gitlab-private-token";

fn repository() -> RepositoryRef {
    RepositoryRef::gitlab("acme", "pack").expect("repository")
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
    let id = CredentialId::api_key("gitlab").expect("id");
    store.set(&id, Secret::new(token)).await.expect("set");
    store
}

fn make_client(server: &TestServer, store: Arc<dyn CredentialStore>) -> GitLabClient {
    GitLabClient::new(
        GitLabConfig {
            api_base: server.url("/api/v4/"),
            retry: retry(),
            ..GitLabConfig::default()
        },
        store,
    )
    .expect("client")
}

fn project_json() -> String {
    r#"{
        "default_branch": "main",
        "visibility": "private",
        "description": "Clyro pack",
        "web_url": "https://gitlab.com/acme/pack"
    }"#
    .to_owned()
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
    commit_calls: AtomicUsize,
    tag_status: AtomicUsize,
    retry_first_commit: bool,
    new_branch: bool,
}

fn publish_handler(state: Arc<PublishState>) -> impl Fn(&Request) -> Response + Send + Sync {
    move |request| {
        let method = request.method.as_str();
        let path = request.path.as_str();
        match (method, path) {
            ("GET", "/api/v4/projects/acme%2Fpack/repository/branches/main") => {
                if state.new_branch {
                    Response::json_status(404, r#"{"message":"404 Branch Not Found"}"#)
                } else {
                    Response::json(&format!(
                        r#"{{"name":"main","commit":{{"id":"{BASE_COMMIT}"}},"protected":true}}"#
                    ))
                }
            }
            ("GET", "/api/v4/projects/acme%2Fpack") => Response::json(&project_json()),
            ("GET", "/api/v4/projects/acme%2Fpack/repository/files/pack.toml?ref=main") => {
                Response::json_status(404, r#"{"message":"404 File Not Found"}"#)
            }
            (
                "GET",
                "/api/v4/projects/acme%2Fpack/repository/files/overrides%2Ficon.bin?ref=main",
            ) => Response::json(
                r#"{"file_path":"overrides/icon.bin","encoding":"base64","content":"AJ+Slg==","commit_id":"1111111111111111111111111111111111111111"}"#,
            ),
            ("POST", "/api/v4/projects/acme%2Fpack/repository/commits") => {
                let call = state.commit_calls.fetch_add(1, Ordering::SeqCst);
                if state.retry_first_commit && call == 0 {
                    return Response::json_status(429, r#"{"message":"Too many requests"}"#)
                        .header("Retry-After", "0");
                }
                Response::json_status(201, &format!(r#"{{"id":"{NEW_COMMIT}"}}"#))
            }
            ("POST", "/api/v4/projects/acme%2Fpack/repository/tags") => {
                let status = state.tag_status.load(Ordering::SeqCst);
                if status != 0 {
                    return Response::json_status(
                        status as u16,
                        r#"{"message":"Tag already exists"}"#,
                    );
                }
                Response::json_status(
                    201,
                    &format!(
                        r#"{{"name":"v1.0.0","commit":{{"id":"{NEW_COMMIT}"}},"message":"pack 1.0.0"}}"#
                    ),
                )
            }
            ("POST", "/api/v4/projects/acme%2Fpack/releases") => Response::json_status(
                201,
                r#"{
                    "tag_name": "v1.0.0",
                    "name": "1.0.0",
                    "description": "First stable pack release.",
                    "assets": {"links": []},
                    "_links": {"self": "https://gitlab.com/acme/pack/-/releases/v1.0.0"}
                }"#,
            ),
            ("POST", "/api/v4/projects/acme%2Fpack/uploads") => Response::json_status(
                201,
                r#"{
                    "alt": "pack.lpack",
                    "url": "/uploads/abcdef/pack.lpack",
                    "full_path": "/acme/pack/uploads/abcdef/pack.lpack",
                    "markdown": "[pack.lpack](/uploads/abcdef/pack.lpack)"
                }"#,
            ),
            ("POST", "/api/v4/projects/acme%2Fpack/releases/v1.0.0/assets/links") => {
                Response::json_status(
                    201,
                    r#"{
                        "name": "pack.lpack",
                        "url": "https://gitlab.com/acme/pack/uploads/abcdef/pack.lpack",
                        "direct_asset_url": "https://gitlab.com/acme/pack/-/releases/v1.0.0/downloads/pack.lpack"
                    }"#,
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
async fn inspect_uses_the_encoded_project_path() {
    let server = TestServer::start(|request| {
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, "/api/v4/projects/acme%2Fpack");
        assert_eq!(
            request.header("private-token"),
            Some("gitlab-private-token")
        );
        assert_eq!(request.header("accept"), Some("application/json"));
        Response::json(&project_json())
    })
    .await;
    let client = make_client(&server, store_with_token(TOKEN).await);

    let info = client.inspect(&repository()).await.expect("inspect");
    assert_eq!(info.default_branch, "main");
    assert!(info.private);
    assert_eq!(info.description.as_deref(), Some("Clyro pack"));
    assert_eq!(info.web_url.as_str(), "https://gitlab.com/acme/pack");
}

#[tokio::test]
async fn a_subgroup_path_is_encoded_as_one_segment() {
    let server = TestServer::start(|request| {
        assert_eq!(request.path, "/api/v4/projects/group%2Fsubgroup%2Fpack");
        Response::json(&project_json())
    })
    .await;
    let client = make_client(&server, store_with_token(TOKEN).await);
    let repository = RepositoryRef::gitlab("group/subgroup", "pack").expect("repository");
    client.inspect(&repository).await.expect("inspect");
}

#[tokio::test]
async fn branches_and_tags_follow_the_next_link() {
    let server = TestServer::start(|request| {
        let host = request.header("host").expect("host");
        match request.path.as_str() {
            "/api/v4/projects/acme%2Fpack/repository/branches?per_page=100" => Response::json(
                r#"[{"name":"main","commit":{"id":"1111111111111111111111111111111111111111"},"protected":true}]"#,
            )
            .header(
                "Link",
                &format!("<http://{host}/api/v4/projects/acme%2Fpack/repository/branches?per_page=100&page=2>; rel=\"next\""),
            ),
            "/api/v4/projects/acme%2Fpack/repository/branches?per_page=100&page=2" => {
                Response::json(r#"[{"name":"dev","commit":{"id":"2222222222222222222222222222222222222222"},"protected":false}]"#)
            }
            "/api/v4/projects/acme%2Fpack/repository/tags?per_page=100" => Response::json(
                r#"[{"name":"v1.0.0","commit":{"id":"3333333333333333333333333333333333333333"}}]"#,
            ),
            other => Response::json_status(404, &format!(r#"{{"message":"unexpected {other}"}}"#)),
        }
    })
    .await;
    let client = make_client(&server, store_with_token(TOKEN).await);

    let branches = client.branches(&repository()).await.expect("branches");
    assert_eq!(branches.len(), 2);
    assert!(branches[0].protected);
    assert_eq!(branches[1].name, "dev");

    let tags = client.tags(&repository()).await.expect("tags");
    assert_eq!(tags.len(), 1);
    assert_eq!(tags[0].commit, "3333333333333333333333333333333333333333");
}

#[tokio::test]
async fn read_file_decodes_base64_and_uses_the_reported_commit() {
    let server = TestServer::start(|request| {
        assert_eq!(
            request.path,
            "/api/v4/projects/acme%2Fpack/repository/files/pack.toml?ref=v1.0.0"
        );
        Response::json(
            r#"{"file_path":"pack.toml","encoding":"base64","content":"bmFtZSA9ICJwYWNrIg==","commit_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#,
        )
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
async fn read_file_resolves_the_commit_when_the_file_response_omits_it() {
    let server = TestServer::start(|request| match request.path.as_str() {
        "/api/v4/projects/acme%2Fpack/repository/files/pack.lock.json?ref=v1.0.0" => {
            Response::json(r#"{"file_path":"pack.lock.json","encoding":"base64","content":"eA=="}"#)
        }
        "/api/v4/projects/acme%2Fpack/repository/commits/v1.0.0" => {
            Response::json(r#"{"id":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}"#)
        }
        other => Response::json_status(404, &format!(r#"{{"message":"unexpected {other}"}}"#)),
    })
    .await;
    let client = make_client(&server, store_with_token(TOKEN).await);

    let file = client
        .read_file(&repository(), "pack.lock.json", Some("v1.0.0"))
        .await
        .expect("read");
    assert_eq!(file.bytes, b"x");
    assert_eq!(file.commit, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
}

#[tokio::test]
async fn latest_release_reads_the_first_release_and_its_links() {
    let server = TestServer::start(|request| match request.path.as_str() {
        "/api/v4/projects/acme%2Fpack/releases?per_page=1&order_by=released_at&sort=desc" => {
            Response::json(
                r#"[{
                    "tag_name": "v1.2.0",
                    "name": "1.2.0",
                    "description": "notes",
                    "assets": {"links": [
                        {"name":"pack.lpack","url":"https://gitlab.com/acme/pack/uploads/abc/pack.lpack","direct_asset_url":null}
                    ]},
                    "_links": {"self": "https://gitlab.com/acme/pack/-/releases/v1.2.0"}
                }]"#,
            )
        }
        "/api/v4/projects/acme%2Fpack/repository/tags/v1.2.0" => Response::json(
            r#"{"name":"v1.2.0","commit":{"id":"4444444444444444444444444444444444444444"}}"#,
        ),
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
    assert_eq!(release.body, "notes");
    assert!(!release.prerelease, "gitlab has no prerelease flag");
    assert_eq!(release.commit, "4444444444444444444444444444444444444444");
    assert_eq!(release.assets.len(), 1);
    assert_eq!(
        release.assets[0].download_url.as_str(),
        "https://gitlab.com/acme/pack/uploads/abc/pack.lpack"
    );
}

#[tokio::test]
async fn a_project_without_releases_falls_back_to_a_tag() {
    let server = TestServer::start(|request| match request.path.as_str() {
        "/api/v4/projects/acme%2Fpack/releases?per_page=1&order_by=released_at&sort=desc" => {
            Response::json("[]")
        }
        "/api/v4/projects/acme%2Fpack/repository/tags?per_page=1" => Response::json(
            r#"[{"name":"v0.9.0","commit":{"id":"5555555555555555555555555555555555555555"}}]"#,
        ),
        "/api/v4/projects/acme%2Fpack/repository/tags/v0.9.0" => Response::json(
            r#"{"name":"v0.9.0","commit":{"id":"5555555555555555555555555555555555555555"}}"#,
        ),
        other => Response::json_status(404, &format!(r#"{{"message":"unexpected {other}"}}"#)),
    })
    .await;
    let client = make_client(&server, store_with_token(TOKEN).await);

    let release = client
        .fetch_release(&repository(), ReleaseSelector::Latest)
        .await
        .expect("fallback");
    assert_eq!(release.tag, "v0.9.0");
    assert!(release.body.is_empty());
    assert!(release.assets.is_empty());
}

#[tokio::test]
async fn a_channel_resolves_through_the_encoded_pointer_path() {
    let encoded = "eyJzdGFibGUiOiJ2MS4yLjAifQ=="; // {"stable":"v1.2.0"}
    let server = TestServer::start(move |request| match request.path.as_str() {
        "/api/v4/projects/acme%2Fpack/repository/files/.clyro%2Fchannels.json" => Response::json(
            &format!(
                r#"{{"file_path":".clyro/channels.json","encoding":"base64","content":"{encoded}","commit_id":"cccccccccccccccccccccccccccccccccccccccc"}}"#
            ),
        ),
        "/api/v4/projects/acme%2Fpack/releases/v1.2.0" => Response::json(
            r#"{"tag_name":"v1.2.0","name":"1.2.0","description":"","assets":{"links":[]},"_links":{"self":"https://gitlab.com/acme/pack/-/releases/v1.2.0"}}"#,
        ),
        "/api/v4/projects/acme%2Fpack/repository/tags/v1.2.0" => Response::json(
            r#"{"name":"v1.2.0","commit":{"id":"6666666666666666666666666666666666666666"}}"#,
        ),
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
        .expect("channel");
    assert_eq!(release.tag, "v1.2.0");
    assert_eq!(release.commit, "6666666666666666666666666666666666666666");
}

#[tokio::test]
async fn publish_creates_one_commit_with_create_and_update_actions() {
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
        Some("https://gitlab.com/acme/pack/-/releases/v1.0.0".to_owned())
    );
    assert_eq!(published.assets.len(), 1);
    assert_eq!(
        published.assets[0].download_url.as_str(),
        "https://gitlab.com/acme/pack/-/releases/v1.0.0/downloads/pack.lpack"
    );
    assert_eq!(published.assets[0].size, b"archive-bytes".len() as u64);

    let requests = server.requests();
    let commit = requests
        .iter()
        .find(|request| request.path.ends_with("/repository/commits"))
        .expect("commit request")
        .json();
    assert_eq!(commit["branch"], "main");
    assert_eq!(commit["commit_message"], "publish pack 1.0.0");
    assert_eq!(commit["author_name"], "Clyro Publisher");
    assert_eq!(commit["author_email"], "publisher@example.com");
    assert!(commit.get("start_branch").is_none());
    let actions = commit["actions"].as_array().expect("actions");
    assert_eq!(actions.len(), 2);
    assert_eq!(actions[0]["action"], "create");
    assert_eq!(actions[0]["file_path"], "pack.toml");
    assert_eq!(actions[0]["encoding"], "text");
    assert_eq!(actions[0]["content"], "name = \"pack\"\n");
    assert_eq!(actions[1]["action"], "update");
    assert_eq!(actions[1]["file_path"], "overrides/icon.bin");
    assert_eq!(actions[1]["encoding"], "base64");
    assert_eq!(actions[1]["content"], "AJ+Slg==");

    let tag = requests
        .iter()
        .find(|request| request.path.ends_with("/repository/tags"))
        .expect("tag request")
        .json();
    assert_eq!(tag["tag_name"], "v1.0.0");
    assert_eq!(tag["ref"], NEW_COMMIT);
    assert_eq!(tag["message"], "pack 1.0.0");

    let release = requests
        .iter()
        .find(|request| request.path.ends_with("/releases") && request.method == "POST")
        .expect("release request")
        .json();
    assert_eq!(release["tag_name"], "v1.0.0");
    assert_eq!(release["name"], "1.0.0");
    assert_eq!(release["description"], "First stable pack release.");

    let upload = requests
        .iter()
        .find(|request| request.path.ends_with("/uploads"))
        .expect("upload");
    let content_type = upload.header("content-type").expect("multipart type");
    assert!(content_type.starts_with("multipart/form-data; boundary="));
    let body = upload.text();
    assert!(body.contains("name=\"file\""));
    assert!(body.contains("filename=\"pack.lpack\""));
    assert!(body.contains("archive-bytes"));

    let link = requests
        .iter()
        .find(|request| request.path.ends_with("/releases/v1.0.0/assets/links"))
        .expect("release link")
        .json();
    assert_eq!(link["name"], "pack.lpack");
    assert_eq!(
        link["url"],
        "https://gitlab.com/acme/pack/uploads/abcdef/pack.lpack"
    );

    assert!(
        requests
            .iter()
            .all(|request| request.path.contains("projects/acme%2Fpack")),
        "every call uses the encoded project path"
    );
}

#[tokio::test]
async fn publishing_a_new_branch_starts_it_from_the_default_branch() {
    let state = Arc::new(PublishState {
        new_branch: true,
        ..PublishState::default()
    });
    let server = TestServer::start(publish_handler(Arc::clone(&state))).await;
    let client = make_client(&server, store_with_token(TOKEN).await);

    let published = client.publish(&publish_request()).await.expect("publish");
    assert_eq!(published.commit, NEW_COMMIT);

    let commit = server
        .requests()
        .iter()
        .find(|request| request.path.ends_with("/repository/commits"))
        .expect("commit")
        .json();
    assert_eq!(commit["start_branch"], "main");
    assert!(commit.get("start_sha").is_none());
}

#[tokio::test]
async fn publish_emits_delete_actions_for_existing_deletions() {
    let server = TestServer::start(|request| {
        let method = request.method.as_str();
        let path = request.path.as_str();
        match (method, path) {
            ("GET", "/api/v4/projects/acme%2Fpack/repository/branches/main") => {
                Response::json(&format!(
                    r#"{{"name":"main","commit":{{"id":"{BASE_COMMIT}"}},"protected":true}}"#
                ))
            }
            ("GET", "/api/v4/projects/acme%2Fpack/repository/files/pack.toml?ref=main") => {
                Response::json_status(404, r#"{"message":"404 File Not Found"}"#)
            }
            (
                "GET",
                "/api/v4/projects/acme%2Fpack/repository/files/overrides%2Fold.toml?ref=main",
            ) => Response::json(
                r#"{"file_path":"overrides/old.toml","encoding":"base64","content":"b2xk","commit_id":"1111111111111111111111111111111111111111"}"#,
            ),
            (
                "GET",
                "/api/v4/projects/acme%2Fpack/repository/files/overrides%2Fgone.toml?ref=main",
            ) => Response::json_status(404, r#"{"message":"404 File Not Found"}"#),
            ("POST", "/api/v4/projects/acme%2Fpack/repository/commits") => {
                Response::json_status(201, &format!(r#"{{"id":"{NEW_COMMIT}"}}"#))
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

    let commit = server
        .requests()
        .into_iter()
        .find(|request| request.path == "/api/v4/projects/acme%2Fpack/repository/commits")
        .expect("commit request")
        .json();
    let actions = commit["actions"].as_array().expect("actions");
    assert_eq!(actions.len(), 2, "the missing deletion is skipped");

    let create = actions
        .iter()
        .find(|action| action["action"] == "create")
        .expect("create action");
    assert_eq!(create["file_path"], "pack.toml");
    assert_eq!(create["content"], "name = \"pack\"\n");

    let delete = actions
        .iter()
        .find(|action| action["action"] == "delete")
        .expect("delete action");
    assert_eq!(delete["file_path"], "overrides/old.toml");
    assert!(
        delete.get("content").is_none() && delete.get("encoding").is_none(),
        "a delete action must not send content or encoding: {delete}"
    );
}

#[tokio::test]
async fn publish_refuses_a_stale_base_commit_without_writing() {
    let state = Arc::new(PublishState::default());
    let server = TestServer::start(publish_handler(Arc::clone(&state))).await;
    let client = make_client(&server, store_with_token(TOKEN).await);

    let mut request = publish_request();
    request.base_commit = Some("ffffffffffffffffffffffffffffffffffffffff".to_owned());
    let error = client.publish(&request).await.expect_err("stale");
    assert!(matches!(error, RepositoryError::Conflict { .. }));
    assert_eq!(server.request_count(), 1);
}

#[tokio::test]
async fn a_429_on_the_commit_is_retried() {
    let state = Arc::new(PublishState {
        retry_first_commit: true,
        ..PublishState::default()
    });
    let server = TestServer::start(publish_handler(Arc::clone(&state))).await;
    let client = make_client(&server, store_with_token(TOKEN).await);

    let published = client.publish(&publish_request()).await.expect("publish");
    assert_eq!(published.commit, NEW_COMMIT);
    let commit_calls = server
        .requests()
        .iter()
        .filter(|request| request.path.ends_with("/repository/commits"))
        .count();
    assert_eq!(commit_calls, 2);
}

#[tokio::test]
async fn a_duplicate_tag_is_a_typed_conflict() {
    let state = Arc::new(PublishState::default());
    state.tag_status.store(400, Ordering::SeqCst);
    let server = TestServer::start(publish_handler(Arc::clone(&state))).await;
    let client = make_client(&server, store_with_token(TOKEN).await);

    let error = client
        .publish(&publish_request())
        .await
        .expect_err("duplicate");
    match error {
        RepositoryError::Conflict { detail, .. } => {
            assert!(detail.contains("already exists"), "detail: {detail}");
        }
        other => panic!("expected a conflict, got {other:?}"),
    }
}

#[tokio::test]
async fn auth_errors_are_typed_and_never_echo_the_token() {
    let server =
        TestServer::start(|_| Response::json_status(401, r#"{"message":"401 Unauthorized"}"#))
            .await;
    let client = make_client(&server, store_with_token(TOKEN).await);
    let error = client.inspect(&repository()).await.expect_err("401");
    assert!(matches!(error, RepositoryError::AuthDenied { .. }));
    assert!(!error.to_string().contains(TOKEN));
    assert!(!format!("{error:?}").contains(TOKEN));

    let anonymous = GitLabClient::new(
        GitLabConfig {
            api_base: server.url("/api/v4/"),
            retry: retry(),
            auth: GitLabAuth::Anonymous,
            ..GitLabConfig::default()
        },
        Arc::new(MemoryStore::new()),
    )
    .expect("client");
    let error = anonymous.inspect(&repository()).await.expect_err("401");
    assert!(matches!(error, RepositoryError::AuthRequired { .. }));

    let forbidden =
        TestServer::start(|_| Response::json_status(403, r#"{"message":"403 Forbidden"}"#)).await;
    let client = make_client(&forbidden, store_with_token(TOKEN).await);
    let error = client.inspect(&repository()).await.expect_err("403");
    assert!(matches!(error, RepositoryError::AuthDenied { .. }));
}

#[tokio::test]
async fn a_missing_project_is_a_typed_not_found() {
    let server =
        TestServer::start(|_| Response::json_status(404, r#"{"message":"404 Project Not Found"}"#))
            .await;
    let client = make_client(&server, store_with_token(TOKEN).await);
    let error = client.inspect(&repository()).await.expect_err("404");
    match error {
        RepositoryError::NotFound { kind, id, .. } => {
            assert_eq!(kind, "project");
            assert_eq!(id, "acme/pack");
        }
        other => panic!("expected not found, got {other:?}"),
    }
}

#[tokio::test]
async fn writing_without_a_token_fails_before_any_request() {
    let server = TestServer::start(publish_handler(Arc::new(PublishState::default()))).await;
    let client = GitLabClient::new(
        GitLabConfig {
            api_base: server.url("/api/v4/"),
            retry: retry(),
            ..GitLabConfig::default()
        },
        Arc::new(MemoryStore::new()),
    )
    .expect("client");

    let error = client
        .publish(&publish_request())
        .await
        .expect_err("no token");
    assert!(matches!(error, RepositoryError::AuthRequired { .. }));
    assert_eq!(server.request_count(), 0);
}
