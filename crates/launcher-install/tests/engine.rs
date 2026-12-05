//! End-to-end installation tests against a local fixture HTTP server.

mod support;

use std::io::{Cursor, Write};
use std::sync::Arc;
use std::time::Duration;

use launcher_core::{
    CreateInstanceRequest, GameChannel, InstanceId, InstanceManager, InstanceState,
};
use launcher_db::{Database, InstallationState};
use launcher_download::{DownloadManager, DownloadManagerConfig};
use launcher_install::{
    CancelToken, GameRef, InstallEngine, InstallError, InstallErrorCategory, InstallPlan,
    InstallRequest, LoaderRegistry, RecoveryActionKind,
};
use launcher_metadata::{MojangConfig, MojangMetadata};
use launcher_storage::{LocalStorage, read_active_generation};
use launcher_utils::{ContentHash, HashAlgorithm, RetryPolicy, hash_reader};
use serde_json::json;
use support::FixtureServer;
use tempfile::TempDir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

const INSTANCE: &str = "test";
const MODERN: &str = "1.20.1";
const LEGACY: &str = "1.8.9";

#[derive(Clone)]
struct Fixtures {
    client_sha1: String,
    lib_sha1: Vec<String>,
    native_sha1: String,
    asset_sha1: Vec<String>,
}

#[derive(Clone)]
struct Harness {
    server: FixtureServer,
    dir: Arc<TempDir>,
    db: Database,
    storage: LocalStorage,
    metadata: Arc<MojangMetadata>,
    downloads: DownloadManager,
    fixtures: Fixtures,
}

impl Harness {
    async fn start() -> Self {
        Self::start_with_assets(2).await
    }

    async fn start_with_assets(asset_count: usize) -> Self {
        let server = FixtureServer::start().await;
        let base = server.base_url();
        let fixtures = install_fixtures(&server, &base, asset_count);
        let dir = Arc::new(tempfile::tempdir().expect("tempdir"));
        let db = Database::open_in_memory().expect("database");
        let storage = LocalStorage::open(dir.path(), db.clone())
            .await
            .expect("storage");
        let metadata = Arc::new(
            MojangMetadata::new(
                db.clone(),
                MojangConfig {
                    manifest_url: format!("{base}/version_manifest_v2.json"),
                    ..MojangConfig::default()
                },
            )
            .expect("metadata"),
        );
        let downloads = DownloadManager::open(download_config(), db.clone())
            .await
            .expect("downloads");
        downloads.start().expect("start downloads");
        Self {
            server,
            dir,
            db,
            storage,
            metadata,
            downloads,
            fixtures,
        }
    }

    fn instances(&self) -> InstanceManager {
        InstanceManager::new(self.db.clone(), self.dir.path())
    }

    fn engine(&self) -> InstallEngine {
        InstallEngine::new(
            self.storage.clone(),
            self.downloads.clone(),
            self.metadata.clone(),
            self.instances(),
            LoaderRegistry::default(),
        )
        .with_resources_base(self.server.base_url())
    }

    async fn fresh_engine(&self) -> InstallEngine {
        let downloads = DownloadManager::open(download_config(), self.db.clone())
            .await
            .expect("new download manager");
        downloads.start().expect("start downloads");
        InstallEngine::new(
            self.storage.clone(),
            downloads,
            self.metadata.clone(),
            self.instances(),
            LoaderRegistry::default(),
        )
        .with_resources_base(self.server.base_url())
    }

    async fn create_instance(&self, version: &str) -> InstanceId {
        let id = InstanceId::parse(INSTANCE).expect("instance id");
        self.instances()
            .create(CreateInstanceRequest::new(
                id.clone(),
                "Install Test",
                version,
            ))
            .await
            .expect("create instance");
        id
    }

    fn request(version: &str) -> InstallRequest {
        InstallRequest::vanilla(
            InstanceId::parse(INSTANCE).expect("instance id"),
            GameRef {
                version: version.to_owned(),
                channel: GameChannel::Release,
            },
        )
    }

    fn data(&self) -> &std::path::Path {
        self.dir.path()
    }

    fn count(&self, path: &str) -> usize {
        self.server.count(path)
    }

    fn counts(&self, paths: &[&str]) -> Vec<usize> {
        paths.iter().map(|path| self.count(path)).collect()
    }
}

