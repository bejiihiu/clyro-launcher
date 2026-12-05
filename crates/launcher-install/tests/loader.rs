//! End-to-end Fabric/Quilt adapter tests against a local fixture HTTP server.
//!
//! The server serves fake Mojang metadata, fake Fabric/Quilt meta and a fake Maven
//! repository. Hashless loader libraries are only verifiable through a `.sha1`
//! sidecar, so the tests exercise the real sidecar path rather than pretending the
//! profile had hashes.

mod support;

use std::sync::Arc;
use std::time::Duration;

use launcher_core::{
    CreateInstanceRequest, GameChannel, InstanceId, InstanceManager, InstanceState, LoaderId,
    LoaderSpec,
};
use launcher_db::{Database, InstallationState};
use launcher_download::{DownloadManager, DownloadManagerConfig};
use launcher_install::{
    FabricAdapter, GameRef, InstallEngine, InstallError, InstallErrorCategory, InstallPlan,
    InstallRequest, LoaderAdapter, LoaderRegistry, LoaderRequest, QuiltAdapter,
};
use launcher_metadata::{
    Architecture, FabricConfig, FabricMetadata, LoaderChannel, LoaderProfile, MetadataError,
    MojangConfig, MojangMetadata, Os, QuiltConfig, QuiltMetadata, VersionJson,
};
use launcher_resolver::{
    DependencyResolver, Overlay, ResolveContext, ResolveRequest, resolve_version,
};
use launcher_storage::{LocalStorage, VersionLocation, versions};
use launcher_utils::{ContentHash, HashAlgorithm, RetryPolicy, hash_reader};
use serde_json::json;
use support::FixtureServer;
use tempfile::TempDir;

const GAME: &str = "1.20.1";
const OLD_GAME: &str = "1.19.4";
const FABRIC_LOADER: &str = "0.20.1";
const QUILT_LOADER: &str = "0.20.0-beta.9";

#[derive(Clone)]
struct Fixtures {
    game: Vec<u8>,
    fabric_loader_sha1: String,
    quilt_jars: Vec<(String, Vec<u8>)>,
    client_sha1: String,
    vanilla_lib_sha1: String,
    asset_sha1: String,
}

struct Harness {
    server: FixtureServer,
    dir: TempDir,
    db: Database,
    storage: LocalStorage,
    metadata: Arc<MojangMetadata>,
    fabric: Arc<FabricMetadata>,
    quilt: Arc<QuiltMetadata>,
    downloads: DownloadManager,
    fixtures: Fixtures,
}

