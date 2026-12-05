//! Real bare-repository fixtures: no mocks, no `git.exe`.

use std::path::PathBuf;

use git2::build::RepoBuilder;
use git2::{IndexAddOption, Repository, Signature};
use launcher_utils::{HashAlgorithm, hash_file};
use pack_core::{ArtifactHashes, ArtifactSource};
use pack_resolver::ContentProvider;
use provider_git::{GitError, GitProvider, GitProviderConfig};
use tempfile::TempDir;

struct Fixture {
    _dir: TempDir,
    bare: PathBuf,
    commit: String,
}

fn fixture(files: &[(&str, &[u8])]) -> Fixture {
    let dir = TempDir::new().expect("temp");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).expect("work");

    let repo = Repository::init(&work).expect("init");
    for (path, bytes) in files {
        let target = work.join(path);
        std::fs::create_dir_all(target.parent().expect("parent")).expect("dirs");
        std::fs::write(&target, bytes).expect("write");
    }

    let mut index = repo.index().expect("index");
    index
        .add_all(["*"].iter(), IndexAddOption::DEFAULT, None)
        .expect("add");
    index.write().expect("index write");
    let tree_id = index.write_tree().expect("tree");
    let tree = repo.find_tree(tree_id).expect("find tree");
    let signature = Signature::now("Tester", "tester@example.org").expect("sig");
    let commit = repo
        .commit(Some("HEAD"), &signature, &signature, "fixture", &tree, &[])
        .expect("commit");

    let bare = dir.path().join("source.git");
    RepoBuilder::new()
        .bare(true)
        .clone(work.to_str().expect("utf8"), &bare)
        .expect("bare clone");

    Fixture {
        _dir: dir,
        bare,
        commit: commit.to_string(),
    }
}

fn provider(fixture: &Fixture) -> GitProvider {
    GitProvider::new(fixture._dir.path().join("cache")).expect("provider")
}

fn repository(fixture: &Fixture) -> String {
    fixture.bare.to_string_lossy().into_owned()
}

#[tokio::test]
async fn resolves_a_blob_into_the_content_cache() {
    let fixture = fixture(&[("artifacts/a.jar", b"jar bytes")]);
    let provider = provider(&fixture);

    let resolved = provider
        .resolve_blob_with(
            &repository(&fixture),
            &fixture.commit,
            "artifacts/a.jar",
            None,
        )
        .await
        .expect("resolve");

    assert_eq!(resolved.provider.as_str(), "git");
    assert_eq!(resolved.filename, "a.jar");
    assert_eq!(resolved.size, 9);
    assert_eq!(resolved.url, None);
    assert!(resolved.distribution_allowed);

    let local = resolved.local_path.expect("local path");
    assert_eq!(std::fs::read(&local).expect("read"), b"jar bytes");
    let expected = hash_file(HashAlgorithm::Sha256, &local).expect("hash");
    assert_eq!(resolved.hashes.sha256(), Some(expected.as_str()));

    let source = ArtifactSource::Git {
        repository: repository(&fixture),
        commit: fixture.commit.clone(),
        path: "artifacts/a.jar".to_owned(),
    };
    let via_trait = provider.resolve_file(&source).await.expect("trait resolve");
    assert_eq!(via_trait.local_path, Some(local));
}

#[tokio::test]
async fn missing_path_and_commit_are_typed() {
    let fixture = fixture(&[("a.jar", b"a")]);
    let provider = provider(&fixture);

    let error = provider
        .resolve_blob_with(&repository(&fixture), &fixture.commit, "missing.jar", None)
        .await
        .expect_err("missing path");
    assert!(matches!(error, GitError::PathMissing { .. }));
    assert_eq!(error.code(), "git_path_missing");

    let error = provider
        .resolve_blob_with(&repository(&fixture), &"b".repeat(40), "a.jar", None)
        .await
        .expect_err("missing commit");
    assert!(matches!(error, GitError::CommitNotFound { .. }));
    assert_eq!(error.code(), "git_commit_not_found");
}

#[tokio::test]
async fn rejects_a_hash_mismatch() {
    let fixture = fixture(&[("a.jar", b"content")]);
    let provider = provider(&fixture);
    let expected = ArtifactHashes::from_sha256("0".repeat(64));

    let error = provider
        .resolve_blob_with(
            &repository(&fixture),
            &fixture.commit,
            "a.jar",
            Some(&expected),
        )
        .await
        .expect_err("hash mismatch");
    assert!(matches!(error, GitError::HashMismatch { .. }));
    assert_eq!(error.code(), "git_hash_mismatch");
}

#[tokio::test]
async fn refuses_a_blob_above_the_limit() {
    let big = vec![7u8; 1024];
    let fixture = fixture(&[("big.bin", big.as_slice())]);
    let config = GitProviderConfig::new(fixture._dir.path().join("cache")).with_max_blob_bytes(64);
    let provider = GitProvider::with_config(config).expect("provider");

    let error = provider
        .resolve_blob_with(&repository(&fixture), &fixture.commit, "big.bin", None)
        .await
        .expect_err("too large");
    assert!(matches!(error, GitError::TooLarge { .. }));
    assert_eq!(error.code(), "git_blob_too_large");
}

#[tokio::test]
async fn requires_a_full_immutable_commit() {
    let fixture = fixture(&[("a.jar", b"a")]);
    let provider = provider(&fixture);

    for commit in ["main", "HEAD", "abc1234", &fixture.commit[..39]] {
        let error = provider
            .resolve_blob_with(&repository(&fixture), commit, "a.jar", None)
            .await
            .expect_err(commit);
        assert!(matches!(error, GitError::InvalidCommit { .. }), "{commit}");
    }
}

#[tokio::test]
async fn repository_traversal_path_is_rejected() {
    let fixture = fixture(&[("a.jar", b"a")]);
    let provider = provider(&fixture);
    let error = provider
        .resolve_blob_with(&repository(&fixture), &fixture.commit, "../a.jar", None)
        .await
        .expect_err("traversal");
    assert!(matches!(error, GitError::InvalidPath { .. }));
}

#[test]
fn provider_config_is_validated() {
    let dir = TempDir::new().expect("temp");
    let config = GitProviderConfig::new(dir.path());
    assert!(config.validate().is_ok());
    assert!(GitProviderConfig::new("relative/cache").validate().is_err());
}