fn download_config() -> DownloadManagerConfig {
    DownloadManagerConfig {
        global_concurrency: 4,
        per_host_concurrency: 4,
        retry: RetryPolicy {
            max_attempts: 2,
            base_delay: Duration::from_millis(5),
            max_delay: Duration::from_millis(20),
            jitter: false,
        },
        progress_interval: Duration::from_millis(5),
        ..DownloadManagerConfig::default()
    }
}

fn sha1(bytes: &[u8]) -> String {
    hash_reader(HashAlgorithm::Sha1, bytes).expect("sha1")
}

fn native_jar() -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    for (name, bytes) in [
        ("test.dll", b"fake-windows-native".as_slice()),
        ("libtest.so", b"fake-linux-native".as_slice()),
        ("libtest.dylib", b"fake-macos-native".as_slice()),
        ("META-INF/MANIFEST.MF", b"Manifest-Version: 1.0".as_slice()),
    ] {
        writer.start_file(name, options).expect("zip entry");
        writer.write_all(bytes).expect("zip write");
    }
    writer.finish().expect("zip finish").into_inner()
}

fn library(name: &str, path: &str, url: &str, bytes: &[u8]) -> serde_json::Value {
    json!({
        "name": name,
        "downloads": {
            "artifact": {
                "path": path,
                "sha1": sha1(bytes),
                "size": bytes.len() as u64,
                "url": url,
            }
        }
    })
}

fn asset_fixture(index: usize) -> (String, Vec<u8>) {
    match index {
        0 => (
            "minecraft/lang/en_us.json".to_owned(),
            b"asset-alpha-fixture".to_vec(),
        ),
        1 => (
            "minecraft/sounds/a.ogg".to_owned(),
            b"asset-beta-fixture-bytes".to_vec(),
        ),
        other => (
            format!("minecraft/assets/{other}.bin"),
            format!("asset-{other}-fixture-bytes").into_bytes(),
        ),
    }
}

