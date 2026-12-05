//! Forge/NeoForge end-to-end tests.
//!
//! Every installer is a real ZIP built in the test, every byte is served by the
//! local fixture origin, and processor execution goes through the real
//! `ProcessorEngine` with only the OS process seam replaced. The fixtures mirror
//! the shapes found in published installers: spec 0 without processors (1.12.2),
//! spec 0/1 with processors, installer-embedded jars and NeoForge's outputless
//! 21.x processors.

mod support;

use std::collections::VecDeque;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use launcher_core::{
    CreateInstanceRequest, GameChannel, InstanceId, InstanceManager, InstanceState, LoaderId,
    LoaderSpec,
};
use launcher_db::{Database, InstallationState};
use launcher_download::{DownloadManager, DownloadManagerConfig};
use launcher_install::{
    ForgeAdapter, GameRef, InstallEngine, InstallError, InstallErrorCategory, InstallOptions,
    InstallPlan, InstallRequest, LoaderAdapter, LoaderRegistry, LoaderRequest, NeoForgeAdapter,
    ProcessOutcome, ProcessRequest, ProcessRunner, ProcessText, ProcessorConsent, ProcessorEngine,
    ProcessorError, RuntimePreference,
};
use launcher_metadata::{
    ForgeConfig, ForgeMetadata, MojangConfig, MojangMetadata, NeoForgeConfig, NeoForgeMetadata,
};
use launcher_storage::{LocalStorage, VersionLocation, versions};
use launcher_utils::{HashAlgorithm, RetryPolicy, hash_reader};
use serde_json::{Value, json};
use support::FixtureServer;
use tempfile::TempDir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

const FORGE_112: &str = "1.12.2";
const FORGE_116: &str = "1.16.5";
const FORGE_120: &str = "1.20.1";
const NEO_120: &str = "1.20.1";
const NEO_211: &str = "1.21.1";

const FORGE_112_VERSION: &str = "14.23.5.2860";
const FORGE_116_VERSION: &str = "36.2.39";
const FORGE_120_VERSION: &str = "47.4.10";
const NEO_LEGACY_VERSION: &str = "47.1.106";
const NEO_MODERN_VERSION: &str = "21.1.268";

const PROC_JAR: &str = "net/example/proc/1.0/proc-1.0.jar";
const PROC_COORD: &str = "net.example:proc:1.0";
const MAIN_CLASS: &str = "com.example.Main";
const TOOL_JAR: &str = "net/example/tool/1.0/tool-1.0.jar";
const TOOL_COORD: &str = "net.example:tool:1.0";
const UNIVERSAL_JAR: &str = "net/example/forge-universal/1.0/forge-universal-1.0.jar";
const UNIVERSAL_COORD: &str = "net.example:forge-universal:1.0";
const PATCHED: &[u8] = b"patched-installer-output";
const PATCHED_JAR: &str = "com/example/patched.jar";

fn sha1(bytes: &[u8]) -> String {
    hash_reader(HashAlgorithm::Sha1, bytes).expect("sha1")
}

fn options() -> SimpleFileOptions {
    SimpleFileOptions::default().compression_method(CompressionMethod::Stored)
}

fn jar_with_manifest() -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = ZipWriter::new(&mut cursor);
        writer
            .start_file("META-INF/MANIFEST.MF", options())
            .expect("manifest entry");
        writer
            .write_all(
                format!("Manifest-Version: 1.0\r\nMain-Class: {MAIN_CLASS}\r\n\r\n").as_bytes(),
            )
            .expect("manifest");
        writer.finish().expect("finish");
    }
    cursor.into_inner()
}

#[derive(Clone)]
struct InstallerSpec {
    flavor: &'static str,
    maven_version: String,
    version_json: Value,
    profile: Value,
}

