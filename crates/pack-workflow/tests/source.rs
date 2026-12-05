//! Source acquisition tests: URL downloads, Git checkouts, provenance, cleanup
//! and the install wrapper. Everything runs against a loopback origin and local
//! Git repositories; no test touches the public network.

mod support;

use std::path::Path;

use launcher_core::InstanceId;
use launcher_install::CancelToken;
use pack_core::{PackLock, PackManifest};
use pack_format_api::FormatKind;
use pack_workflow::{
    GitSelector, ImportSource, ImportWorkflow, InstallTarget, SourceKind, SourceReview,
    WorkflowError, registry::ImporterRegistry,
};
use repository_git::{CommitId, CommitIdentity, GitConfig, RepositoryWriter, TagMode, TagSpec};
use support::{TestEnv, direct_artifact, lock, manifest, sha256, zip_bytes};

fn instance(id: &str) -> InstanceId {
    InstanceId::parse(id).expect("instance id")
}

fn workflow(env: &TestEnv) -> ImportWorkflow {
    ImportWorkflow::new(
        ImporterRegistry::new(),
        env.installer.clone(),
        env.manager.clone(),
        env.storage.clone(),
        env.staging_root(),
    )
}

fn mrpack_index() -> Vec<u8> {
    let bytes = b"mod-bytes";
    serde_json::json!({
        "formatVersion": 1,
        "game": "minecraft",
        "versionId": "1.0.0",
        "name": "URL Pack",
        "summary": "fixture",
        "files": [{
            "path": "mods/a.jar",
            "hashes": { "sha1": support::sha1(bytes), "sha512": support::sha512(bytes) },
            "env": { "client": "required", "server": "required" },
            "downloads": ["https://cdn.example.org/a.jar"],
            "fileSize": bytes.len(),
        }],
        "dependencies": { "minecraft": "1.21.1" }
    })
    .to_string()
    .into_bytes()
}

fn identity() -> CommitIdentity {
    CommitIdentity {
        name: "Tester".to_owned(),
        email: "tester@example.org".to_owned(),
        time_unix: 1_700_000_000,
        offset_minutes: 0,
    }
}

/// Creates a normal local repository with the given files, commits them and
/// returns the commit id. A normal repository is a valid local Git remote, so
/// the production clone path runs unchanged.
fn commit_repo(root: &Path, files: &[(&str, &[u8])], tag: Option<&str>) -> CommitId {
    let writer = RepositoryWriter::init(root, "main").expect("init repo");
    for (path, bytes) in files {
        writer.stage_bytes(path, bytes, false).expect("stage file");
    }
    let identity = identity();
    let commit = writer
        .commit("pack fixture", &identity, &identity)
        .expect("commit");
    if let Some(tag) = tag {
        writer
            .tag(&TagSpec {
                name: tag.to_owned(),
                target: commit.clone(),
                mode: TagMode::Lightweight,
                force: false,
            })
            .expect("tag");
    }
    commit
}

fn write_pack_repo(root: &Path, manifest: &PackManifest, lock: &PackLock) -> CommitId {
    let manifest = pack_core::io::serialize_manifest(manifest).expect("manifest toml");
    let lock = pack_core::io::serialize_lock(lock).expect("lock json");
    commit_repo(
        root,
        &[
            ("pack.toml", manifest.as_bytes()),
            ("pack.lock.json", lock.as_bytes()),
        ],
        Some("v1.0.0"),
    )
}

fn cache_root(env: &TestEnv) -> std::path::PathBuf {
    env.temp.path().join("source-cache")
}

#[tokio::test]
async fn git_transport_config_is_forwarded_to_the_workflow() {
    let env = TestEnv::new().await;
    assert!(workflow(&env).git_config().is_automatic());

    let git = GitConfig::with_proxy("http://127.0.0.1:3128").expect("valid proxy");
    let workflow = workflow(&env).with_git_config(git);
    assert_eq!(
        workflow.git_config().proxy_endpoint().as_deref(),
        Some("http://127.0.0.1:3128")
    );
    assert!(!workflow.git_config().is_automatic());
}

#[tokio::test]
async fn imports_an_mrpack_by_url_and_records_provenance() {
    let env = TestEnv::new().await;
    let workflow = workflow(&env);
    let cache = cache_root(&env);

    let archive = zip_bytes(&[("modrinth.index.json", &mrpack_index())]);
    env.server.put("/pack.mrpack", archive.clone());
    let source = ImportSource::Url {
        url: env.server.url("/pack.mrpack"),
        expected_sha256: Some(sha256(&archive)),
    };

    let reviewed: SourceReview = workflow
        .review_source(&source, &cache, &Default::default())
        .await
        .expect("review by URL");

    assert_eq!(reviewed.review.format, FormatKind::Modrinth);
    assert_eq!(reviewed.provenance.kind, SourceKind::Url);
    assert_eq!(
        reviewed.provenance.sha256.as_deref(),
        Some(sha256(&archive).as_str())
    );
    assert!(reviewed.local_root.starts_with(&cache));
    assert!(reviewed.local_root.is_file());
    assert!(reviewed.review.workspace.exists());
    assert!(env.server.requests() >= 1);

    let downloaded = reviewed.local_root.clone();
    drop(reviewed);
    assert!(
        !downloaded.exists(),
        "the downloaded archive must be removed"
    );
    assert_eq!(
        std::fs::read_dir(&cache).expect("cache").count(),
        0,
        "no temporary tree may survive a dropped review"
    );
}