fn install_fixtures(server: &FixtureServer, base: &str, asset_count: usize) -> Fixtures {
    let client = b"client-jar-fixture-bytes".to_vec();
    let lib1 = b"library-one-fixture-bytes".to_vec();
    let lib2 = b"library-two-fixture-bytes".to_vec();
    let native = native_jar();
    let logging = b"<Configuration><Appender/></Configuration>".to_vec();

    let mut objects = serde_json::Map::new();
    let mut asset_sha1 = Vec::with_capacity(asset_count);
    let mut total = 0u64;
    for index in 0..asset_count.max(1) {
        let (name, bytes) = asset_fixture(index);
        let hash = sha1(&bytes);
        total = total.saturating_add(bytes.len() as u64);
        server.set_bytes(&format!("/{}/{}", &hash[..2], hash), bytes.clone());
        objects.insert(name, json!({"hash": hash, "size": bytes.len() as u64}));
        asset_sha1.push(hash);
    }
    let index = json!({"objects": serde_json::Value::Object(objects)});
    let index_bytes = serde_json::to_vec(&index).expect("index json");

    let native_classifier = |classifier: &str| {
        json!({
            "path": format!("com/example/native/1.0/native-1.0-{classifier}.jar"),
            "sha1": sha1(&native),
            "size": native.len() as u64,
            "url": format!("{base}/native.jar"),
        })
    };
    let native_entry = json!({
        "name": "com.example:native:1.0",
        "natives": {"windows": "natives-windows", "linux": "natives-linux", "osx": "natives-osx"},
        "downloads": {
            "classifiers": {
                "natives-windows": native_classifier("natives-windows"),
                "natives-linux": native_classifier("natives-linux"),
                "natives-osx": native_classifier("natives-osx"),
            }
        },
        "extract": {"exclude": ["META-INF/"]}
    });

    let modern_libraries = vec![
        library(
            "com.example:lib1:1.0",
            "com/example/lib1/1.0/lib1-1.0.jar",
            &format!("{base}/lib1.jar"),
            &lib1,
        ),
        library(
            "com.example:lib2:1.0",
            "com/example/lib2/1.0/lib2-1.0.jar",
            &format!("{base}/lib2.jar"),
            &lib2,
        ),
        native_entry.clone(),
    ];
    let modern = json!({
        "id": MODERN,
        "type": "release",
        "time": "2024-01-01T00:00:00+00:00",
        "releaseTime": "2024-01-01T00:00:00+00:00",
        "mainClass": "net.minecraft.client.main.Main",
        "assets": "test",
        "assetIndex": {
            "id": "test",
            "sha1": sha1(&index_bytes),
            "size": index_bytes.len() as u64,
            "totalSize": total,
            "url": format!("{base}/asset_index.json"),
        },
        "downloads": {
            "client": {
                "sha1": sha1(&client),
                "size": client.len() as u64,
                "url": format!("{base}/client.jar"),
            }
        },
        "javaVersion": {"component": "java-runtime-gamma", "majorVersion": 17},
        "logging": {"client": {
            "argument": "-Dlog4j.configurationFile=${path}",
            "file": {
                "id": "client-1.12.xml",
                "sha1": sha1(&logging),
                "size": logging.len() as u64,
                "url": format!("{base}/client-1.12.xml"),
            },
            "type": "log4j2-xml",
        }},
        "arguments": {
            "game": ["--username", "${auth_player_name}"],
            "jvm": ["-cp", "${classpath}"],
        },
        "libraries": modern_libraries,
    });
    let modern_bytes = serde_json::to_vec(&modern).expect("modern json");

    let legacy = json!({
        "id": LEGACY,
        "type": "release",
        "mainClass": "net.minecraft.client.main.Main",
        "minecraftArguments": "--username ${auth_player_name} --gameDir ${game_directory}",
        "downloads": {
            "client": {
                "sha1": sha1(&client),
                "size": client.len() as u64,
                "url": format!("{base}/client.jar"),
            }
        },
        "libraries": [
            library(
                "com.example:lib1:1.0",
                "com/example/lib1/1.0/lib1-1.0.jar",
                &format!("{base}/lib1.jar"),
                &lib1,
            ),
            native_entry,
        ],
    });
    let legacy_bytes = serde_json::to_vec(&legacy).expect("legacy json");

    let manifest = json!({
        "latest": {"release": MODERN, "snapshot": MODERN},
        "versions": [
            {
                "id": MODERN,
                "type": "release",
                "url": format!("{base}/version.json"),
                "time": "2024-01-01T00:00:00+00:00",
                "releaseTime": "2024-01-01T00:00:00+00:00",
                "sha1": sha1(&modern_bytes),
                "complianceLevel": 1,
            },
            {
                "id": LEGACY,
                "type": "release",
                "url": format!("{base}/legacy.json"),
                "time": "2016-01-01T00:00:00+00:00",
                "releaseTime": "2016-01-01T00:00:00+00:00",
                "sha1": sha1(&legacy_bytes),
            }
        ]
    });
    let manifest_bytes = serde_json::to_vec(&manifest).expect("manifest json");

    server.set_json("/version_manifest_v2.json", manifest_bytes);
    server.set_json("/version.json", modern_bytes);
    server.set_json("/legacy.json", legacy_bytes);
    server.set_bytes("/client.jar", client.clone());
    server.set_bytes("/lib1.jar", lib1.clone());
    server.set_bytes("/lib2.jar", lib2.clone());
    server.set_bytes("/native.jar", native.clone());
    server.set_bytes("/client-1.12.xml", logging.clone());
    server.set_json("/asset_index.json", index_bytes);

    Fixtures {
        client_sha1: sha1(&client),
        lib_sha1: vec![sha1(&lib1), sha1(&lib2)],
        native_sha1: sha1(&native),
        asset_sha1,
    }
}

fn asset_object_path(harness: &Harness, hash: &str) -> std::path::PathBuf {
    harness
        .data()
        .join("storage/assets/objects")
        .join(&hash[..2])
        .join(hash)
}

async fn assert_cas_has(harness: &Harness, hashes: &[String]) {
    for hash in hashes {
        let content = ContentHash::new(HashAlgorithm::Sha1, hash).expect("hash");
        assert!(
            harness
                .storage
                .cas()
                .contains(&content)
                .await
                .expect("cas contains"),
            "CAS is missing {hash}"
        );
    }
}

async fn latest_installation(harness: &Harness) -> launcher_db::InstallationRecord {
    harness
        .db
        .installations()
        .latest_for_instance(INSTANCE)
        .await
        .expect("query installations")
        .expect("installation row")
}

