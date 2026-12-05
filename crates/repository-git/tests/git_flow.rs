//! End-to-end tests against local bare repositories.
//!
//! Fixtures are built with libgit2 itself, never with the system `git` binary.
//! That keeps the tests honest: the same transport implementation that
//! production uses creates the refs, commits, tags and packs they read back.

use std::path::{Path, PathBuf};

use credential_store::MemoryStore;
use repository_git::{
    AuthSource, CheckoutLimits, ClonePolicy, CommitId, CommitIdentity, FetchPolicy,
    GitErrorCategory, LoadedCredentials, PushRefSpec, RefSelector, RemoteRef, RepositoryCache,
    RepositoryWriter, StageLimits, TagMode, TagSpec, TreeEntryKind, checkout, list_branches,
    list_tags, list_tree, log, read_file_at, resolve, verify_commit,
};
use tempfile::TempDir;

const PACK_V1: &str = "name = \"demo\"\nversion = \"1.0.0\"\n";
const PACK_V2: &str = "name = \"demo\"\nversion = \"1.1.0\"\n";

fn identity(name: &str) -> CommitIdentity {
    CommitIdentity {
        name: name.to_owned(),
        email: format!("{name}@example.com"),
        time_unix: 1_700_000_000,
        offset_minutes: 0,
    }
}

fn bare_repo(dir: &Path) -> PathBuf {
    let path = dir.join("bare.git");
    std::fs::create_dir_all(&path).unwrap();
    git2::Repository::init_bare(&path).unwrap();
    path
}

fn file_url(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    if text.starts_with('/') {
        format!("file://{text}")
    } else {
        format!("file:///{text}")
    }
}

fn remote(path: &Path, selector: RefSelector) -> RemoteRef {
    RemoteRef::new(file_url(path))
        .unwrap()
        .with_selector(selector)
}

fn seed_repo(dir: &Path, bare: &Path) -> (RepositoryWriter, CommitId) {
    let writer = RepositoryWriter::init(dir.join("work"), "main").unwrap();
    writer
        .stage_bytes("pack.toml", PACK_V1.as_bytes(), false)
        .unwrap();
    writer
        .stage_bytes("config/example.txt", b"hello", false)
        .unwrap();
    let commit = writer
        .commit("release 1.0.0", &identity("Alice"), &identity("Alice"))
        .unwrap();

    let target = remote(bare, RefSelector::Default);
    writer
        .push(
            &target,
            &[PushRefSpec::branch("main").unwrap()],
            &LoadedCredentials::none(),
            false,
        )
        .unwrap();
    (writer, commit)
}

fn raw_tree_commit(
    repository: &git2::Repository,
    parent: git2::Oid,
    entries: &[(&str, &str, git2::Oid)],
    refname: &str,
) -> git2::Oid {
    let mut raw = Vec::new();
    for (mode, name, oid) in entries {
        raw.extend_from_slice(format!("{mode} {name}\0").as_bytes());
        raw.extend_from_slice(oid.as_bytes());
    }
    let tree_oid = repository
        .odb()
        .unwrap()
        .write(git2::ObjectType::Tree, &raw)
        .unwrap();
    let tree = repository.find_tree(tree_oid).unwrap();
    let signature = git2::Signature::new(
        "Evil",
        "evil@example.com",
        &git2::Time::new(1_700_000_000, 0),
    )
    .unwrap();
    let parent = repository.find_commit(parent).unwrap();
    repository
        .commit(
            Some(refname),
            &signature,
            &signature,
            "hostile tree",
            &tree,
            &[&parent],
        )
        .unwrap()
}