#[tokio::test]
async fn rejects_a_hash_mismatch() {
    let env = TestEnv::new().await;
    let workflow = workflow(&env);
    let archive = zip_bytes(&[("modrinth.index.json", &mrpack_index())]);
    env.server.put("/pack.mrpack", archive);
    let source = ImportSource::Url {
        url: env.server.url("/pack.mrpack"),
        expected_sha256: Some("0".repeat(64)),
    };

    let error = workflow
        .prepare_source(&source, &cache_root(&env))
        .await
        .expect_err("hash mismatch must fail");
    assert!(matches!(error, WorkflowError::SourceHashMismatch { .. }));
    assert_eq!(error.code(), "source_hash_mismatch");
}

#[tokio::test]
async fn rejects_plain_http_for_a_non_loopback_host() {
    let env = TestEnv::new().await;
    let workflow = workflow(&env);
    let source = ImportSource::url("http://10.0.0.5/pack.mrpack");

    let error = workflow
        .prepare_source(&source, &cache_root(&env))
        .await
        .expect_err("plain HTTP must be rejected");
    match &error {
        WorkflowError::SourceRejected { reason } => assert!(reason.contains("HTTPS")),
        other => panic!("expected a rejected source, got {other:?}"),
    }
    // No request was made: the policy failed before a client existed.
    assert_eq!(env.server.requests(), 0);
}

#[tokio::test]
async fn rejects_an_html_response_instead_of_a_pack() {
    let env = TestEnv::new().await;
    let workflow = workflow(&env);
    env.server.put(
        "/pack.zip",
        b"<!DOCTYPE html><html><body>not a pack</body></html>".to_vec(),
    );

    let error = workflow
        .prepare_source(
            &ImportSource::url(env.server.url("/pack.zip")),
            &cache_root(&env),
        )
        .await
        .expect_err("HTML must not be treated as an archive");
    assert!(matches!(error, WorkflowError::SourceNotArchive { .. }));
    assert_eq!(error.code(), "source_not_archive");
}

#[tokio::test]
async fn imports_a_pack_from_a_git_tag_and_a_git_commit() {
    let env = TestEnv::new().await;
    let workflow = workflow(&env);
    let cache = cache_root(&env);
    let repo = env.temp.path().join("git-pack");
    let manifest = manifest("com.example.git", "1.0.0", "1.21.1");
    let lock = lock(
        "com.example.git",
        "1.0.0",
        "1.21.1",
        Vec::new(),
        Default::default(),
    );
    let commit = write_pack_repo(&repo, &manifest, &lock);

    let by_tag = ImportSource::Git {
        repository: repo.display().to_string(),
        selector: GitSelector::Tag("v1.0.0".to_owned()),
        path: None,
    };
    let reviewed = workflow
        .review_source(&by_tag, &cache, &Default::default())
        .await
        .expect("review by tag");
    assert_eq!(reviewed.review.format, FormatKind::Native);
    assert_eq!(reviewed.provenance.kind, SourceKind::Git);
    assert_eq!(reviewed.provenance.selector.as_deref(), Some("tag v1.0.0"));
    assert_eq!(reviewed.provenance.commit.as_deref(), Some(commit.as_str()));
    assert_eq!(reviewed.provenance.tag(), Some("v1.0.0"));
    let checkout = reviewed.local_root.clone();
    assert!(checkout.join("pack.toml").is_file());
    drop(reviewed);
    assert!(!checkout.exists(), "the checkout must be removed");

    let by_commit = ImportSource::Git {
        repository: repo.display().to_string(),
        selector: GitSelector::Commit(commit.to_string()),
        path: None,
    };
    let prepared = workflow
        .prepare_source(&by_commit, &cache)
        .await
        .expect("prepare by commit");
    assert_eq!(
        prepared.provenance.selector.as_deref(),
        Some(format!("commit {commit}").as_str())
    );
    assert_eq!(prepared.provenance.commit.as_deref(), Some(commit.as_str()));
    // The bare mirror is reused, not cloned twice.
    assert!(cache.join("git").is_dir());
}

#[tokio::test]
async fn git_source_without_pack_toml_is_a_typed_error() {
    let env = TestEnv::new().await;
    let workflow = workflow(&env);
    let repo = env.temp.path().join("not-a-pack");
    commit_repo(&repo, &[("README.md", b"hello")], Some("v1"));

    let source = ImportSource::Git {
        repository: repo.display().to_string(),
        selector: GitSelector::Tag("v1".to_owned()),
        path: None,
    };
    let error = workflow
        .prepare_source(&source, &cache_root(&env))
        .await
        .expect_err("a repository without pack.toml must fail");
    assert!(matches!(
        error,
        WorkflowError::MissingSourceDocument {
            document: "pack.toml",
            ..
        }
    ));
    assert_eq!(error.code(), "missing_source_document");
}