#[tokio::test]
async fn vanilla_install_end_to_end() {
    let harness = Harness::start().await;
    let id = harness.create_instance(MODERN).await;
    let mut request = Harness::request(MODERN);
    request.options.concurrency = 2;

    let outcome = harness.engine().install(request).await.expect("install");
    assert_eq!(outcome.generation, 1);
    assert!(!outcome.resumed);
    assert!(outcome.artifacts >= 5);

    let data = harness.data();
    let version_dir = data.join("storage/versions/vanilla").join(MODERN);
    assert!(version_dir.join("version.json").is_file());
    assert!(version_dir.join(format!("{MODERN}.jar")).is_file());
    assert!(
        data.join("storage/libraries/com/example/lib1/1.0/lib1-1.0.jar")
            .is_file()
    );
    assert!(
        data.join("storage/libraries/com/example/lib2/1.0/lib2-1.0.jar")
            .is_file()
    );
    assert!(data.join("storage/assets/indexes/test.json").is_file());
    for hash in &harness.fixtures.asset_sha1 {
        assert!(asset_object_path(&harness, hash).is_file(), "{hash}");
    }
    let native_dir = data.join("storage/libraries/com/example/native/1.0");
    assert!(
        std::fs::read_dir(&native_dir)
            .expect("native dir")
            .any(|entry| entry
                .expect("entry")
                .path()
                .extension()
                .is_some_and(|ext| ext == "jar"))
    );

    let mut hashes = vec![harness.fixtures.client_sha1.clone()];
    hashes.extend(harness.fixtures.lib_sha1.clone());
    hashes.push(harness.fixtures.native_sha1.clone());
    hashes.extend(harness.fixtures.asset_sha1.clone());
    assert_cas_has(&harness, &hashes).await;

    let stored = launcher_storage::versions::load(
        data.join("storage/versions"),
        &launcher_storage::VersionLocation::vanilla(MODERN).expect("location"),
    )
    .expect("stored version");
    let profile: serde_json::Value = serde_json::from_slice(&stored.raw).expect("profile json");
    assert_eq!(profile["mainClass"], "net.minecraft.client.main.Main");
    assert!(
        profile["libraries"]
            .as_array()
            .is_some_and(|libs| !libs.is_empty())
    );

    let status = harness.instances().status(&id).await.expect("status");
    assert_eq!(status.state, InstanceState::Ready);
    assert_eq!(status.generation, 1);
    let manifest = harness.instances().get(&id).await.expect("manifest");
    assert_eq!(manifest.installation.status, InstanceState::Ready);
    assert_eq!(manifest.installation.generation, 1);

    let pointer = read_active_generation(data.join("instances").join(INSTANCE))
        .expect("pointer")
        .expect("live generation");
    assert_eq!(pointer.generation, 1);
    assert!(
        data.join("instances")
            .join(INSTANCE)
            .join(".generations/1/state/installation.json")
            .is_file()
    );
    assert!(
        data.join("instances")
            .join(INSTANCE)
            .join("state/installation.json")
            .is_file()
    );
    assert_eq!(harness.count("/client.jar"), 1);
    assert_eq!(harness.count("/lib1.jar"), 1);
    assert_eq!(harness.count("/lib2.jar"), 1);
}

#[tokio::test]
async fn runtime_state_exposes_logging_config_for_launch() {
    let harness = Harness::start().await;
    harness.create_instance(MODERN).await;
    let plan = harness
        .engine()
        .plan(&Harness::request(MODERN))
        .await
        .expect("plan");
    let logging = plan.logging.as_ref().expect("planned logging");
    assert_eq!(logging.id, "client-1.12.xml");
    assert_eq!(logging.argument, "-Dlog4j.configurationFile=${path}");
    assert!(logging.relative_path.ends_with("logging/client-1.12.xml"));
    assert!(
        plan.artifacts
            .iter()
            .any(|artifact| artifact.role == launcher_install::ArtifactRole::Logging)
    );

    harness
        .engine()
        .install(Harness::request(MODERN))
        .await
        .expect("install");

    let instance = harness.data().join("instances").join(INSTANCE);
    let runtime: serde_json::Value = serde_json::from_slice(
        &std::fs::read(instance.join("state/runtime.json")).expect("runtime"),
    )
    .expect("runtime json");
    let entry = runtime["logging"].as_object().expect("runtime logging");
    assert_eq!(entry["id"], "client-1.12.xml");
    assert_eq!(entry["argument"], "-Dlog4j.configurationFile=${path}");
    let path = std::path::PathBuf::from(entry["path"].as_str().expect("logging path"));
    assert!(path.is_file(), "{}", path.display());
    assert!(path.ends_with("logging/client-1.12.xml"));
    let expanded = entry["argument"]
        .as_str()
        .expect("argument")
        .replace("${path}", &path.to_string_lossy());
    assert_eq!(
        expanded,
        format!("-Dlog4j.configurationFile={}", path.display())
    );

    let installed: serde_json::Value = serde_json::from_slice(
        &std::fs::read(instance.join("state/installation.json")).expect("state"),
    )
    .expect("state json");
    assert_eq!(installed["logging"]["id"], "client-1.12.xml");
    assert_eq!(
        installed["logging"]["relativePath"].as_str(),
        Some(logging.relative_path.as_str())
    );
}