#[tokio::test]
async fn clone_read_tag_fetch_and_publish() {
    let temp = TempDir::new().unwrap();
    let bare = bare_repo(temp.path());
    let (writer, first) = seed_repo(temp.path(), &bare);

    let store = MemoryStore::new();
    let cache = RepositoryCache::new(temp.path().join("cache"));
    let branch_remote = remote(&bare, RefSelector::branch("main").unwrap());

    let cached = cache
        .ensure_cloned(&branch_remote, &store, ClonePolicy::default())
        .await
        .unwrap();
    assert!(!cached.is_shallow());
    assert_eq!(resolve(&cached, &branch_remote.selector).unwrap(), first);

    // read a file at an explicit commit
    let file = read_file_at(&cached, &first, "pack.toml", 1024).unwrap();
    assert_eq!(file.as_str(), Some(PACK_V1));
    assert_eq!(verify_commit(&cached, first.as_str()).unwrap().id, first);

    // tree listing includes files and directories
    let tree = list_tree(&cached, &first, Default::default()).unwrap();
    assert!(tree.iter().any(|entry| entry.path == "pack.toml"));
    assert!(
        tree.iter()
            .any(|entry| entry.path == "config" && entry.kind == TreeEntryKind::Tree)
    );

    // log metadata
    let history = log(&cached, &first, 10).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].summary, "release 1.0.0");
    assert_eq!(history[0].author.name, "Alice");

    // annotated tag, push it, fetch it back
    let tag = TagSpec {
        name: "v1.0.0".to_owned(),
        target: first.clone(),
        mode: TagMode::Annotated {
            message: "first release".to_owned(),
            tagger: identity("Alice"),
        },
        force: false,
    };
    writer.tag(&tag).unwrap();
    writer
        .tag(&TagSpec {
            name: "v1.0.0-light".to_owned(),
            target: first.clone(),
            mode: TagMode::Lightweight,
            force: false,
        })
        .unwrap();
    writer
        .push(
            &remote(&bare, RefSelector::Default),
            &[
                PushRefSpec::tag("v1.0.0").unwrap(),
                PushRefSpec::tag("v1.0.0-light").unwrap(),
            ],
            &LoadedCredentials::none(),
            false,
        )
        .unwrap();

    let outcome = cache
        .fetch(&cached, &branch_remote, &store, FetchPolicy::default())
        .await
        .unwrap();
    assert!(outcome.fetched && !outcome.offline);

    let tags = list_tags(&cached).unwrap();
    assert_eq!(tags.len(), 2);
    let annotated = tags.iter().find(|tag| tag.name == "v1.0.0").unwrap();
    assert!(annotated.annotated);
    assert_eq!(annotated.target, first);
    assert_eq!(annotated.message.as_deref(), Some("first release"));
    assert!(annotated.tag_object.is_some());

    let lightweight = tags.iter().find(|tag| tag.name == "v1.0.0-light").unwrap();
    assert!(!lightweight.annotated);
    assert_eq!(lightweight.target, first);
    assert!(lightweight.tag_object.is_none());

    let tag_commit = resolve(&cached, &RefSelector::tag("v1.0.0").unwrap()).unwrap();
    assert_eq!(tag_commit, first);
    assert_eq!(
        read_file_at(&cached, &tag_commit, "pack.toml", 1024)
            .unwrap()
            .as_str(),
        Some(PACK_V1)
    );

    // new commit on main, push, fetch, resolve
    writer
        .stage_bytes("pack.toml", PACK_V2.as_bytes(), false)
        .unwrap();
    let second = writer
        .commit("release 1.1.0", &identity("Alice"), &identity("Alice"))
        .unwrap();
    writer
        .push(
            &remote(&bare, RefSelector::Default),
            &[PushRefSpec::branch("main").unwrap()],
            &LoadedCredentials::none(),
            false,
        )
        .unwrap();

    cache
        .fetch(&cached, &branch_remote, &store, FetchPolicy::default())
        .await
        .unwrap();
    let head = resolve(&cached, &branch_remote.selector).unwrap();
    assert_eq!(head, second);
    assert_ne!(head, first);
    assert_eq!(
        read_file_at(&cached, &second, "pack.toml", 1024)
            .unwrap()
            .as_str(),
        Some(PACK_V2)
    );
    assert_eq!(
        read_file_at(&cached, &first, "pack.toml", 1024)
            .unwrap()
            .as_str(),
        Some(PACK_V1)
    );

    let branches = list_branches(&cached).unwrap();
    let main = branches
        .iter()
        .find(|branch| branch.name == "main")
        .unwrap();
    assert_eq!(main.target, second);
    assert!(main.is_head);

    // checkout a tag into a fresh staging directory
    let staging = temp.path().join("staging");
    let report = checkout(&cached, &tag_commit, &staging, CheckoutLimits::default()).unwrap();
    assert_eq!(report.files, 2);
    assert_eq!(
        std::fs::read_to_string(staging.join("pack.toml")).unwrap(),
        PACK_V1
    );
    assert_eq!(
        std::fs::read_to_string(staging.join("config/example.txt")).unwrap(),
        "hello"
    );

    // a missing ref is typed, not a generic backend error
    let missing = resolve(&cached, &RefSelector::branch("does-not-exist").unwrap()).unwrap_err();
    assert_eq!(missing.category(), GitErrorCategory::NotFound);

    // a damaged cache is detected and re-cloned
    std::fs::write(cached.path().join("HEAD"), b"not a ref").unwrap();
    let recovered = cache
        .ensure_cloned(&branch_remote, &store, ClonePolicy::default())
        .await
        .unwrap();
    assert_eq!(
        resolve(&recovered, &branch_remote.selector).unwrap(),
        second
    );
}