fn installer_zip(spec: &InstallerSpec) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = ZipWriter::new(&mut cursor);
        writer
            .start_file("install_profile.json", options())
            .expect("profile entry");
        writer
            .write_all(spec.profile.to_string().as_bytes())
            .expect("profile");
        writer
            .start_file("version.json", options())
            .expect("version entry");
        writer
            .write_all(spec.version_json.to_string().as_bytes())
            .expect("version");
        for (name, bytes) in [
            (format!("maven/{PROC_JAR}"), jar_with_manifest()),
            (format!("maven/{UNIVERSAL_JAR}"), b"universal".to_vec()),
        ] {
            writer.start_file(name, options()).expect("maven entry");
            writer.write_all(&bytes).expect("maven bytes");
        }
        writer.finish().expect("finish");
    }
    cursor.into_inner()
}

fn base_library(name: &str, base: &str) -> Value {
    json!({
        "name": name,
        "downloads": {"artifact": {
            "path": TOOL_JAR,
            "sha1": sha1(b"tool"),
            "size": 4,
            "url": format!("{base}/maven/{TOOL_JAR}"),
        }},
    })
}

fn embedded_universal() -> Value {
    json!({
        "name": UNIVERSAL_COORD,
        "downloads": {"artifact": {
            "path": UNIVERSAL_JAR,
            "sha1": sha1(b"universal"),
            "size": 9,
            "url": "",
        }},
    })
}

fn forge_spec(game: &'static str, loader_version: String, base: &str) -> InstallerSpec {
    let maven_version = format!("{game}-{loader_version}");
    let profile_version = format!("{game}-forge-{loader_version}");
    let spec_marker = match game {
        FORGE_112 => 0,
        FORGE_116 => 0,
        _ => 1,
    };
    let processors = match game {
        FORGE_112 => Vec::new(),
        _ => vec![json!({
            "jar": PROC_COORD,
            "classpath": [],
            "args": ["--out", "{ROOT}/libraries/com/example/patched.jar"],
            "outputs": {"{ROOT}/libraries/com/example/patched.jar": sha1(PATCHED)},
            "sides": ["client"],
        })],
    };
    let mut profile = json!({
        "spec": spec_marker,
        "profile": "forge",
        "version": profile_version,
        "minecraft": game,
        "json": "/version.json",
        "data": {},
        "processors": processors,
        "libraries": [base_library(TOOL_COORD, base)],
    });
    if spec_marker == 0 {
        profile["path"] = json!(format!("net.example:forge:{maven_version}"));
    } else {
        profile["serverJarPath"] = json!(
            "{LIBRARY_DIR}/net/minecraft/server/{MINECRAFT_VERSION}/server-{MINECRAFT_VERSION}.jar"
        );
    }
    let version_json = if game == FORGE_112 {
        json!({
            "id": profile_version,
            "inheritsFrom": game,
            "type": "release",
            "mainClass": "net.minecraft.launchwrapper.Launch",
            "minecraftArguments": "--username ${auth_player_name} --gameDir ${game_directory}",
            "logging": {},
            "libraries": [embedded_universal()],
        })
    } else {
        json!({
            "id": profile_version,
            "inheritsFrom": game,
            "type": "release",
            "mainClass": "cpw.mods.bootstraplauncher.BootstrapLauncher",
            "arguments": {"game": [], "jvm": ["-Dforge=true"]},
            "logging": {},
            "libraries": [embedded_universal()],
        })
    };
    InstallerSpec {
        flavor: "forge",
        maven_version,
        version_json,
        profile,
    }
}

fn neoforge_spec(game: &'static str, version: &str, legacy: bool, base: &str) -> InstallerSpec {
    let profile_version = format!("neoforge-{version}");
    let processors = vec![json!({
        "jar": PROC_COORD,
        "classpath": [],
        "args": [],
        "sides": ["client"],
    })];
    let profile = json!({
        "spec": 1,
        "profile": "NeoForge",
        "version": profile_version,
        "minecraft": game,
        "json": "/version.json",
        "serverJarPath": "{LIBRARY_DIR}/server.jar",
        "data": {},
        "processors": processors,
        "libraries": [base_library(TOOL_COORD, base)],
    });
    let version_json = json!({
        "id": profile_version,
        "inheritsFrom": game,
        "type": "release",
        "mainClass": "cpw.mods.bootstraplauncher.BootstrapLauncher",
        "arguments": {"game": [], "jvm": ["-Dneoforge=true"]},
        "logging": {},
        "libraries": [embedded_universal()],
    });
    InstallerSpec {
        flavor: if legacy {
            "neoforge-legacy"
        } else {
            "neoforge-modern"
        },
        maven_version: if legacy {
            format!("{game}-{version}")
        } else {
            version.to_owned()
        },
        version_json,
        profile,
    }
}