#[tokio::test]
async fn plan_is_deterministic_and_round_trips() {
    let harness = Harness::start().await;
    harness.create_instance(MODERN).await;
    let request = Harness::request(MODERN);

    let first = harness.engine().plan(&request).await.expect("plan");
    let second = harness.engine().plan(&request).await.expect("plan again");
    assert_eq!(first, second);
    assert_eq!(first.generation, 1);
    assert!(first.estimated_disk_bytes > 0);
    assert!(first.artifacts.len() >= 5);
    assert!(first.profile.raw_json.contains("mainClass"));

    let json = first.to_json().expect("serialize");
    let parsed = InstallPlan::from_json(&json).expect("parse");
    assert_eq!(first, parsed);

    let mut floating = request;
    floating.game.version = "latest".to_owned();
    assert!(floating.validate().is_err());
}

#[tokio::test]
async fn hash_mismatch_fails_without_ready_then_resume_completes() {
    let harness = Harness::start().await;
    let id = harness.create_instance(MODERN).await;
    harness.server.set_corrupt("/lib1.jar");

    let error = harness
        .engine()
        .install(Harness::request(MODERN))
        .await
        .expect_err("corrupt download must fail");
    assert!(
        matches!(
            error.category(),
            InstallErrorCategory::Download
                | InstallErrorCategory::Integrity
                | InstallErrorCategory::Storage
        ),
        "unexpected category {:?}",
        error.category()
    );

    let status = harness.instances().status(&id).await.expect("status");
    assert_eq!(status.state, InstanceState::Failed);
    assert!(
        !harness
            .data()
            .join("storage/versions/vanilla")
            .join(MODERN)
            .join("version.json")
            .exists()
    );
    let record = latest_installation(&harness).await;
    assert_eq!(record.state, InstallationState::Failed);

    harness.server.clear_corrupt("/lib1.jar");
    let outcome = harness
        .fresh_engine()
        .await
        .resume(&record.id)
        .await
        .expect("resume");
    assert_eq!(outcome.generation, 1);
    assert!(outcome.resumed);
    let status = harness.instances().status(&id).await.expect("status");
    assert_eq!(status.state, InstanceState::Ready);
}

