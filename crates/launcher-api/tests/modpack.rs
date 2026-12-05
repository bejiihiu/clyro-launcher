//! Modpack facade tests over temp roots, local fixtures and a local HTTP origin.
//!
//! No live network: the catalog test points the real Modrinth client at a local
//! socket, and every other test builds its pack documents in a temp directory.

mod support;

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use launcher_api::{
    Launcher, LauncherConfig, LauncherEvent, PackExportOptions, PackImportReview,
    PackInstallPackRequest, PackRemoteLink, PackReviewOptions, PackSearchRequest, PackSyncRequest,
    PackTagKind, PackTagRequest,
};
use launcher_db::{PackChannel, PackRecord, PackReleaseRecord, PackSourceType};
use launcher_install::CancelToken;
use launcher_storage::StorageManager;
use launcher_utils::{HashAlgorithm, OperationId, atomic_write_json, hash_reader};
use pack_core::{PackLock, PackManifest};
use pack_install::{InstalledArtifact, InstalledPackState};
use support::TestServer;

fn config(root: &Path, base: &str) -> LauncherConfig {
    let mut config = LauncherConfig {
        data_root: Some(root.to_path_buf()),
        file_logging: false,
        services: launcher_api::ServicesConfig {
            mojang_manifest_url: format!("{base}/version_manifest_v2.json"),
            fabric_base_url: base.to_owned(),
            quilt_base_url: base.to_owned(),
            forge_maven_url: base.to_owned(),
            forge_promotions_url: format!("{base}/promotions.json"),
            neoforge_maven_url: base.to_owned(),
            mojang_java_index_url: format!("{base}/all.json"),
            adoptium_base_url: base.to_owned(),
            asset_resources_base: None,
        },
        ..LauncherConfig::default()
    };
    config.java.discover_on_startup = false;
    config.network.connect_timeout_ms = 3_000;
    config.network.request_timeout_ms = 3_000;
    config.network.allow_loopback_http = true;
    config.modpack.modrinth_base_url = format!("{base}/v2");
    config
}

async fn open(root: &Path, base: &str) -> Launcher {
    Launcher::open(config(root, base)).await.expect("open")
}

fn sha256(bytes: &[u8]) -> String {
    hash_reader(HashAlgorithm::Sha256, std::io::Cursor::new(bytes)).expect("hash")
}

fn write_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for (name, bytes) in entries {
        writer.start_file(*name, options).expect("start");
        writer.write_all(bytes).expect("write");
    }
    writer.finish().expect("finish").into_inner()
}

fn write_file(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("mkdir");
    }
    std::fs::write(path, bytes).expect("write fixture");
}

fn mrpack_bytes() -> Vec<u8> {
    let index = serde_json::json!({
        "formatVersion": 1,
        "game": "minecraft",
        "versionId": "1.2.3",
        "name": "Fixture Pack",
        "summary": "local fixture",
        "files": [{
            "path": "mods/example.jar",
            "hashes": { "sha1": "a".repeat(40), "sha512": "b".repeat(128) },
            "env": { "client": "required", "server": "required" },
            "downloads": ["https://cdn.modrinth.com/data/example.jar"],
            "fileSize": 1234
        }],
        "dependencies": { "minecraft": "1.21.1", "fabric-loader": "0.16.9" }
    });
    let overrides = serde_json::json!({ "enabled": true });
    write_zip(&[
        ("modrinth.index.json", index.to_string().as_bytes()),
        (
            "overrides/config/example.json",
            overrides.to_string().as_bytes(),
        ),
    ])
}

fn manifest_text(version: &str) -> String {
    format!(
        "schema_version = 1\nid = \"com.example.fixture\"\nname = \"Fixture\"\nversion = \"{version}\"\n\n[game]\nid = \"minecraft\"\nversion = \"1.21.1\"\n\n[loader]\ntype = \"fabric\"\nversion = \"0.16.9\"\n"
    )
}

fn manifest(version: &str) -> PackManifest {
    pack_core::io::parse_manifest(&manifest_text(version))
        .expect("manifest")
        .manifest
}