#[tokio::test]
async fn git_subpath_traversal_is_rejected() {
    let env = TestEnv::new().await;
    let workflow = workflow(&env);
    let repo = env.temp.path().join("git-traversal");
    let manifest = manifest("com.example.sub", "1.0.0", "1.21.1");
    let lock = lock(
        "com.example.sub",
        "1.0.0",
        "1.21.1",
        Vec::new(),
        Default::default(),
    );
    write_pack_repo(&repo, &manifest, &lock);

    let source = ImportSource::Git {
        repository: repo.display().to_string(),
        selector: GitSelector::Tag("v1.0.0".to_owned()),
        path: Some("../outside".to_owned()),
    };
    let error = workflow
        .prepare_source(&source, &cache_root(&env))
        .await
        .expect_err("traversal must be rejected");
    assert!(matches!(error, WorkflowError::UnsafeSourcePath { .. }));
    assert_eq!(error.code(), "unsafe_source_path");
}

#[tokio::test]
async fn installs_a_git_source_end_to_end_and_keeps_provenance() {
    let env = TestEnv::new().await;
    let workflow = workflow(&env);
    let cache = cache_root(&env);
    let id = instance("git-installed");
    let bytes = b"remote mod".to_vec();
    env.server.put("/mods/a.jar", bytes.clone());
    let url = env.server.url("/mods/a.jar");
    env.set_provider_file(
        &url,
        support::provider_file("direct-http", "a.jar", url.clone(), &bytes),
    );

    let manifest = manifest("com.example.git-install", "1.0.0", "1.21.1");
    let lock = lock(
        "com.example.git-install",
        "1.0.0",
        "1.21.1",
        vec![direct_artifact("a", "mods/a.jar", &url, &bytes)],
        Default::default(),
    );
    let repo = env.temp.path().join("git-install");
    let commit = write_pack_repo(&repo, &manifest, &lock);
    let source = ImportSource::Git {
        repository: repo.display().to_string(),
        selector: GitSelector::Tag("v1.0.0".to_owned()),
        path: None,
    };

    let outcome = workflow
        .install_source(&source, &cache, &InstallTarget::new(id.clone()))
        .await
        .expect("install from Git");

    assert_eq!(outcome.pack_id, "com.example.git-install");
    assert_eq!(outcome.artifacts, 1);
    let game_file = env
        .manager
        .paths(&id)
        .expect("paths")
        .game_dir()
        .join("mods/a.jar");
    assert_eq!(std::fs::read(game_file).expect("installed file"), bytes);

    let provenance_path = env
        .manager
        .paths(&id)
        .expect("paths")
        .state_dir()
        .join("pack/provenance.json");
    let provenance: pack_workflow::ImportProvenance =
        serde_json::from_slice(&std::fs::read(&provenance_path).expect("provenance file"))
            .expect("provenance json");
    let source = provenance.source.expect("source provenance");
    assert_eq!(source.kind, SourceKind::Git);
    assert_eq!(source.commit.as_deref(), Some(commit.as_str()));
    assert_eq!(provenance.origin_kind.as_deref(), Some("git"));
    let remote = provenance.remote.expect("git remote provenance");
    assert_eq!(remote.provider, "git");
    assert_eq!(remote.reference, commit.as_str());
    assert_eq!(remote.tag.as_deref(), Some("v1.0.0"));

    let entries: Vec<_> = std::fs::read_dir(&cache)
        .expect("cache")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert_eq!(entries, vec![std::ffi::OsString::from("git")]);
}

#[tokio::test]
async fn a_cancelled_install_still_cleans_the_checkout() {
    let env = TestEnv::new().await;
    let workflow = workflow(&env);
    let cache = cache_root(&env);
    let id = instance("git-cancelled");
    let manifest = manifest("com.example.git-cancel", "1.0.0", "1.21.1");
    let lock = lock(
        "com.example.git-cancel",
        "1.0.0",
        "1.21.1",
        Vec::new(),
        Default::default(),
    );
    let repo = env.temp.path().join("git-cancel");
    write_pack_repo(&repo, &manifest, &lock);
    let source = ImportSource::Git {
        repository: repo.display().to_string(),
        selector: GitSelector::Tag("v1.0.0".to_owned()),
        path: None,
    };
    let cancel = CancelToken::new();
    cancel.cancel();

    let error = workflow
        .install_source_cancellable(&source, &cache, &InstallTarget::new(id), cancel)
        .await
        .expect_err("a cancelled install must fail");
    assert!(matches!(error, WorkflowError::Install(_)));
    let entries: Vec<_> = std::fs::read_dir(&cache)
        .expect("cache")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert_eq!(entries, vec![std::ffi::OsString::from("git")]);
}