#[tokio::test]
async fn cancellation_mid_download_keeps_a_recoverable_state() {
    let harness = Harness::start().await;
    let id = harness.create_instance(MODERN).await;
    harness
        .server
        .set_delay("/native.jar", Duration::from_millis(300));

    let token = CancelToken::new();
    let canceller_token = token.clone();
    let server = harness.server.clone();
    let canceller = tokio::spawn(async move {
        loop {
            if server.count("/native.jar") >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        canceller_token.cancel();
    });

    let mut request = Harness::request(MODERN);
    // one transfer at a time keeps the "already completed" set deterministic
    request.options.concurrency = 1;
    let error = harness
        .engine()
        .install_cancellable(request, token)
        .await
        .expect_err("cancel must stop the install");
    canceller.await.expect("canceller");
    assert!(matches!(error, InstallError::Cancelled));

    let status = harness.instances().status(&id).await.expect("status");
    assert_eq!(status.state, InstanceState::Cancelled);
    let record = latest_installation(&harness).await;
    assert_eq!(record.state, InstallationState::Paused);

    let completed = ["/client.jar", "/lib1.jar", "/lib2.jar", "/asset_index.json"];
    let before = harness.counts(&completed);
    harness.server.clear_delay("/native.jar");

    let outcome = harness
        .fresh_engine()
        .await
        .resume(&record.id)
        .await
        .expect("resume after cancel");
    assert!(outcome.resumed);
    let status = harness.instances().status(&id).await.expect("status");
    assert_eq!(status.state, InstanceState::Ready);
    assert_eq!(harness.counts(&completed), before);
}

#[tokio::test]
async fn crash_resume_does_not_redownload_completed_artifacts() {
    let harness = Harness::start().await;
    harness.create_instance(MODERN).await;
    harness
        .server
        .set_delay("/native.jar", Duration::from_millis(400));

    let task_harness = harness.clone();
    let install = tokio::spawn(async move {
        task_harness
            .engine()
            .install(Harness::request(MODERN))
            .await
    });

    loop {
        if harness.count("/native.jar") >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    install.abort();
    let _ = install.await;
    // let the in-flight transfer (owned by the manager, not the install future)
    // finish so the crash point is deterministic
    tokio::time::sleep(Duration::from_millis(600)).await;
    harness.server.clear_delay("/native.jar");

    let record = latest_installation(&harness).await;
    assert_eq!(record.state, InstallationState::Running);
    let completed = ["/client.jar", "/lib1.jar", "/lib2.jar", "/asset_index.json"];
    let before = harness.counts(&completed);

    let recovery = harness
        .fresh_engine()
        .await
        .recover_installation(&record.id)
        .await
        .expect("recovery classification");
    assert_eq!(recovery.action, RecoveryActionKind::NeedsResume);
    assert_eq!(recovery.generation, None);

    let outcome = harness
        .fresh_engine()
        .await
        .resume(&record.id)
        .await
        .expect("resume after crash");
    assert_eq!(outcome.generation, 1);
    let status = harness
        .instances()
        .status(&InstanceId::parse(INSTANCE).expect("instance id"))
        .await
        .expect("status");
    assert_eq!(status.state, InstanceState::Ready);
    assert_eq!(harness.counts(&completed), before);
}

#[tokio::test]
async fn legacy_version_format_installs() {
    let harness = Harness::start().await;
    let id = harness.create_instance(LEGACY).await;
    let plan = harness
        .engine()
        .plan(&Harness::request(LEGACY))
        .await
        .expect("legacy plan");
    assert!(plan.assets_index.is_none());
    assert_eq!(plan.runtime.java_major, 8);
    assert!(plan.profile.raw_json.contains("minecraftArguments"));

    let outcome = harness
        .engine()
        .install(Harness::request(LEGACY))
        .await
        .expect("legacy install");
    assert_eq!(outcome.generation, 1);
    let version_dir = harness.data().join("storage/versions/vanilla").join(LEGACY);
    assert!(version_dir.join("version.json").is_file());
    assert!(version_dir.join(format!("{LEGACY}.jar")).is_file());
    assert!(
        harness
            .data()
            .join("storage/libraries/com/example/lib1/1.0/lib1-1.0.jar")
            .is_file()
    );
    let stored = launcher_storage::versions::load(
        harness.data().join("storage/versions"),
        &launcher_storage::VersionLocation::vanilla(LEGACY).expect("location"),
    )
    .expect("stored version");
    let profile: serde_json::Value = serde_json::from_slice(&stored.raw).expect("profile json");
    assert!(profile["minecraftArguments"].is_string());
    assert!(profile.get("arguments").is_none());
    let status = harness.instances().status(&id).await.expect("status");
    assert_eq!(status.state, InstanceState::Ready);
}

fn asset_route(hash: &str) -> String {
    format!("/{}/{}", &hash[..2], hash)
}

fn seed_asset(harness: &Harness, index: usize) {
    let (_, bytes) = asset_fixture(index);
    let hash = &harness.fixtures.asset_sha1[index];
    let path = asset_object_path(harness, hash);
    std::fs::create_dir_all(path.parent().expect("asset parent")).expect("asset dir");
    std::fs::write(&path, bytes).expect("seed asset");
}

/// Point a second logical name at the first asset's digest.
fn add_duplicate_asset(harness: &Harness) -> u64 {
    let version_bytes = harness.server.body("/version.json").expect("version route");
    let mut version: serde_json::Value =
        serde_json::from_slice(&version_bytes).expect("version json");
    let index_bytes = harness
        .server
        .body("/asset_index.json")
        .expect("index route");
    let mut index: serde_json::Value = serde_json::from_slice(&index_bytes).expect("index json");

    let hash = harness.fixtures.asset_sha1[0].clone();
    let size = asset_fixture(0).1.len() as u64;
    index["objects"]["minecraft/duplicate.bin"] = json!({"hash": hash, "size": size});
    let index_bytes = serde_json::to_vec(&index).expect("index json");
    harness
        .server
        .set_json("/asset_index.json", index_bytes.clone());
    version["assetIndex"]["sha1"] = json!(sha1(&index_bytes));
    version["assetIndex"]["size"] = json!(index_bytes.len() as u64);
    if let Some(total) = version["assetIndex"]["totalSize"].as_u64() {
        version["assetIndex"]["totalSize"] = json!(total.saturating_add(size));
    }
    let version_bytes = serde_json::to_vec(&version).expect("version json");
    harness
        .server
        .set_json("/version.json", version_bytes.clone());
    let version_sha1 = sha1(&version_bytes);

    let manifest_bytes = harness
        .server
        .body("/version_manifest_v2.json")
        .expect("manifest route");
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&manifest_bytes).expect("manifest json");
    if let Some(versions) = manifest["versions"].as_array_mut() {
        for entry in versions {
            if entry["id"] == MODERN {
                entry["sha1"] = json!(version_sha1);
            }
        }
    }
    harness.server.set_json(
        "/version_manifest_v2.json",
        serde_json::to_vec(&manifest).expect("manifest json"),
    );

    harness.fixtures.asset_sha1.len() as u64 + 1
}

fn scratch_files(harness: &Harness) -> Vec<std::path::PathBuf> {
    let dir = harness
        .data()
        .join("storage/downloads/install")
        .join(INSTANCE);
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .collect()
}

fn asset_progress(
    events: &mut tokio::sync::broadcast::Receiver<launcher_install::InstallEvent>,
) -> Vec<(u64, u64)> {
    let mut seen = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let launcher_install::InstallEvent::StepProgress { step, progress, .. } = event
            && step == "download_assets"
        {
            seen.push((progress.done, progress.total));
        }
    }
    seen
}