struct Harness {
    server: FixtureServer,
    dir: TempDir,
    db: Database,
    storage: LocalStorage,
    metadata: Arc<MojangMetadata>,
    forge: Arc<ForgeMetadata>,
    neoforge: Arc<NeoForgeMetadata>,
    downloads: DownloadManager,
}

impl Harness {
    async fn start() -> Self {
        let server = FixtureServer::start().await;
        let base = server.base_url();
        install_fixtures(&server, &base);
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
        let forge = Arc::new(
            ForgeMetadata::new(
                db.clone(),
                ForgeConfig {
                    maven_url: format!("{base}/"),
                    promotions_url: format!("{base}/promotions_slim.json"),
                    ..ForgeConfig::default()
                },
            )
            .expect("forge metadata"),
        );
        let neoforge = Arc::new(
            NeoForgeMetadata::new(
                db.clone(),
                NeoForgeConfig {
                    maven_url: format!("{base}/"),
                    ..NeoForgeConfig::default()
                },
            )
            .expect("neoforge metadata"),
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
            forge,
            neoforge,
            downloads,
        }
    }

    fn instances(&self) -> InstanceManager {
        InstanceManager::new(self.db.clone(), self.dir.path())
    }

    fn registry(&self) -> LoaderRegistry {
        LoaderRegistry::default()
            .with_forge(
                self.forge.clone(),
                Arc::new(self.downloads.clone()),
                self.storage.clone(),
            )
            .with_neoforge(
                self.neoforge.clone(),
                Arc::new(self.downloads.clone()),
                self.storage.clone(),
            )
    }

    fn engine(&self, processors: ProcessorEngine) -> InstallEngine {
        InstallEngine::new(
            self.storage.clone(),
            self.downloads.clone(),
            self.metadata.clone(),
            self.instances(),
            self.registry(),
        )
        .with_resources_base(self.server.base_url())
        .with_processor_engine(processors)
    }

    async fn fresh_engine(&self, processors: ProcessorEngine) -> InstallEngine {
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
        .with_processor_engine(processors)
    }

    async fn create_instance(&self, id: &str, game: &str, loader: LoaderId, version: &str) {
        let id = InstanceId::parse(id).expect("instance id");
        let mut request = CreateInstanceRequest::new(id.clone(), "Forge Test", game);
        request.loader = LoaderSpec::with_version(loader, version);
        self.instances().create(request).await.expect("create");
    }

    fn request(&self, id: &str, game: &str, loader: LoaderId, version: &str) -> InstallRequest {
        InstallRequest {
            instance_id: InstanceId::parse(id).expect("instance id"),
            game: GameRef {
                version: game.to_owned(),
                channel: GameChannel::Release,
            },
            loader: Some(LoaderRequest {
                id: loader,
                version: version.to_owned(),
            }),
            side: launcher_install::InstallSide::Client,
            options: InstallOptions {
                processor_java: Some(fake_java()),
                ..InstallOptions::default()
            },
            java: RuntimePreference::Auto,
        }
    }

    fn data(&self) -> &Path {
        self.dir.path()
    }

    /// Assert that a cache staging namespace has no live files left.
    fn assert_cache_namespace_empty(&self, namespace: &str) {
        let root = self.data().join("cache");
        let Ok(entries) = std::fs::read_dir(&root) else {
            return;
        };
        for entry in entries.flatten() {
            if !entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                continue;
            }
            let namespace_dir = entry.path().join(namespace);
            if !namespace_dir.is_dir() {
                continue;
            }
            assert!(
                std::fs::read_dir(&namespace_dir)
                    .expect("namespace dir")
                    .next()
                    .is_none(),
                "`{namespace}` left staging files behind: {}",
                namespace_dir.display()
            );
        }
    }

    fn libraries_root(&self) -> PathBuf {
        self.data().join("storage/libraries")
    }

    fn versions_root(&self) -> PathBuf {
        self.data().join("storage/versions")
    }
}