impl Harness {
    async fn start() -> Self {
        let server = FixtureServer::start().await;
        let base = server.base_url();
        let fixtures = install_fixtures(&server, &base);
        let dir = tempfile::tempdir().expect("tempdir");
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
            .expect("mojang metadata"),
        );
        let fabric = Arc::new(
            FabricMetadata::new(
                db.clone(),
                FabricConfig {
                    base_url: base.clone(),
                    ..FabricConfig::default()
                },
            )
            .expect("fabric metadata"),
        );
        let quilt = Arc::new(
            QuiltMetadata::new(
                db.clone(),
                QuiltConfig {
                    base_url: base.clone(),
                    ..QuiltConfig::default()
                },
            )
            .expect("quilt metadata"),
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
            fabric,
            quilt,
            downloads,
            fixtures,
        }
    }

    fn instances(&self) -> InstanceManager {
        InstanceManager::new(self.db.clone(), self.dir.path())
    }

    fn registry(&self) -> LoaderRegistry {
        LoaderRegistry::default()
            .with_fabric(self.fabric.clone())
            .with_quilt(self.quilt.clone())
    }

    fn engine(&self) -> InstallEngine {
        InstallEngine::new(
            self.storage.clone(),
            self.downloads.clone(),
            self.metadata.clone(),
            self.instances(),
            self.registry(),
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
            self.registry(),
        )
        .with_resources_base(self.server.base_url())
    }

    async fn create_instance(&self, game: &str, loader: LoaderId, version: &str) -> InstanceId {
        let id = InstanceId::parse(&game.replace('.', "-")).expect("instance id");
        let mut request = CreateInstanceRequest::new(id.clone(), "Loader Test", game);
        request.loader = LoaderSpec::with_version(loader, version);
        self.instances()
            .create(request)
            .await
            .expect("create instance");
        id
    }

    fn request(game: &str, loader: LoaderId, version: &str) -> InstallRequest {
        InstallRequest {
            instance_id: InstanceId::parse(&game.replace('.', "-")).expect("instance id"),
            game: GameRef {
                version: game.to_owned(),
                channel: GameChannel::Release,
            },
            loader: Some(LoaderRequest {
                id: loader,
                version: version.to_owned(),
            }),
            side: launcher_install::InstallSide::Client,
            options: launcher_install::InstallOptions::default(),
            java: launcher_install::RuntimePreference::Auto,
        }
    }

    fn data(&self) -> &std::path::Path {
        self.dir.path()
    }

    fn versions_root(&self) -> std::path::PathBuf {
        self.data().join("storage/versions")
    }

    fn libraries_root(&self) -> std::path::PathBuf {
        self.data().join("storage/libraries")
    }

    fn count(&self, path: &str) -> usize {
        self.server.count(path)
    }

    async fn cas_has(&self, hash: &str, algorithm: HashAlgorithm) -> bool {
        let content = ContentHash::new(algorithm, hash).expect("hash");
        self.storage
            .cas()
            .contains(&content)
            .await
            .expect("cas contains")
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

fn digest(algorithm: HashAlgorithm, bytes: &[u8]) -> String {
    hash_reader(algorithm, bytes).expect("digest")
}

fn install_fixtures(server: &FixtureServer, base: &str) -> Fixtures {
    let client = b"loader-client-fixture-bytes".to_vec();
    let vanilla_lib = b"vanilla-library-fixture-bytes".to_vec();
    let asset = b"asset-object-fixture".to_vec();
    let asset_hash = digest(HashAlgorithm::Sha1, &asset);
    let index = json!({
        "objects": {
            "minecraft/lang/en_us.json": {"hash": asset_hash, "size": asset.len() as u64},
        }
    });
    let index_bytes = serde_json::to_vec(&index).expect("index json");
    let asset_index_sha1 = digest(HashAlgorithm::Sha1, &index_bytes);

    let game = json!({
        "id": GAME,
        "type": "release",
        "time": "2024-01-01T00:00:00+00:00",
        "releaseTime": "2024-01-01T00:00:00+00:00",
        "mainClass": "net.minecraft.client.main.Main",
        "assets": "test",
        "assetIndex": {
            "id": "test",
            "sha1": asset_index_sha1,
            "size": index_bytes.len() as u64,
            "totalSize": asset.len() as u64,
            "url": format!("{base}/asset_index.json"),
        },
        "downloads": {
            "client": {
                "sha1": digest(HashAlgorithm::Sha1, &client),
                "size": client.len() as u64,
                "url": format!("{base}/client.jar"),
            }
        },
        "javaVersion": {"component": "java-runtime-gamma", "majorVersion": 17},
        "arguments": {
            "game": ["--username", "${auth_player_name}"],
            "jvm": ["-cp", "${classpath}"],
        },
        "libraries": [{
            "name": "com.example:vanilla-lib:1.0",
            "downloads": {"artifact": {
                "path": "com/example/vanilla-lib/1.0/vanilla-lib-1.0.jar",
                "sha1": digest(HashAlgorithm::Sha1, &vanilla_lib),
                "size": vanilla_lib.len() as u64,
                "url": format!("{base}/vanilla-lib.jar"),
            }},
        }],
    });
    let game_bytes = serde_json::to_vec(&game).expect("game json");

    let old_game = json!({
        "id": OLD_GAME,
        "type": "release",
        "mainClass": "net.minecraft.client.main.Main",
        "arguments": {"game": [], "jvm": []},
        "downloads": {
            "client": {
                "sha1": digest(HashAlgorithm::Sha1, &client),
                "size": client.len() as u64,
                "url": format!("{base}/client.jar"),
            }
        },
    });
    let old_bytes = serde_json::to_vec(&old_game).expect("old game json");

    let manifest = json!({
        "latest": {"release": GAME, "snapshot": GAME},
        "versions": [
            {
                "id": GAME, "type": "release", "url": format!("{base}/version.json"),
                "time": "2024-01-01T00:00:00+00:00",
                "releaseTime": "2024-01-01T00:00:00+00:00",
                "sha1": digest(HashAlgorithm::Sha1, &game_bytes),
            },
            {
                "id": OLD_GAME, "type": "release", "url": format!("{base}/old-version.json"),
                "time": "2023-01-01T00:00:00+00:00",
                "releaseTime": "2023-01-01T00:00:00+00:00",
                "sha1": digest(HashAlgorithm::Sha1, &old_bytes),
            }
        ]
    });

    // fabric loader jar is hashless in the profile; the sidecar is its only digest
    let fabric_jar = b"fabric-loader-jar-fixture".to_vec();
    let fabric_sha1 = digest(HashAlgorithm::Sha1, &fabric_jar);
    let asm = b"asm-jar-fixture-bytes".to_vec();
    let fabric_profile = json!({
        "id": format!("fabric-loader-{FABRIC_LOADER}-{GAME}"),
        "inheritsFrom": GAME,
        "type": "release",
        "time": "2024-01-02T00:00:00+00:00",
        "releaseTime": "2024-01-02T00:00:00+00:00",
        "mainClass": "net.fabricmc.loader.impl.launch.knot.KnotClient",
        "arguments": {
            "game": [],
            "jvm": ["-XX:+UnlockDiagnosticVMOptions", "-DFabricMcEmu= net.minecraft.client.main.Main "],
        },
        "libraries": [
            {
                "name": format!("net.fabricmc:fabric-loader:{FABRIC_LOADER}"),
                "url": format!("{base}/maven/"),
            },
            {
                "name": "org.ow2.asm:asm:9.10.1",
                "url": format!("{base}/maven/"),
                "md5": digest(HashAlgorithm::Md5, &asm),
                "sha1": digest(HashAlgorithm::Sha1, &asm),
                "sha256": digest(HashAlgorithm::Sha256, &asm),
                "sha512": digest(HashAlgorithm::Sha512, &asm),
                "size": asm.len() as u64,
            }
        ]
    });
    let fabric_games = json!([{"version": GAME, "stable": true}]);
    let fabric_loaders = json!([{
        "separator": ".",
        "build": 1,
        "maven": format!("net.fabricmc:fabric-loader:{FABRIC_LOADER}"),
        "version": FABRIC_LOADER,
        "stable": true,
    }]);

    // quilt is hashless everywhere: every library needs a sidecar
    let quilt_loader_jar = b"quilt-loader-jar-fixture".to_vec();
    let hashed = b"quilt-hashed-jar-fixture".to_vec();
    let intermediary = b"intermediary-jar-fixture".to_vec();
    let quilt_profile = json!({
        "id": format!("quilt-loader-{QUILT_LOADER}-{GAME}"),
        "inheritsFrom": GAME,
        "type": "release",
        "time": "2024-01-02T00:00:00+00:00",
        "releaseTime": "2024-01-02T00:00:00+00:00",
        "mainClass": "org.quiltmc.loader.impl.launch.knot.KnotClient",
        "arguments": {
            "game": [],
            "jvm": ["-XX:+UnlockDiagnosticVMOptions", "-Dquilt=true"],
        },
        "libraries": [
            {"name": format!("org.quiltmc:quilt-loader:{QUILT_LOADER}"), "url": format!("{base}/quilt-maven/")},
            {"name": "org.quiltmc:hashed:0.2.0", "url": format!("{base}/quilt-maven/")},
            {"name": format!("net.fabricmc:intermediary:{GAME}"), "url": format!("{base}/quilt-maven/")},
        ]
    });
    let quilt_games = json!([{"version": GAME, "stable": true}]);
    let quilt_loaders = json!([{
        "maven": format!("org.quiltmc:quilt-loader:{QUILT_LOADER}"),
        "version": QUILT_LOADER,
    }]);

    server.set_json(
        "/version_manifest_v2.json",
        serde_json::to_vec(&manifest).expect("manifest"),
    );
    server.set_json("/version.json", game_bytes.clone());
    server.set_json("/old-version.json", old_bytes);
    server.set_bytes("/client.jar", client.clone());
    server.set_bytes("/vanilla-lib.jar", vanilla_lib.clone());
    server.set_json("/asset_index.json", index_bytes);
    server.set_bytes(
        &format!("/{}/{}", &asset_hash[..2], asset_hash),
        asset.clone(),
    );

    server.set_json(
        "/v2/versions/game",
        serde_json::to_vec(&fabric_games).expect("games"),
    );
    server.set_json(
        "/v2/versions/loader",
        serde_json::to_vec(&fabric_loaders).expect("loaders"),
    );
    server.set_json(
        &format!("/v2/versions/loader/{GAME}/{FABRIC_LOADER}/profile/json"),
        serde_json::to_vec(&fabric_profile).expect("fabric profile"),
    );
    server.set_bytes(
        &format!(
            "/maven/net/fabricmc/fabric-loader/{FABRIC_LOADER}/fabric-loader-{FABRIC_LOADER}.jar"
        ),
        fabric_jar.clone(),
    );
    server.set_bytes(
        &format!(
            "/maven/net/fabricmc/fabric-loader/{FABRIC_LOADER}/fabric-loader-{FABRIC_LOADER}.jar.sha1"
        ),
        format!("{fabric_sha1}\n"),
    );
    server.set_bytes("/maven/org/ow2/asm/asm/9.10.1/asm-9.10.1.jar", asm);

    server.set_json(
        "/v3/versions/game",
        serde_json::to_vec(&quilt_games).expect("games"),
    );
    server.set_json(
        "/v3/versions/loader",
        serde_json::to_vec(&quilt_loaders).expect("loaders"),
    );
    server.set_json(
        &format!("/v3/versions/loader/{GAME}/{QUILT_LOADER}/profile/json"),
        serde_json::to_vec(&quilt_profile).expect("quilt profile"),
    );
    let quilt_jars = vec![
        (
            format!(
                "/quilt-maven/org/quiltmc/quilt-loader/{QUILT_LOADER}/quilt-loader-{QUILT_LOADER}.jar"
            ),
            quilt_loader_jar,
        ),
        (
            "/quilt-maven/org/quiltmc/hashed/0.2.0/hashed-0.2.0.jar".to_owned(),
            hashed,
        ),
        (
            format!("/quilt-maven/net/fabricmc/intermediary/{GAME}/intermediary-{GAME}.jar"),
            intermediary,
        ),
    ];
    for (path, bytes) in &quilt_jars {
        server.set_bytes(path, bytes.clone());
        server.set_bytes(
            &format!("{path}.sha1"),
            format!("{}\n", digest(HashAlgorithm::Sha1, bytes)),
        );
    }

    Fixtures {
        game: game_bytes,
        fabric_loader_sha1: fabric_sha1,
        quilt_jars,
        client_sha1: digest(HashAlgorithm::Sha1, &client),
        vanilla_lib_sha1: digest(HashAlgorithm::Sha1, &vanilla_lib),
        asset_sha1: asset_hash,
    }
}

async fn latest_installation(harness: &Harness, instance: &str) -> launcher_db::InstallationRecord {
    harness
        .db
        .installations()
        .latest_for_instance(instance)
        .await
        .expect("query installations")
        .expect("installation row")
}

#[tokio::test]
async fn fabric_install_end_to_end() {
    let harness = Harness::start().await;
    let id = harness
        .create_instance(GAME, LoaderId::Fabric, FABRIC_LOADER)
        .await;
    let mut request = Harness::request(GAME, LoaderId::Fabric, FABRIC_LOADER);
    request.options.concurrency = 2;

    let outcome = harness.engine().install(request).await.expect("install");
    assert_eq!(outcome.generation, 1);
    assert!(!outcome.resumed);

    let status = harness.instances().status(&id).await.expect("status");
    assert_eq!(status.state, InstanceState::Ready);

    let profile_id = format!("fabric-loader-{FABRIC_LOADER}-{GAME}");
    let location = VersionLocation::derived("fabric", profile_id.clone()).expect("location");
    assert_eq!(
        location.relative_directory().expect("relative"),
        std::path::Path::new("derived")
            .join("fabric")
            .join(&profile_id)
    );
    let stored = versions::load(harness.versions_root(), &location).expect("stored profile");
    let profile: serde_json::Value = serde_json::from_slice(&stored.raw).expect("profile json");
    assert_eq!(profile["inheritsFrom"], GAME);
    assert_eq!(
        profile["mainClass"],
        "net.fabricmc.loader.impl.launch.knot.KnotClient"
    );
    let names: Vec<String> = profile["libraries"]
        .as_array()
        .expect("libraries")
        .iter()
        .map(|library| library["name"].as_str().expect("name").to_owned())
        .collect();
    assert_eq!(
        names,
        [
            format!("net.fabricmc:fabric-loader:{FABRIC_LOADER}"),
            "org.ow2.asm:asm:9.10.1".to_owned()
        ]
    );
    // the derived profile only carries loader arguments; the parent's are merged at launch
    assert_eq!(profile["arguments"]["game"], json!([]));
    assert!(
        profile["arguments"]["jvm"]
            .as_array()
            .is_some_and(|args| args.len() == 2)
    );

    let loader_jar = harness
        .libraries_root()
        .join("net/fabricmc/fabric-loader")
        .join(FABRIC_LOADER)
        .join(format!("fabric-loader-{FABRIC_LOADER}.jar"));
    assert!(loader_jar.is_file());
    assert!(
        harness
            .libraries_root()
            .join("org/ow2/asm/asm/9.10.1/asm-9.10.1.jar")
            .is_file()
    );
    assert!(
        harness
            .data()
            .join("storage/versions/derived/fabric")
            .join(&profile_id)
            .join("version.json")
            .is_file()
    );

    let fabric_bytes = std::fs::read(&loader_jar).expect("loader jar");
    let fabric_sha256 = digest(HashAlgorithm::Sha256, &fabric_bytes);
    assert!(
        harness.cas_has(&fabric_sha256, HashAlgorithm::Sha256).await,
        "the sidecar-verified loader jar must be recorded under our SHA-256"
    );
    assert!(
        harness
            .cas_has(&harness.fixtures.client_sha1, HashAlgorithm::Sha1)
            .await
    );
    assert!(
        harness
            .cas_has(&harness.fixtures.vanilla_lib_sha1, HashAlgorithm::Sha1)
            .await
    );
    assert!(
        harness
            .cas_has(&harness.fixtures.asset_sha1, HashAlgorithm::Sha1)
            .await
    );

    assert_eq!(harness.count("/client.jar"), 1);
    assert_eq!(harness.count("/vanilla-lib.jar"), 1);

    // launch order: the derived profile is an overlay, so loader jars come first and
    // the vanilla parent's libraries are appended after them
    let game = VersionJson::parse(std::str::from_utf8(&harness.fixtures.game).expect("utf8"))
        .expect("game");
    let loader_profile =
        LoaderProfile::parse(std::str::from_utf8(&stored.raw).expect("utf8")).expect("profile");
    let merged = resolve_version(&game, Some(Overlay::Loader(&loader_profile)), |parent| {
        (parent == GAME).then(|| game.clone())
    })
    .expect("merge");
    let dependencies = DependencyResolver
        .resolve(&ResolveRequest::new(
            &merged,
            ResolveContext::new(Os::Windows, Architecture::X86_64),
        ))
        .expect("resolve");
    let classpath: Vec<String> = dependencies
        .libraries
        .iter()
        .map(|artifact| artifact.coordinate.to_string())
        .collect();
    assert_eq!(
        classpath,
        [
            format!("net.fabricmc:fabric-loader:{FABRIC_LOADER}"),
            "org.ow2.asm:asm:9.10.1".to_owned(),
            "com.example:vanilla-lib:1.0".to_owned()
        ]
    );
}

#[tokio::test]
async fn quilt_install_verifies_every_hashless_library_through_a_sidecar() {
    let harness = Harness::start().await;
    let id = harness
        .create_instance(GAME, LoaderId::Quilt, QUILT_LOADER)
        .await;

    let outcome = harness
        .engine()
        .install(Harness::request(GAME, LoaderId::Quilt, QUILT_LOADER))
        .await
        .expect("quilt install");
    assert_eq!(outcome.generation, 1);
    let status = harness.instances().status(&id).await.expect("status");
    assert_eq!(status.state, InstanceState::Ready);

    let profile_id = format!("quilt-loader-{QUILT_LOADER}-{GAME}");
    let stored = versions::load(
        harness.versions_root(),
        &VersionLocation::derived("quilt", profile_id.clone()).expect("location"),
    )
    .expect("stored profile");
    let profile: serde_json::Value = serde_json::from_slice(&stored.raw).expect("profile json");
    assert_eq!(profile["inheritsFrom"], GAME);
    assert_eq!(
        profile["mainClass"],
        "org.quiltmc.loader.impl.launch.knot.KnotClient"
    );
    assert_eq!(
        profile["libraries"][0]["name"],
        format!("org.quiltmc:quilt-loader:{QUILT_LOADER}")
    );

    for (path, bytes) in &harness.fixtures.quilt_jars {
        let relative = path.trim_start_matches("/quilt-maven/");
        let target = harness.libraries_root().join(relative.replace('/', "\\"));
        assert!(target.is_file(), "{}", target.display());
        let sidecar = format!("{path}.sha1");
        assert!(
            harness.count(&sidecar) >= 1,
            "sidecar {sidecar} was not fetched"
        );
        let sha1 = digest(HashAlgorithm::Sha1, bytes);
        let sha256 = digest(HashAlgorithm::Sha256, bytes);
        assert!(
            !harness.cas_has(&sha1, HashAlgorithm::Sha1).await,
            "quilt artifacts must not pretend to be identified by their sidecar digest"
        );
        assert!(
            harness.cas_has(&sha256, HashAlgorithm::Sha256).await,
            "computed SHA-256 for {path} must be in the CAS"
        );
    }

    let plan = harness
        .engine()
        .plan(&Harness::request(GAME, LoaderId::Quilt, QUILT_LOADER))
        .await
        .expect("plan");
    let hashless: Vec<_> = plan
        .artifacts
        .iter()
        .filter(|artifact| artifact.sidecar.is_some())
        .collect();
    assert_eq!(hashless.len(), 3);
    assert!(hashless.iter().all(|artifact| artifact.hashes.is_empty()));
}

#[tokio::test]
async fn plan_is_deterministic_and_resumable_with_sidecars() {
    let harness = Harness::start().await;
    harness
        .create_instance(GAME, LoaderId::Fabric, FABRIC_LOADER)
        .await;
    let request = Harness::request(GAME, LoaderId::Fabric, FABRIC_LOADER);

    let first = harness.engine().plan(&request).await.expect("plan");
    let second = harness.engine().plan(&request).await.expect("plan again");
    assert_eq!(first, second);
    assert_eq!(first.generation, 1);
    let json = first.to_json().expect("serialize");
    assert_eq!(first, InstallPlan::from_json(&json).expect("parse"));

    let loader_artifact = first
        .artifacts
        .iter()
        .find(|artifact| {
            artifact
                .relative_path
                .starts_with("net/fabricmc/fabric-loader")
        })
        .expect("fabric loader artifact");
    assert!(loader_artifact.hashes.is_empty());
    let sidecar = loader_artifact.sidecar.as_ref().expect("sidecar");
    assert!(sidecar.url.ends_with(".jar.sha1"));
    assert_eq!(sidecar.algorithm, HashAlgorithm::Sha1);

    // a hash mismatch is recoverable: fix the sidecar and resume the same plan
    let sidecar_path = format!(
        "/maven/net/fabricmc/fabric-loader/{FABRIC_LOADER}/fabric-loader-{FABRIC_LOADER}.jar.sha1"
    );
    harness
        .server
        .set_bytes(&sidecar_path, format!("{}\n", "0".repeat(40)));
    let error = harness
        .engine()
        .install(request)
        .await
        .expect_err("wrong sidecar digest must fail");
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
    let record = latest_installation(&harness, &GAME.replace('.', "-")).await;
    assert_eq!(record.state, InstallationState::Failed);
    assert!(
        !harness
            .data()
            .join("storage/versions/derived/fabric")
            .join(format!("fabric-loader-{FABRIC_LOADER}-{GAME}"))
            .join("version.json")
            .exists()
    );

    harness.server.set_bytes(
        &sidecar_path,
        format!("{}\n", harness.fixtures.fabric_loader_sha1),
    );
    let outcome = harness
        .fresh_engine()
        .await
        .resume(&record.id)
        .await
        .expect("resume");
    assert!(outcome.resumed);
    let id = InstanceId::parse(&GAME.replace('.', "-")).expect("instance id");
    assert_eq!(
        harness.instances().status(&id).await.expect("status").state,
        InstanceState::Ready
    );
}

#[tokio::test]
async fn unknown_game_and_loader_are_typed_errors() {
    let harness = Harness::start().await;
    harness
        .create_instance(OLD_GAME, LoaderId::Fabric, FABRIC_LOADER)
        .await;

    let error = harness
        .engine()
        .plan(&Harness::request(OLD_GAME, LoaderId::Fabric, FABRIC_LOADER))
        .await
        .expect_err("fabric does not list this game");
    match &error {
        InstallError::Metadata(source) => {
            assert!(matches!(
                source.as_ref(),
                MetadataError::UnknownGameVersion {
                    loader: "fabric",
                    ..
                }
            ));
        }
        other => panic!("expected a typed metadata error, got {other:?}"),
    }

    let error = harness
        .engine()
        .plan(&Harness::request(GAME, LoaderId::Fabric, "9.9.9"))
        .await
        .expect_err("unknown loader version");
    assert_eq!(error.category(), InstallErrorCategory::Request);
    assert!(
        error
            .to_string()
            .contains("does not publish loader version")
    );

    let registry = harness.registry();
    assert_eq!(registry.ids(), ["fabric", "quilt", "vanilla"]);
    match registry.require("neon") {
        Ok(_) => panic!("an unregistered loader must not resolve"),
        Err(error) => assert_eq!(error.category(), InstallErrorCategory::Unsupported),
    }
}

#[tokio::test]
async fn available_versions_keep_fabric_stable_and_quilt_unknown() {
    let harness = Harness::start().await;
    let fabric = FabricAdapter::new(harness.fabric.clone());
    let versions = fabric.available_versions(GAME).await.expect("fabric list");
    assert_eq!(versions.len(), 1);
    assert_eq!(versions[0].version, FABRIC_LOADER);
    assert_eq!(versions[0].channel, LoaderChannel::Stable);

    let quilt = QuiltAdapter::new(harness.quilt.clone());
    let versions = quilt.available_versions(GAME).await.expect("quilt list");
    assert_eq!(versions.len(), 1);
    assert_eq!(versions[0].channel, LoaderChannel::Unknown);
    assert!(!versions[0].channel.is_stable());

    let error = quilt
        .available_versions(OLD_GAME)
        .await
        .expect_err("unknown game");
    assert!(matches!(
        error,
        InstallError::Metadata(source)
            if matches!(source.as_ref(), MetadataError::UnknownGameVersion { loader: "quilt", .. })
    ));
}

#[tokio::test]
async fn adapters_and_engine_never_spawn_an_installer_process() {
    for (name, source) in [
        ("engine.rs", include_str!("../src/engine.rs")),
        ("adapter.rs", include_str!("../src/adapter.rs")),
        ("vanilla.rs", include_str!("../src/vanilla.rs")),
        ("fabric.rs", include_str!("../src/fabric.rs")),
        ("quilt.rs", include_str!("../src/quilt.rs")),
    ] {
        assert!(
            !source.contains("process::Command"),
            "{name} must not spawn a process"
        );
        assert!(
            !source.contains("Command::new"),
            "{name} must not spawn a process"
        );
        assert!(
            !source.contains("tokio::process"),
            "{name} must not spawn a process"
        );
    }

    // the adapter resolution carries the overlay contract the launch side needs
    let harness = Harness::start().await;
    let fabric = FabricAdapter::new(harness.fabric.clone());
    let game = VersionJson::parse(std::str::from_utf8(&harness.fixtures.game).expect("utf8"))
        .expect("game");
    let resolved = fabric
        .resolve(
            &Harness::request(GAME, LoaderId::Fabric, FABRIC_LOADER),
            &game,
        )
        .await
        .expect("resolve");
    assert_eq!(
        resolved.main_class(),
        Some("net.fabricmc.loader.impl.launch.knot.KnotClient")
    );
    assert_eq!(resolved.inherits_from(), Some(GAME));
    assert_eq!(resolved.java_requirement(), Some(17));
    assert_eq!(resolved.libraries().len(), 2);
    assert!(resolved.game_arguments().is_empty());
    assert_eq!(resolved.jvm_arguments().len(), 2);
}