#[tokio::test]
async fn asset_downloads_are_bounded_concurrent() {
    let harness = Harness::start_with_assets(12).await;
    harness.create_instance(MODERN).await;
    for hash in &harness.fixtures.asset_sha1 {
        harness
            .server
            .set_delay(&asset_route(hash), Duration::from_millis(120));
    }
    harness.server.reset_max_in_flight();

    let engine = harness.engine();
    let mut events = engine.subscribe();
    let mut request = Harness::request(MODERN);
    request.options.concurrency = 4;
    let outcome = engine.install(request).await.expect("install");

    assert_eq!(outcome.generation, 1);
    assert!(
        harness.server.max_in_flight() > 1,
        "assets were fetched sequentially (peak {})",
        harness.server.max_in_flight()
    );
    assert!(
        harness.server.max_in_flight() <= 4,
        "concurrency bound was exceeded (peak {})",
        harness.server.max_in_flight()
    );

    let progress = asset_progress(&mut events);
    assert!(!progress.is_empty(), "no asset progress events");
    assert_eq!(
        progress.last().copied(),
        Some((12, 12)),
        "final progress must equal the total"
    );
    let last_done = progress.iter().map(|(done, _)| *done).fold(0u64, u64::max);
    assert_eq!(last_done, 12);
    assert!(progress.windows(2).all(|pair| pair[0].0 <= pair[1].0));
}

#[tokio::test]
async fn asset_downloads_stay_sequential_at_concurrency_one() {
    let harness = Harness::start_with_assets(12).await;
    harness.create_instance(MODERN).await;
    for hash in &harness.fixtures.asset_sha1 {
        harness
            .server
            .set_delay(&asset_route(hash), Duration::from_millis(20));
    }
    harness.server.reset_max_in_flight();

    let mut request = Harness::request(MODERN);
    request.options.concurrency = 1;
    harness.engine().install(request).await.expect("install");

    assert_eq!(harness.server.max_in_flight(), 1);
}

#[tokio::test]
async fn asset_failure_cancels_the_rest_and_leaves_no_ready() {
    let harness = Harness::start_with_assets(12).await;
    let id = harness.create_instance(MODERN).await;
    for hash in &harness.fixtures.asset_sha1 {
        harness
            .server
            .set_delay(&asset_route(hash), Duration::from_millis(80));
    }
    harness
        .server
        .remove_route(&asset_route(&harness.fixtures.asset_sha1[5]));

    let mut request = Harness::request(MODERN);
    request.options.concurrency = 4;
    let error = harness
        .engine()
        .install(request)
        .await
        .expect_err("a 404 asset must fail the install");
    assert_eq!(error.category(), InstallErrorCategory::Download);

    let status = harness.instances().status(&id).await.expect("status");
    assert_eq!(status.state, InstanceState::Failed);
    assert_eq!(
        latest_installation(&harness).await.state,
        InstallationState::Failed
    );
    assert!(
        !harness
            .data()
            .join("storage/versions/vanilla")
            .join(MODERN)
            .join("version.json")
            .exists()
    );
    assert!(
        scratch_files(&harness).is_empty(),
        "failed asset transfers left scratch files: {:?}",
        scratch_files(&harness)
    );
}