fn empty_lock(version: &str) -> PackLock {
    let value = serde_json::json!({
        "schemaVersion": 1,
        "stage": "final",
        "pack": { "id": "com.example.fixture", "version": version },
        "runtime": {
            "game": { "id": "minecraft", "version": "1.21.1" },
            "loader": { "type": "fabric", "version": "0.16.9" }
        },
        "artifacts": [],
        "overrides": { "common": [], "client": [], "server": [] }
    });
    serde_json::from_value(value).expect("lock")
}

fn native_pack_dir(root: &Path) -> (PathBuf, Vec<u8>, String) {
    let bytes = b"fake mod bytes".to_vec();
    let digest = sha256(&bytes);
    let dir = root.join("fixture-native");
    write_file(&dir.join("pack.toml"), manifest_text("1.0.0").as_bytes());
    write_file(&dir.join("files/sha256").join(&digest), &bytes);
    let lock = serde_json::json!({
        "schemaVersion": 1,
        "stage": "final",
        "pack": { "id": "com.example.fixture", "version": "1.0.0" },
        "runtime": {
            "game": { "id": "minecraft", "version": "1.21.1" },
            "loader": { "type": "fabric", "version": "0.16.9" }
        },
        "artifacts": [{
            "id": "example-mod",
            "kind": "mod",
            "target": "mods/example.jar",
            "side": "both",
            "required": true,
            "size": bytes.len(),
            "hashes": { "sha256": digest },
            "source": { "type": "embedded", "path": format!("files/sha256/{digest}") }
        }],
        "overrides": { "common": [], "client": [], "server": [] }
    });
    write_file(&dir.join("pack.lock.json"), lock.to_string().as_bytes());
    (dir, bytes, digest)
}