#[tokio::test]
async fn hostile_tree_entries_are_rejected() {
    let temp = TempDir::new().unwrap();
    let bare = bare_repo(temp.path());
    let (_writer, first) = seed_repo(temp.path(), &bare);

    let work = git2::Repository::open(temp.path().join("work")).unwrap();
    let evil_blob = work.blob(b"../../escape").unwrap();
    let parent = git2::Oid::from_str(first.as_str()).unwrap();
    let traversal = raw_tree_commit(
        &work,
        parent,
        &[("100644", "..", evil_blob)],
        "refs/heads/traversal",
    );
    let symlink = raw_tree_commit(
        &work,
        parent,
        &[("120000", "link", evil_blob)],
        "refs/heads/symlink",
    );

    for (branch, _) in [("traversal", traversal), ("symlink", symlink)] {
        let target = remote(&bare, RefSelector::branch(branch).unwrap());
        let writer = RepositoryWriter::open(temp.path().join("work")).unwrap();
        writer
            .push(
                &target,
                &[PushRefSpec::branch(branch).unwrap()],
                &LoadedCredentials::none(),
                false,
            )
            .unwrap();
    }

    let store = MemoryStore::new();
    let cache = RepositoryCache::new(temp.path().join("cache"));
    let main = remote(&bare, RefSelector::branch("main").unwrap());
    let cached = cache
        .ensure_cloned(&main, &store, ClonePolicy::default())
        .await
        .unwrap();
    cache
        .fetch(&cached, &main, &store, FetchPolicy::default())
        .await
        .unwrap();

    let traversal_commit = resolve(&cached, &RefSelector::branch("traversal").unwrap()).unwrap();
    let error = list_tree(&cached, &traversal_commit, Default::default()).unwrap_err();
    assert_eq!(error.category(), GitErrorCategory::UnsafePath);

    let symlink_commit = resolve(&cached, &RefSelector::branch("symlink").unwrap()).unwrap();
    let entries = list_tree(&cached, &symlink_commit, Default::default()).unwrap();
    assert!(
        entries
            .iter()
            .any(|entry| entry.path == "link" && entry.kind == TreeEntryKind::Symlink)
    );

    let staging = temp.path().join("symlink-staging");
    let error = checkout(
        &cached,
        &symlink_commit,
        &staging,
        CheckoutLimits::default(),
    )
    .unwrap_err();
    assert_eq!(error.category(), GitErrorCategory::Unsupported);
    assert!(!staging.join("link").exists());
}