fn fake_java() -> PathBuf {
    std::env::temp_dir().join("clyro-test-java").join("java")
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

#[derive(Clone, Default)]
struct ScriptedRunner {
    outcomes: Arc<Mutex<VecDeque<ProcessOutcome>>>,
    corrupt: bool,
    requests: Arc<Mutex<Vec<ProcessRequest>>>,
}

impl ScriptedRunner {
    fn corrupting() -> Self {
        Self {
            corrupt: true,
            ..Self::default()
        }
    }

    fn requests(&self) -> Vec<ProcessRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl ProcessRunner for ScriptedRunner {
    async fn run(&self, request: ProcessRequest) -> Result<ProcessOutcome, ProcessorError> {
        self.requests.lock().unwrap().push(request.clone());
        let args: Vec<String> = request
            .args
            .iter()
            .map(|value| value.to_string_lossy().into_owned())
            .collect();
        if let Some(position) = args.iter().position(|value| value == "--out") {
            let path = PathBuf::from(&args[position + 1]);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("output dir");
            }
            let bytes: &[u8] = if self.corrupt {
                b"not-the-declared-output"
            } else {
                PATCHED
            };
            std::fs::write(&path, bytes).expect("output");
        }
        Ok(self
            .outcomes
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(ProcessOutcome {
                exit_code: Some(0),
                timed_out: false,
                cancelled: false,
                duration: Duration::from_millis(1),
                stdout: ProcessText::default(),
                stderr: ProcessText::default(),
            }))
    }
}

fn engines() -> ProcessorEngine {
    ProcessorEngine::with_runner(Arc::new(ScriptedRunner::default()))
}

async fn latest_installation(harness: &Harness, instance: &str) -> launcher_db::InstallationRecord {
    harness
        .db
        .installations()
        .latest_for_instance(instance)
        .await
        .expect("query")
        .expect("row")
}

fn install_fixtures(server: &FixtureServer, base: &str) {
    let client = b"forge-client-fixture".to_vec();
    let vanilla_lib = b"forges-vanilla-lib".to_vec();
    let client_sha1 = sha1(&client);
    server.set_bytes("/client.jar", client.clone());
    server.set_bytes("/vanilla-lib.jar", vanilla_lib.clone());
    server.set_bytes("/maven/net/example/tool/1.0/tool-1.0.jar", b"tool");

    let games = [
        (FORGE_112, 8u32),
        (FORGE_116, 8),
        (FORGE_120, 17),
        (NEO_211, 21),
    ];
    let mut manifest_versions = Vec::new();
    for (game, major) in games {
        let mut body = json!({
            "id": game,
            "type": "release",
            "mainClass": "net.minecraft.client.main.Main",
            "downloads": {"client": {
                "sha1": client_sha1,
                "size": client.len() as u64,
                "url": format!("{base}/client.jar"),
            }},
            "javaVersion": {"component": "test", "majorVersion": major},
            "libraries": [{
                "name": "com.example:vanilla-lib:1.0",
                "downloads": {"artifact": {
                    "path": "com/example/vanilla-lib/1.0/vanilla-lib-1.0.jar",
                    "sha1": sha1(&vanilla_lib),
                    "size": vanilla_lib.len() as u64,
                    "url": format!("{base}/vanilla-lib.jar"),
                }},
            }],
        });
        if game == FORGE_112 {
            body["minecraftArguments"] =
                json!("--username ${auth_player_name} --gameDir ${game_directory}");
        } else {
            body["arguments"] = json!({"game": ["--username", "${auth_player_name}"], "jvm": ["-cp", "${classpath}"]});
        }
        let bytes = serde_json::to_vec(&body).expect("version");
        server.set_json(&format!("/{game}.json"), bytes.clone());
        manifest_versions.push(json!({
            "id": game,
            "type": "release",
            "url": format!("{base}/{game}.json"),
            "time": "2024-01-01T00:00:00+00:00",
            "releaseTime": "2024-01-01T00:00:00+00:00",
            "sha1": sha1(&bytes),
        }));
    }
    // the NeoForge 1.20.1 fork shares the 1.20.1 vanilla document
    server.set_json(&format!("/{NEO_120}.json"), {
        let body = json!({
            "id": NEO_120,
            "type": "release",
            "mainClass": "net.minecraft.client.main.Main",
            "arguments": {"game": [], "jvm": []},
            "downloads": {"client": {
                "sha1": client_sha1,
                "size": client.len() as u64,
                "url": format!("{base}/client.jar"),
            }},
            "javaVersion": {"component": "test", "majorVersion": 17},
            "libraries": [{
                "name": "com.example:vanilla-lib:1.0",
                "downloads": {"artifact": {
                    "path": "com/example/vanilla-lib/1.0/vanilla-lib-1.0.jar",
                    "sha1": sha1(&vanilla_lib),
                    "size": vanilla_lib.len() as u64,
                    "url": format!("{base}/vanilla-lib.jar"),
                }},
            }],
        });
        serde_json::to_vec(&body).expect("neoforge vanilla")
    });

    let manifest = json!({
        "latest": {"release": FORGE_120, "snapshot": NEO_211},
        "versions": manifest_versions,
    });
    server.set_json(
        "/version_manifest_v2.json",
        serde_json::to_vec(&manifest).expect("manifest"),
    );

    let forge_installers = vec![
        forge_spec(FORGE_112, FORGE_112_VERSION.to_owned(), base),
        forge_spec(FORGE_116, FORGE_116_VERSION.to_owned(), base),
        forge_spec(FORGE_120, FORGE_120_VERSION.to_owned(), base),
        neoforge_spec(NEO_120, NEO_LEGACY_VERSION, true, base),
        neoforge_spec(NEO_211, NEO_MODERN_VERSION, false, base),
    ];
    for spec in &forge_installers {
        let bytes = installer_zip(spec);
        let path = match spec.flavor {
            "neoforge-legacy" => format!(
                "/net/neoforged/forge/1.20.1-{}/forge-1.20.1-{}-installer.jar",
                NEO_LEGACY_VERSION, NEO_LEGACY_VERSION
            ),
            "neoforge-modern" => format!(
                "/net/neoforged/neoforge/{NEO_MODERN_VERSION}/neoforge-{NEO_MODERN_VERSION}-installer.jar"
            ),
            _ => format!(
                "/net/minecraftforge/forge/{}/{}-installer.jar",
                spec.maven_version,
                format_args!("forge-{}", spec.maven_version)
            ),
        };
        server.set_bytes(&path, bytes.clone());
        server.set_bytes(&format!("{path}.sha1"), format!("{}\n", sha1(&bytes)));
    }

    let forge_versions = ["1.12.2-14.23.5.2860", "1.16.5-36.2.39", "1.20.1-47.4.10"];
    let forge_xml = maven_xml("net.minecraftforge", "forge", &forge_versions);
    server.set_bytes("/net/minecraftforge/forge/maven-metadata.xml", forge_xml);
    server.set_json(
        "/promotions_slim.json",
        serde_json::to_vec(&json!({"promos": {
            "1.20.1-recommended": "47.4.10",
            "1.20.1-latest": "47.4.10",
        }}))
        .expect("promotions"),
    );

    let neoforge_xml = maven_xml("net.neoforged", "neoforge", &["21.1.268"]);
    server.set_bytes("/net/neoforged/neoforge/maven-metadata.xml", neoforge_xml);
    let legacy_xml = maven_xml("net.neoforged", "forge", &["1.20.1-47.1.106"]);
    server.set_bytes("/net/neoforged/forge/maven-metadata.xml", legacy_xml);
}

fn maven_xml(group: &str, artifact: &str, versions: &[&str]) -> Vec<u8> {
    let entries: String = versions
        .iter()
        .map(|version| format!("<version>{version}</version>"))
        .collect();
    format!(
        "<metadata><groupId>{group}</groupId><artifactId>{artifact}</artifactId>\
         <versioning><latest>{}</latest><release>{}</release><versions>{entries}</versions></versioning></metadata>",
        versions.last().copied().unwrap_or(""),
        versions.last().copied().unwrap_or(""),
    )
    .into_bytes()
}

fn plan_requires_consent(plan: &InstallPlan, loader: &str) -> bool {
    matches!(
        plan.steps.iter().find(|step| matches!(step, launcher_install::InstallStep::RunProcessor { .. })),
        Some(launcher_install::InstallStep::RunProcessor { processor }) if processor.starts_with(loader)
    )
}

#[tokio::test]
async fn forge_1_12_2_without_processors_installs_and_writes_derived_profile() {
    let harness = Harness::start().await;
    harness
        .create_instance("forge-112", FORGE_112, LoaderId::Forge, FORGE_112_VERSION)
        .await;
    let request = harness.request("forge-112", FORGE_112, LoaderId::Forge, FORGE_112_VERSION);

    let plan = harness
        .engine(engines())
        .plan(&request)
        .await
        .expect("plan");
    assert!(!plan.needs_processors());
    assert!(plan.installer.is_some());
    assert!(
        plan.embedded_libraries
            .iter()
            .any(|library| library.relative_path == UNIVERSAL_JAR)
    );

    let outcome = harness
        .engine(engines())
        .install(request)
        .await
        .expect("install");
    assert_eq!(outcome.generation, 1);
    let status = harness
        .instances()
        .status(&InstanceId::parse("forge-112").expect("id"))
        .await
        .expect("status");
    assert_eq!(status.state, InstanceState::Ready);

    let profile_id = format!("{FORGE_112}-forge-{FORGE_112_VERSION}");
    let stored = versions::load(
        harness.versions_root(),
        &VersionLocation::derived("forge", profile_id.clone()).expect("location"),
    )
    .expect("profile");
    let profile: Value = serde_json::from_slice(&stored.raw).expect("json");
    assert_eq!(profile["inheritsFrom"], FORGE_112);
    assert_eq!(profile["mainClass"], "net.minecraft.launchwrapper.Launch");
    assert!(profile["minecraftArguments"].is_string());

    assert!(
        harness
            .libraries_root()
            .join(UNIVERSAL_JAR.replace('/', "\\"))
            .is_file(),
        "the embedded forge jar must be extracted"
    );
    assert!(
        harness
            .libraries_root()
            .join(TOOL_JAR.replace('/', "\\"))
            .is_file()
    );
    assert!(
        harness
            .libraries_root()
            .join("com/example/vanilla-lib/1.0/vanilla-lib-1.0.jar")
            .is_file()
    );
}

#[tokio::test]
async fn forge_with_processors_requires_consent_then_runs_the_real_engine() {
    let harness = Harness::start().await;
    harness
        .create_instance("forge-116", FORGE_116, LoaderId::Forge, FORGE_116_VERSION)
        .await;
    let mut request = harness.request("forge-116", FORGE_116, LoaderId::Forge, FORGE_116_VERSION);

    let plan = harness
        .engine(engines())
        .plan(&request)
        .await
        .expect("plan with processors");
    assert!(plan.needs_processors());
    assert_eq!(
        plan.steps
            .iter()
            .filter(|step| matches!(step, launcher_install::InstallStep::RunProcessor { .. }))
            .count(),
        1
    );
    assert!(plan.installer.is_some());
    assert!(
        plan.artifacts
            .iter()
            .any(|artifact| artifact.id == format!("installer-library:{TOOL_JAR}"))
    );

    let error = harness
        .engine(engines())
        .install(request.clone())
        .await
        .expect_err("consent is required");
    assert!(matches!(
        error,
        InstallError::ProcessorConsentRequired { .. }
    ));
    assert_eq!(error.category(), InstallErrorCategory::Consent);
    assert_eq!(
        harness.server.count("/client.jar"),
        0,
        "no download before consent"
    );

    request.options.processors = ProcessorConsent {
        enabled: true,
        ..ProcessorConsent::default()
    };
    let outcome = harness
        .engine(engines())
        .install(request)
        .await
        .expect("consented install");
    assert_eq!(outcome.generation, 1);
    let status = harness
        .instances()
        .status(&InstanceId::parse("forge-116").expect("id"))
        .await
        .expect("status");
    assert_eq!(status.state, InstanceState::Ready);
    let patched = harness
        .libraries_root()
        .join(PATCHED_JAR.replace('/', "\\"));
    assert!(patched.is_file(), "{}", patched.display());
    assert_eq!(std::fs::read(&patched).expect("patched"), PATCHED);
}

#[tokio::test]
async fn forge_1_20_1_spec1_with_processors_installs() {
    let harness = Harness::start().await;
    harness
        .create_instance("forge-120", FORGE_120, LoaderId::Forge, FORGE_120_VERSION)
        .await;
    let mut request = harness.request("forge-120", FORGE_120, LoaderId::Forge, FORGE_120_VERSION);
    request.options.processors = ProcessorConsent {
        enabled: true,
        ..ProcessorConsent::default()
    };
    let runner = ScriptedRunner::default();
    let outcome = harness
        .engine(ProcessorEngine::with_runner(Arc::new(runner.clone())))
        .install(request)
        .await
        .expect("install");
    assert_eq!(outcome.generation, 1);
    assert_eq!(runner.requests().len(), 1);
    harness.assert_cache_namespace_empty("install-staging");
    harness.assert_cache_namespace_empty("processor-staging");
    let profile_id = format!("{FORGE_120}-forge-{FORGE_120_VERSION}");
    assert!(
        harness
            .versions_root()
            .join("derived/forge")
            .join(&profile_id)
            .join("version.json")
            .is_file()
    );
}

#[tokio::test]
async fn neoforge_legacy_and_modern_coordinates_install() {
    let harness = Harness::start().await;
    harness
        .create_instance(
            "neo-legacy",
            NEO_120,
            LoaderId::NeoForge,
            NEO_LEGACY_VERSION,
        )
        .await;
    harness
        .create_instance(
            "neo-modern",
            NEO_211,
            LoaderId::NeoForge,
            NEO_MODERN_VERSION,
        )
        .await;

    for (id, game, version, expected_id) in [
        (
            "neo-legacy",
            NEO_120,
            NEO_LEGACY_VERSION,
            format!("neoforge-{NEO_LEGACY_VERSION}"),
        ),
        (
            "neo-modern",
            NEO_211,
            NEO_MODERN_VERSION,
            format!("neoforge-{NEO_MODERN_VERSION}"),
        ),
    ] {
        let mut request = harness.request(id, game, LoaderId::NeoForge, version);
        request.options.processors = ProcessorConsent {
            enabled: true,
            ..ProcessorConsent::default()
        };
        let plan = harness
            .engine(engines())
            .plan(&request)
            .await
            .expect("neoforge plan");
        assert!(plan_requires_consent(&plan, "neoforge"));
        let outcome = harness
            .engine(engines())
            .install(request)
            .await
            .expect("neoforge install");
        assert_eq!(outcome.generation, 1);
        let stored = versions::load(
            harness.versions_root(),
            &VersionLocation::derived("neoforge", expected_id.clone()).expect("location"),
        )
        .expect("profile");
        let profile: Value = serde_json::from_slice(&stored.raw).expect("json");
        assert_eq!(profile["inheritsFrom"], game);
        assert_eq!(
            profile["mainClass"],
            "cpw.mods.bootstraplauncher.BootstrapLauncher"
        );
        let status = harness
            .instances()
            .status(&InstanceId::parse(id).expect("id"))
            .await
            .expect("status");
        assert_eq!(status.state, InstanceState::Ready);
    }
}

#[tokio::test]
async fn installer_sha1_mismatch_fails_and_a_later_attempt_succeeds() {
    let harness = Harness::start().await;
    harness
        .create_instance(
            "forge-corrupt",
            FORGE_112,
            LoaderId::Forge,
            FORGE_112_VERSION,
        )
        .await;
    let installer_path = format!(
        "/net/minecraftforge/forge/1.12.2-{FORGE_112_VERSION}/forge-1.12.2-{FORGE_112_VERSION}-installer.jar"
    );
    harness.server.set_corrupt(&installer_path);

    let request = harness.request(
        "forge-corrupt",
        FORGE_112,
        LoaderId::Forge,
        FORGE_112_VERSION,
    );
    let error = harness
        .engine(engines())
        .install(request.clone())
        .await
        .expect_err("corrupt installer");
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
    let id = InstanceId::parse("forge-corrupt").expect("id");
    let status = harness.instances().status(&id).await.expect("status");
    assert_ne!(status.state, InstanceState::Ready);
    assert!(
        !harness
            .versions_root()
            .join("derived/forge/1.12.2-forge-14.23.5.2860/version.json")
            .exists()
    );

    harness.server.clear_corrupt(&installer_path);
    let outcome = harness
        .engine(engines())
        .install(request)
        .await
        .expect("retry after fixing the sidecar");
    assert_eq!(outcome.generation, 1);
    let status = harness.instances().status(&id).await.expect("status");
    assert_eq!(status.state, InstanceState::Ready);
}

#[tokio::test]
async fn processor_output_hash_mismatch_fails_without_publishing_outputs() {
    let harness = Harness::start().await;
    harness
        .create_instance(
            "forge-output",
            FORGE_116,
            LoaderId::Forge,
            FORGE_116_VERSION,
        )
        .await;
    let mut request = harness.request(
        "forge-output",
        FORGE_116,
        LoaderId::Forge,
        FORGE_116_VERSION,
    );
    request.options.processors = ProcessorConsent {
        enabled: true,
        ..ProcessorConsent::default()
    };

    let error = harness
        .engine(ProcessorEngine::with_runner(Arc::new(
            ScriptedRunner::corrupting(),
        )))
        .install(request.clone())
        .await
        .expect_err("wrong output bytes");
    assert_eq!(error.category(), InstallErrorCategory::Integrity);
    assert!(
        !harness
            .libraries_root()
            .join(PATCHED_JAR.replace('/', "\\"))
            .exists()
    );
    let record = latest_installation(&harness, "forge-output").await;
    assert_eq!(record.state, InstallationState::Failed);

    let outcome = harness
        .fresh_engine(ProcessorEngine::with_runner(Arc::new(
            ScriptedRunner::default(),
        )))
        .await
        .resume(&record.id)
        .await
        .expect("resume with a good runner");
    assert!(outcome.resumed);
    assert!(
        harness
            .libraries_root()
            .join(PATCHED_JAR.replace('/', "\\"))
            .is_file()
    );
}

#[tokio::test]
async fn plans_are_deterministic_resumable_and_round_trip() {
    let harness = Harness::start().await;
    harness
        .create_instance("forge-plan", FORGE_116, LoaderId::Forge, FORGE_116_VERSION)
        .await;
    let request = harness.request("forge-plan", FORGE_116, LoaderId::Forge, FORGE_116_VERSION);
    let first = harness
        .engine(engines())
        .plan(&request)
        .await
        .expect("plan");
    let second = harness
        .engine(engines())
        .plan(&request)
        .await
        .expect("plan again");
    assert_eq!(first, second);
    let text = first.to_json().expect("serialize");
    assert_eq!(first, InstallPlan::from_json(&text).expect("parse"));
    assert!(
        first
            .execution
            .processor_java
            .as_deref()
            .is_some_and(|path| Path::new(path).is_absolute())
    );
}

#[tokio::test]
async fn available_versions_come_from_maven_and_promotions() {
    let harness = Harness::start().await;
    let forge = ForgeAdapter::new(
        harness.forge.clone(),
        Arc::new(harness.downloads.clone()),
        harness.storage.clone(),
    );
    let versions = forge
        .available_versions(FORGE_120)
        .await
        .expect("forge list");
    assert!(
        versions
            .iter()
            .any(|version| version.version == FORGE_120_VERSION)
    );
    let recommended = versions
        .iter()
        .find(|version| version.version == FORGE_120_VERSION)
        .expect("recommended");
    assert_eq!(
        recommended.channel,
        launcher_metadata::LoaderChannel::Stable
    );

    let neoforge = NeoForgeAdapter::new(
        harness.neoforge.clone(),
        Arc::new(harness.downloads.clone()),
        harness.storage.clone(),
    );
    let legacy = neoforge
        .available_versions(NEO_120)
        .await
        .expect("legacy list");
    assert_eq!(legacy[0].version, NEO_LEGACY_VERSION);
    let modern = neoforge
        .available_versions(NEO_211)
        .await
        .expect("modern list");
    assert_eq!(modern[0].version, NEO_MODERN_VERSION);
}