#[tokio::test]
async fn import_review_reads_an_mrpack_without_installing() {
    let root = tempfile::tempdir().expect("tempdir");
    let server = TestServer::start(BTreeMap::new()).await;
    let launcher = open(root.path(), server.base()).await;

    let archive = root.path().join("fixture.mrpack");
    std::fs::write(&archive, mrpack_bytes()).expect("archive");

    let detections = launcher.detect_import(&archive).await.expect("detect");
    assert_eq!(detections.best.as_deref(), Some("modrinth"));

    let review: PackImportReview = launcher
        .import_review(&archive, &PackReviewOptions::default())
        .await
        .expect("review");
    assert_eq!(review.format, "modrinth");
    assert_eq!(review.pack_id, "modrinth.fixture-pack");
    assert_eq!(review.artifacts, 1);
    assert_eq!(review.overrides, 1);
    assert_eq!(review.download_bytes, 1234);
    assert_eq!(review.lock_stage, "draft");
    assert!(review.self_contained);
    assert!(review.unresolved_providers.is_empty());
    assert_eq!(review.loader.as_deref(), Some("fabric"));
    assert!(!review.lock_digest.is_empty());

    launcher.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn native_export_roundtrips_the_installed_lock() {
    let root = tempfile::tempdir().expect("tempdir");
    let server = TestServer::start(BTreeMap::new()).await;
    let launcher = open(root.path(), server.base()).await;

    let (pack_dir, bytes, _digest) = native_pack_dir(root.path());
    let review = launcher
        .import_review(&pack_dir, &PackReviewOptions::default())
        .await
        .expect("import fixture");
    assert_eq!(review.format, "native");

    let instance = launcher
        .create_instance(launcher_api::CreateInstanceRequest::new(
            "export-test",
            "Export Test",
            "1.21.1",
        ))
        .await
        .expect("instance");
    let instance_manifest = launcher.instance(&instance).await.expect("manifest");
    let storage = launcher.storage();
    let instance_root = storage.instance_path(&instance).await.expect("root");
    let game_dir = instance_root.join(&instance_manifest.paths.game_directory);
    write_file(&game_dir.join("mods/example.jar"), &bytes);

    let imported = launcher
        .import_review(&pack_dir, &PackReviewOptions::default())
        .await
        .expect("review");
    let lock: PackLock = serde_json::from_slice(
        &std::fs::read(pack_dir.join("pack.lock.json")).expect("lock bytes"),
    )
    .expect("parse lock");
    let pack_manifest = manifest("1.0.0");

    let now = launcher_utils::now_unix();
    launcher
        .database()
        .packs()
        .upsert(&PackRecord {
            id: imported.pack_id.clone(),
            name: pack_manifest.name.clone(),
            slug: Some(imported.pack_id.clone()),
            description: None,
            source_type: PackSourceType::Local,
            source_url: None,
            created_at: now,
            updated_at: now,
        })
        .await
        .expect("pack row");
    launcher
        .database()
        .pack_releases()
        .upsert(&PackReleaseRecord {
            id: OperationId::new().to_string(),
            pack_id: imported.pack_id.clone(),
            version: imported.pack_version.clone(),
            channel: PackChannel::Stable,
            commit_ref: None,
            lock_digest: Some(imported.lock_digest.clone()),
            manifest_json: Some(serde_json::to_string(&pack_manifest).expect("manifest json")),
            published_at: None,
            created_at: now,
        })
        .await
        .expect("release row");

    let installed = InstalledPackState {
        schema_version: 1,
        pack_id: imported.pack_id.clone(),
        pack_version: imported.pack_version.clone(),
        release_id: None,
        lock_digest: imported.lock_digest.clone(),
        stage: lock.stage,
        installed_at: now,
        lock: lock.clone(),
        artifacts: vec![InstalledArtifact {
            id: "example-mod".to_owned(),
            target: "mods/example.jar".to_owned(),
            size: bytes.len() as u64,
            sha256: sha256(&bytes),
            side: pack_core::Side::Both,
            optional: false,
        }],
        overrides: Vec::new(),
    };
    atomic_write_json(
        pack_workflow::installed_state_path(&instance_root),
        &installed,
    )
    .expect("installed state");

    let exported = launcher
        .export_pack(instance.as_str(), "native", PackExportOptions::default())
        .await
        .expect("export");
    let archive_bytes = exported.bytes.expect("bytes export");
    assert_eq!(exported.format, "native");
    assert!(exported.lossless);

    let archive = root.path().join("roundtrip.lpack");
    std::fs::write(&archive, &archive_bytes).expect("archive");
    let detected = launcher.detect_import(&archive).await.expect("detect");
    assert_eq!(detected.best.as_deref(), Some("native"));
    let roundtrip = launcher
        .import_review(&archive, &PackReviewOptions::default())
        .await
        .expect("re-import");
    assert_eq!(roundtrip.pack_version, "1.0.0");
    assert_eq!(roundtrip.lock_digest, imported.lock_digest);
    assert_eq!(roundtrip.artifacts, 1);

    launcher.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn catalog_search_uses_a_local_provider() {
    let root = tempfile::tempdir().expect("tempdir");
    let mut routes = BTreeMap::new();
    routes.insert(
        "/v2/search".to_owned(),
        serde_json::json!({
            "hits": [{
                "project_id": "AANobbMI",
                "slug": "sodium",
                "title": "Sodium",
                "description": "rendering",
                "project_type": "mod",
                "categories": ["optimization"],
                "versions": ["1.21.1"],
                "license": "LGPL-3.0-only"
            }],
            "offset": 0,
            "limit": 20,
            "total_hits": 1
        })
        .to_string()
        .into_bytes(),
    );
    let server = TestServer::start(routes).await;
    let launcher = open(root.path(), server.base()).await;

    let results = launcher
        .search_projects(PackSearchRequest {
            query: "sodium".to_owned(),
            providers: vec!["modrinth".to_owned()],
            game_version: Some("1.21.1".to_owned()),
            loader: Some("fabric".to_owned()),
            project_type: Some("mod".to_owned()),
            limit: 10,
        })
        .await
        .expect("search");
    assert_eq!(results.projects.len(), 1);
    assert_eq!(results.projects[0].provider, "modrinth");
    assert_eq!(results.projects[0].title, "Sodium");
    assert_eq!(results.projects[0].project_id, "AANobbMI");
    assert!(results.failures.is_empty());

    let tags = launcher
        .tags(PackTagRequest {
            providers: vec!["curseforge".to_owned()],
            kind: PackTagKind::GameVersions,
        })
        .await
        .expect("tags");
    assert!(tags.tags.is_empty());
    assert_eq!(tags.failures.len(), 1);

    launcher.shutdown().await.expect("shutdown");
}

fn git_repo(root: &Path, versions: &[(&str, PackLock)]) -> PathBuf {
    let repo = root.join("upstream-pack");
    let writer = repository_git::RepositoryWriter::init(&repo, "main").expect("init");
    let identity = repository_git::CommitIdentity {
        name: "Fixture".to_owned(),
        email: "fixture@example.org".to_owned(),
        time_unix: 1_700_000_000,
        offset_minutes: 0,
    };
    for (version, lock) in versions {
        let manifest = manifest(version);
        let mut lock = lock.clone();
        lock.pack.version = manifest.version.clone();
        let lock_text = pack_core::io::serialize_lock(&lock).expect("lock text");
        writer
            .stage_bytes("pack.toml", manifest_text(version).as_bytes(), false)
            .expect("stage manifest");
        writer
            .stage_bytes("pack.lock.json", lock_text.as_bytes(), false)
            .expect("stage lock");
        let commit = writer
            .commit(&format!("release {version}"), &identity, &identity)
            .expect("commit");
        writer
            .tag(&repository_git::TagSpec {
                name: format!("v{version}"),
                target: commit,
                mode: repository_git::TagMode::Lightweight,
                force: false,
            })
            .expect("tag");
    }
    repo
}

#[tokio::test]
async fn update_review_compares_two_remote_locks() {
    let root = tempfile::tempdir().expect("tempdir");
    let server = TestServer::start(BTreeMap::new()).await;
    let launcher = open(root.path(), server.base()).await;

    let mut lock_two = empty_lock("1.0.1");
    lock_two.artifacts.push(pack_core::Artifact {
        id: pack_core::ArtifactId::new("new-mod").expect("id"),
        kind: pack_core::ArtifactKind::Mod,
        target: "mods/new.jar".to_owned(),
        side: pack_core::Side::Both,
        required: true,
        size: 10,
        hashes: pack_core::ArtifactHashes::from_sha256("a".repeat(64)),
        source: pack_core::ArtifactSource::Direct {
            url: "https://example.org/new.jar".to_owned(),
        },
        metadata: None,
    });
    let repo = git_repo(
        root.path(),
        &[("1.0.0", empty_lock("1.0.0")), ("1.0.1", lock_two)],
    );

    let instance = launcher
        .create_instance(launcher_api::CreateInstanceRequest::new(
            "update-test",
            "Update Test",
            "1.21.1",
        ))
        .await
        .expect("instance");
    launcher
        .attach_pack(
            instance.as_str(),
            PackRemoteLink {
                provider: "git".to_owned(),
                pack_id: Some("com.example.fixture".to_owned()),
                url: repo.to_string_lossy().to_string(),
                reference: "v1.0.0".to_owned(),
                tag: Some("v1.0.0".to_owned()),
                channel: Some("stable".to_owned()),
                mode: "track".to_owned(),
            },
        )
        .await
        .expect("attach");

    let instance_manifest = launcher.instance(&instance).await.expect("manifest");
    let root_path = launcher
        .storage()
        .instance_path(&instance)
        .await
        .expect("root");
    let game_dir = root_path.join(&instance_manifest.paths.game_directory);
    std::fs::create_dir_all(&game_dir).expect("game dir");
    let old_lock = empty_lock("1.0.0");
    let installed = InstalledPackState {
        schema_version: 1,
        pack_id: "com.example.fixture".to_owned(),
        pack_version: "1.0.0".to_owned(),
        release_id: None,
        lock_digest: pack_core::digest::compute(&old_lock)
            .expect("digest")
            .to_string(),
        stage: old_lock.stage,
        installed_at: launcher_utils::now_unix(),
        lock: old_lock,
        artifacts: Vec::new(),
        overrides: Vec::new(),
    };
    atomic_write_json(pack_workflow::installed_state_path(&root_path), &installed)
        .expect("installed state");

    let review = launcher
        .check_pack_updates_with(
            instance.as_str(),
            &PackSyncRequest {
                selector: "tag:v1.0.1".to_owned(),
                ..PackSyncRequest::default()
            },
        )
        .await
        .expect("review");
    assert_eq!(review.current_version, "1.0.0");
    assert_eq!(review.target_version, "1.0.1");
    assert_eq!(review.artifacts_added, 1);
    assert_eq!(review.target_reference.len(), 40);
    assert!(review.clean);
    assert!(!review.noop);
    assert_eq!(review.download_bytes, 10);

    launcher.shutdown().await.expect("shutdown");
}

struct FakeRepository {
    captured: Arc<Mutex<Option<repository_api::PublishRequest>>>,
}

#[async_trait::async_trait]
impl repository_api::RepositoryProvider for FakeRepository {
    fn provider(&self) -> repository_api::RepositoryProviderKind {
        repository_api::RepositoryProviderKind::GitHub
    }

    async fn inspect(
        &self,
        repository: &repository_api::RepositoryRef,
    ) -> repository_api::RepositoryResult<repository_api::RepositoryInfo> {
        Ok(repository_api::RepositoryInfo {
            default_branch: "main".to_owned(),
            private: false,
            description: None,
            web_url: repository.url.clone(),
        })
    }

    async fn branches(
        &self,
        repository: &repository_api::RepositoryRef,
    ) -> repository_api::RepositoryResult<Vec<repository_api::BranchInfo>> {
        let _ = repository;
        Ok(vec![repository_api::BranchInfo {
            name: "main".to_owned(),
            commit: "a".repeat(40),
            protected: false,
        }])
    }

    async fn tags(
        &self,
        repository: &repository_api::RepositoryRef,
    ) -> repository_api::RepositoryResult<Vec<repository_api::TagInfo>> {
        let _ = repository;
        Ok(Vec::new())
    }

    async fn fetch_release(
        &self,
        repository: &repository_api::RepositoryRef,
        selector: repository_api::ReleaseSelector,
    ) -> repository_api::RepositoryResult<repository_api::PackReleaseInfo> {
        let _ = (repository, selector);
        Err(repository_api::RepositoryError::NotFound {
            provider: repository_api::RepositoryProviderKind::GitHub,
            kind: "release",
            id: "fixture".to_owned(),
        })
    }

    async fn publish(
        &self,
        request: &repository_api::PublishRequest,
    ) -> repository_api::RepositoryResult<repository_api::PublishedRelease> {
        *self
            .captured
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(request.clone());
        Ok(repository_api::PublishedRelease {
            commit: "b".repeat(40),
            tag: request.tag.as_ref().map(|tag| tag.name.clone()),
            release_url: None,
            assets: Vec::new(),
        })
    }

    async fn read_file(
        &self,
        repository: &repository_api::RepositoryRef,
        path: &str,
        reference: Option<&str>,
    ) -> repository_api::RepositoryResult<repository_api::FileContent> {
        let _ = (repository, path, reference);
        Err(repository_api::RepositoryError::NotFound {
            provider: repository_api::RepositoryProviderKind::GitHub,
            kind: "file",
            id: path.to_owned(),
        })
    }
}

#[tokio::test]
async fn publish_request_carries_the_repository_layout() {
    let root = tempfile::tempdir().expect("tempdir");
    let game_dir = root.path().join("game");
    write_file(&game_dir.join("mods/example.jar"), b"mod bytes");

    let scan = pack_publish::scan_game_dir(&game_dir, &pack_publish::ScanOptions::default())
        .expect("scan");
    let mut decisions = BTreeMap::new();
    decisions.insert(
        "mods/example.jar".to_owned(),
        pack_publish::UnmatchedDecision::Direct {
            url: "https://example.org/example.jar".to_owned(),
        },
    );
    let options = pack_publish::MatchOptions {
        decisions,
        ..pack_publish::MatchOptions::default()
    };
    let matches = pack_publish::match_files(&scan, &options)
        .await
        .expect("match");
    let identity = pack_publish::PublishIdentity::new(
        "com.example.fixture".parse().expect("id"),
        "Fixture",
        semver::Version::new(1, 0, 0),
        pack_core::GameRef::minecraft("1.21.1"),
    );
    let plan = pack_publish::build_plan(&scan, &matches, &pack_publish::PlanOptions::new(identity))
        .expect("plan");
    assert!(plan.preview.ready, "{:?}", plan.preview.unmatched);

    let captured = Arc::new(Mutex::new(None));
    let provider = Arc::new(FakeRepository {
        captured: Arc::clone(&captured),
    });
    let publisher = pack_publish::Publisher::new(
        provider,
        repository_api::RepositoryRef::github("owner", "fixture").expect("repo"),
        repository_api::CommitAuthor::new("Publisher", "publisher@example.org"),
    );
    let published = publisher
        .publish(&plan, &pack_publish::PublishOptions::default())
        .await
        .expect("publish");
    assert_eq!(published.commit, "b".repeat(40));
    assert_eq!(published.tag.as_deref(), Some("v1.0.0"));

    let request = captured
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
        .expect("request captured");
    assert_eq!(request.branch, "main");
    assert_eq!(
        request.tag.as_ref().map(|tag| tag.name.as_str()),
        Some("v1.0.0")
    );
    assert!(request.release.is_some());
    assert!(request.files.iter().any(|file| file.path == "pack.toml"));
    assert!(
        request
            .files
            .iter()
            .any(|file| file.path == "pack.lock.json")
    );
    assert!(
        request
            .files
            .iter()
            .any(|file| file.path == ".clyro/channels.json")
    );
    assert_eq!(request.repository.full_name(), "owner/fixture");
}

#[tokio::test]
async fn trust_report_rejects_a_path_traversal_archive() {
    let root = tempfile::tempdir().expect("tempdir");
    let server = TestServer::start(BTreeMap::new()).await;
    let launcher = open(root.path(), server.base()).await;

    let archive = root.path().join("hostile.zip");
    std::fs::write(
        &archive,
        write_zip(&[("../escape.txt", b"boom".as_slice())]),
    )
    .expect("fixture");
    let report = launcher.trust_report(&archive).await.expect("report");
    assert_eq!(report.level, "blocked");
    let summary = report.archive.expect("archive summary");
    assert!(!summary.safe);
    assert!(!summary.violations.is_empty());

    launcher.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn pack_events_carry_the_operation_id() {
    let root = tempfile::tempdir().expect("tempdir");
    let server = TestServer::start(BTreeMap::new()).await;
    let launcher = open(root.path(), server.base()).await;
    let mut events = launcher.subscribe();

    let archive = root.path().join("fixture.mrpack");
    std::fs::write(&archive, mrpack_bytes()).expect("archive");
    launcher
        .import_review(&archive, &PackReviewOptions::default())
        .await
        .expect("review");

    let ready = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match events.recv().await {
                Ok(LauncherEvent::Pack {
                    operation,
                    event:
                        launcher_api::PackEventView::Ready {
                            stage: launcher_api::PackStage::Review,
                            ..
                        },
                }) => break Some(operation),
                Ok(_) => continue,
                Err(_) => break None,
            }
        }
    })
    .await
    .expect("event timeout");
    assert!(ready.is_some());

    launcher.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn cancelled_install_returns_the_cancel_code() {
    let root = tempfile::tempdir().expect("tempdir");
    let server = TestServer::start(BTreeMap::new()).await;
    let launcher = open(root.path(), server.base()).await;
    let token = CancelToken::new();
    token.cancel();

    let source = root.path().join("source");
    std::fs::create_dir_all(&source).expect("source");

    let error = launcher
        .install_pack(
            PackInstallPackRequest {
                source,
                instance_id: "cancel-test".to_owned(),
                name: None,
                side: "client".to_owned(),
                include_optional: false,
                fail_on_loss: false,
                overwrite_user_data: false,
                concurrency: 2,
                hint: None,
                remote: None,
            },
            Some(token),
        )
        .await
        .expect_err("cancelled");
    assert_eq!(error.code, launcher_api::ApiErrorCode::Cancelled);

    launcher.shutdown().await.expect("shutdown");
}