#[tokio::test]
async fn credentials_required_and_secret_free_errors() {
    let temp = TempDir::new().unwrap();
    let bare = bare_repo(temp.path());
    let (_writer, _commit) = seed_repo(temp.path(), &bare);
    let store = MemoryStore::new();

    let credential = credential_store::CredentialId::oauth("github", "alice").unwrap();
    let private = remote(&bare, RefSelector::branch("main").unwrap())
        .with_auth(AuthSource::token("x-access-token", credential).unwrap());
    let cache = RepositoryCache::new(temp.path().join("cache-missing-token"));
    let error = cache
        .ensure_cloned(&private, &store, ClonePolicy::default())
        .await
        .unwrap_err();
    assert_eq!(error.category(), GitErrorCategory::AuthRequired);
    assert!(!format!("{error:?}").contains("github"));

    // unreachable HTTPS with userinfo and query: the failure must not echo them
    let leaky =
        RemoteRef::new("https://alice:topsecret@127.0.0.1:1/pack.git?token=topsecret").unwrap();
    let cache = RepositoryCache::new(temp.path().join("cache-leak"));
    let error = cache
        .ensure_cloned(&leaky, &store, ClonePolicy::default())
        .await
        .unwrap_err();
    let rendered = format!("{error} {error:?}");
    assert!(!rendered.contains("topsecret"));
    assert!(!rendered.contains("alice"));
    assert!(
        matches!(
            error.category(),
            GitErrorCategory::Network | GitErrorCategory::AuthRequired
        ),
        "unexpected category: {error:?}"
    );

    // stage limits are real and typed
    let staging = temp.path().join("stage");
    let writer = RepositoryWriter::init(&staging, "main").unwrap();
    let error = writer
        .stage_file_from(temp.path().join("work/pack.toml"), "pack.toml", 1)
        .unwrap_err();
    assert_eq!(error.category(), GitErrorCategory::TooLarge);

    // empty commit message is rejected before touching the repo
    let error = writer
        .commit("   ", &identity("Alice"), &identity("Alice"))
        .unwrap_err();
    assert_eq!(error.category(), GitErrorCategory::Invalid);

    // keep the writer alive for the whole test so the worktree is not dropped early
    drop(writer);
}

#[tokio::test]
async fn shallow_clone_is_used_only_where_safe() {
    let temp = TempDir::new().unwrap();
    let bare = bare_repo(temp.path());
    let (_writer, first) = seed_repo(temp.path(), &bare);

    let store = MemoryStore::new();
    let cache = RepositoryCache::new(temp.path().join("cache"));
    let branch = remote(&bare, RefSelector::branch("main").unwrap());
    let cached = cache
        .ensure_cloned(
            &branch,
            &store,
            ClonePolicy {
                mode: repository_git::CloneMode::Shallow { depth: 1 },
                allow_offline_reuse: true,
            },
        )
        .await
        .unwrap();
    // libgit2's local transport cannot shallow-fetch, so this fixture falls back
    // to a full clone. The shallow path is exercised by HTTPS/SSH remotes.
    assert!(!cached.is_shallow());
    assert_eq!(resolve(&cached, &branch.selector).unwrap(), first);

    // a commit selector forces a full clone path
    let commit_remote = remote(&bare, RefSelector::Commit(first.clone()));
    let full = cache
        .ensure_cloned(&commit_remote, &store, ClonePolicy::default())
        .await
        .unwrap();
    assert_eq!(resolve(&full, &commit_remote.selector).unwrap(), first);

    // staging rejects a non-empty destination instead of clobbering it
    let staging = temp.path().join("not-empty");
    std::fs::create_dir_all(&staging).unwrap();
    std::fs::write(staging.join("user-file.txt"), b"keep me").unwrap();
    let error = checkout(&full, &first, &staging, CheckoutLimits::default()).unwrap_err();
    assert_eq!(error.category(), GitErrorCategory::Dirty);
    assert_eq!(
        std::fs::read_to_string(staging.join("user-file.txt")).unwrap(),
        "keep me"
    );
}

#[tokio::test]
async fn stage_directory_rejects_symlinks_and_skips_git() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("source");
    std::fs::create_dir_all(source.join("mods")).unwrap();
    std::fs::create_dir_all(source.join(".git")).unwrap();
    std::fs::write(source.join("pack.toml"), PACK_V1).unwrap();
    std::fs::write(source.join("mods/a.jar"), b"jar").unwrap();
    std::fs::write(source.join(".git/config"), b"secret").unwrap();

    let writer = RepositoryWriter::init(temp.path().join("work"), "main").unwrap();
    let staged = writer
        .stage_directory_from(&source, StageLimits::default())
        .unwrap();
    assert_eq!(
        staged,
        vec!["mods/a.jar".to_owned(), "pack.toml".to_owned()]
    );

    std::fs::write(source.join("mods/b.jar"), b"jar").unwrap();

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&source.join("pack.toml"), source.join("mods/link")).unwrap();
        let error = writer
            .stage_directory_from(&source, StageLimits::default())
            .unwrap_err();
        assert_eq!(error.category(), GitErrorCategory::UnsafePath);
    }
}