#[tokio::test]
async fn asset_cancel_mid_download_leaves_no_temp_and_resumes() {
    let harness = Harness::start_with_assets(12).await;
    let id = harness.create_instance(MODERN).await;
    for hash in &harness.fixtures.asset_sha1 {
        harness
            .server
            .set_delay(&asset_route(hash), Duration::from_millis(400));
    }
    let first_asset = asset_route(&harness.fixtures.asset_sha1[0]);

    let token = CancelToken::new();
    let canceller_token = token.clone();
    let server = harness.server.clone();
    let canceller = tokio::spawn(async move {
        loop {
            if server.count(&first_asset) >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        canceller_token.cancel();
    });

    let mut request = Harness::request(MODERN);
    request.options.concurrency = 4;
    let error = harness
        .engine()
        .install_cancellable(request, token)
        .await
        .expect_err("cancel must stop the install");
    canceller.await.expect("canceller");
    assert!(matches!(error, InstallError::Cancelled));

    let status = harness.instances().status(&id).await.expect("status");
    assert_eq!(status.state, InstanceState::Cancelled);
    let record = latest_installation(&harness).await;
    assert_eq!(record.state, InstallationState::Paused);
    assert!(
        scratch_files(&harness).is_empty(),
        "cancel left scratch files: {:?}",
        scratch_files(&harness)
    );

    for hash in &harness.fixtures.asset_sha1 {
        harness.server.clear_delay(&asset_route(hash));
    }
    let outcome = harness
        .fresh_engine()
        .await
        .resume(&record.id)
        .await
        .expect("resume after cancel");
    assert!(outcome.resumed);
    let status = harness.instances().status(&id).await.expect("status");
    assert_eq!(status.state, InstanceState::Ready);
}

#[tokio::test]
async fn cached_assets_are_not_downloaded_and_progress_matches_total() {
    let harness = Harness::start_with_assets(6).await;
    harness.create_instance(MODERN).await;
    // half of the objects already exist on disk, half need a transfer
    for index in 0..3 {
        seed_asset(&harness, index);
    }
    for hash in &harness.fixtures.asset_sha1 {
        harness
            .server
            .set_delay(&asset_route(hash), Duration::from_millis(30));
    }

    let engine = harness.engine();
    let mut events = engine.subscribe();
    let mut request = Harness::request(MODERN);
    request.options.concurrency = 2;
    engine.install(request).await.expect("install");

    for (index, hash) in harness.fixtures.asset_sha1.iter().enumerate() {
        let seen = harness.count(&asset_route(hash));
        if index < 3 {
            assert_eq!(seen, 0, "cached asset {index} was downloaded");
        } else {
            assert_eq!(seen, 1, "missing asset {index} was not downloaded once");
        }
    }
    let progress = asset_progress(&mut events);
    assert_eq!(progress.last().copied(), Some((6, 6)));
}

#[tokio::test]
async fn duplicate_asset_hash_is_downloaded_once() {
    let harness = Harness::start_with_assets(6).await;
    harness.create_instance(MODERN).await;
    let total_objects = add_duplicate_asset(&harness);

    let engine = harness.engine();
    let mut events = engine.subscribe();
    let mut request = Harness::request(MODERN);
    request.options.concurrency = 4;
    engine.install(request).await.expect("install");

    for hash in &harness.fixtures.asset_sha1 {
        assert_eq!(
            harness.count(&asset_route(hash)),
            1,
            "digest {hash} was transferred more than once"
        );
    }
    let progress = asset_progress(&mut events);
    assert_eq!(
        progress.last().copied(),
        Some((total_objects, total_objects))
    );
}

#[tokio::test]
async fn disk_preflight_fails_before_any_artifact_transfer() {
    let harness = Harness::start().await;
    let id = harness.create_instance(MODERN).await;
    let mut request = Harness::request(MODERN);
    request.options.disk_reserve_bytes = u64::MAX;

    let error = harness
        .engine()
        .install(request)
        .await
        .expect_err("preflight must reject");
    assert_eq!(error.category(), InstallErrorCategory::Disk);

    let status = harness.instances().status(&id).await.expect("status");
    assert_eq!(status.state, InstanceState::Failed);
    let record = latest_installation(&harness).await;
    assert_eq!(record.state, InstallationState::Failed);
    assert_eq!(harness.count("/client.jar"), 0);
    assert_eq!(harness.count("/lib1.jar"), 0);
    assert_eq!(harness.count("/lib2.jar"), 0);
}
