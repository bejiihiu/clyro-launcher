//! Scenario 1: fresh data root -> vanilla instance -> real install -> launch plan.

#![forbid(unsafe_code)]

use std::path::Path;

use launcher_core::{InstanceId, InstanceSettings};
use launcher_e2e::env::E2eEnv;
use launcher_e2e::fixture::FixtureServer;
use launcher_e2e::fixtures::{VanillaFixture, publish_vanilla};
use launcher_launch::{LaunchAuth, LaunchError, LaunchPaths, LaunchPlan, LaunchPlanBuilder};
use launcher_metadata::VersionJson;
use launcher_resolver::{DependencyResolver, ResolveContext, ResolveRequest, resolve_version};
use launcher_runtime::{JavaRuntime, host_arch, host_os};
use launcher_storage::{RuntimeSource, StorageCategory, VersionLocation, versions};
use launcher_utils::{ContentHash, HashAlgorithm, verify_file};
use tempfile::TempDir;
use uuid::Uuid;

const GAME: &str = "1.20.6";

fn fake_java(root: &Path) -> JavaRuntime {
    let home = root.join("fake-jdk-21");
    let bin = home.join("bin");
    std::fs::create_dir_all(&bin).expect("java bin dir");
    let path = bin.join(if cfg!(windows) { "java.exe" } else { "java" });
    std::fs::write(&path, b"fake java executable, never spawned").expect("fake java");
    JavaRuntime {
        path,
        home,
        major: 21,
        full_version: "21.0.2".to_owned(),
        vendor: "e2e".to_owned(),
        arch: host_arch().to_owned(),
        os: host_os().to_owned(),
        source: RuntimeSource::Managed,
        installed_at: 0,
    }
}

async fn build_plan(
    env: &E2eEnv,
    instance: &InstanceId,
    java: &JavaRuntime,
) -> Result<LaunchPlan, LaunchError> {
    let data = &env.data_root;
    let versions_root = data.join("storage/versions");
    let location = VersionLocation::vanilla(GAME).expect("version location");
    let stored = versions::load(&versions_root, &location).expect("stored version profile");
    let game =
        VersionJson::parse(std::str::from_utf8(&stored.raw).expect("version profile is utf-8"))
            .expect("parse version profile");
    let merged = resolve_version(&game, None, |_| None).expect("merge version");
    let dependencies = DependencyResolver::new()
        .resolve(&ResolveRequest::new(&merged, ResolveContext::current()))
        .expect("resolve dependencies");

    let manifest = env.instances.get(instance).await.expect("manifest");
    let paths = env.paths(instance);
    let game_dir = paths
        .game_dir_for(&manifest.paths.game_directory)
        .expect("game dir");
    let log_dir = game_dir.join("logs");
    std::fs::create_dir_all(&log_dir).expect("log dir");

    let client_jar = versions_root
        .join("vanilla")
        .join(GAME)
        .join(format!("{GAME}.jar"));
    let launch_paths = LaunchPaths {
        instance_root: data.join("instances"),
        libraries_root: data.join("storage/libraries"),
        assets_root: data.join("storage/assets"),
        natives_root: data.join("storage/natives"),
        log_dir,
        client_jar,
        logging_config: None,
    };
    let auth = LaunchAuth::offline(
        "E2E",
        Uuid::parse_str("069a79f4-44e9-4726-a5be-fca90e38aaf5").expect("uuid"),
    )
    .expect("offline auth");

    LaunchPlanBuilder::new(
        manifest,
        merged,
        dependencies,
        java.clone(),
        InstanceSettings::default(),
        auth,
        launch_paths,
    )
    .build()
}

#[tokio::test]
async fn fresh_vanilla_install_is_ready_and_builds_a_launch_plan() {
    let server = FixtureServer::start().await;
    let base = server.base_url();
    let fixture: VanillaFixture = publish_vanilla(&server, &base, GAME);
    let temp = TempDir::new().expect("temp dir");
    let env = E2eEnv::open(&temp.path().join("data"), &server).await;

    let instance = env.create_vanilla_instance("fresh", GAME).await;
    let outcome = env.install_vanilla(&instance, GAME).await;
    assert_eq!(outcome.generation, 1);
    assert!(!outcome.resumed);
    assert!(outcome.artifacts >= 4, "client + libraries + asset index");

    assert_eq!(
        env.state(&instance).await,
        launcher_core::InstanceState::Ready
    );
    let record = env.latest_installation(&instance).await;
    assert_eq!(record.state, launcher_db::InstallationState::Committed);

    let data = &env.data_root;
    let client_jar = data
        .join("storage/versions/vanilla")
        .join(GAME)
        .join(format!("{GAME}.jar"));
    assert!(client_jar.is_file());
    let client_hash =
        ContentHash::new(HashAlgorithm::Sha1, &fixture.client_sha1).expect("client hash");
    assert!(
        env.storage
            .cas()
            .contains(&client_hash)
            .await
            .expect("cas contains client")
    );
    assert!(
        verify_file(&client_jar, &client_hash).expect("verify client jar"),
        "installed client jar must match the metadata digest"
    );
    for library in &fixture.libraries {
        let path = data.join("storage/libraries").join(&library.relative);
        assert!(path.is_file(), "missing library {}", path.display());
    }
    for asset in &fixture.assets {
        let path = launcher_storage::asset_path(
            data.join("storage/assets"),
            &ContentHash::new(HashAlgorithm::Sha1, &asset.sha1).expect("asset hash"),
        )
        .expect("asset path");
        assert!(path.is_file(), "missing asset object {}", path.display());
    }
    assert_eq!(server.count(&fixture.client_route), 1);
    for library in &fixture.libraries {
        assert_eq!(server.count(&library.route), 1);
    }
    assert_eq!(
        server.count("/asset_index.json"),
        2,
        "metadata fetch + install artifact"
    );

    let java = fake_java(temp.path());
    let plan = build_plan(&env, &instance, &java)
        .await
        .expect("launch plan");

    assert_eq!(plan.instance, instance);
    assert_eq!(plan.main_class, "net.minecraft.client.main.Main");
    assert_eq!(plan.java, java.path);
    assert_eq!(plan.assets_index.as_deref(), Some("e2e"));

    let args: Vec<String> = plan
        .args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert!(args.contains(&"-cp".to_owned()));
    assert!(args.contains(&plan.classpath.joined_lossy()));
    assert!(args.contains(&"net.minecraft.client.main.Main".to_owned()));
    assert!(args.contains(&"--username".to_owned()));
    assert!(args.contains(&"E2E".to_owned()));
    assert!(
        args.iter()
            .any(|arg| arg.starts_with("-Djava.library.path=")),
        "native path must be present"
    );
    assert!(
        !args.iter().any(|arg| arg.contains("${")),
        "no unresolved placeholders: {args:?}"
    );
    let entries = plan.classpath.entries();
    assert!(
        entries.iter().any(|entry| entry.ends_with("lib1-1.0.jar")),
        "library must be on the classpath"
    );
    assert!(entries.contains(&client_jar));
    assert!(plan.natives_dir.starts_with(data.join("storage/natives")));
    plan.validate().expect("plan is runnable as-is");

    // Missing pieces are real errors, not warnings.
    let lib_path = data
        .join("storage/libraries")
        .join(&fixture.libraries[0].relative);
    let lib_bytes = std::fs::read(&lib_path).expect("read library");
    std::fs::remove_file(&lib_path).expect("remove library");
    let error = build_plan(&env, &instance, &java)
        .await
        .expect_err("missing library must fail");
    assert!(
        matches!(error, LaunchError::MissingFile { .. }),
        "unexpected error: {error:?}"
    );
    std::fs::write(&lib_path, lib_bytes).expect("restore library");

    let index_path = launcher_storage::asset_index_path(data.join("storage/assets"), "e2e")
        .expect("asset index path");
    let index_bytes = std::fs::read(&index_path).expect("read index");
    std::fs::remove_file(&index_path).expect("remove index");
    let error = build_plan(&env, &instance, &java)
        .await
        .expect_err("missing asset index must fail");
    assert!(
        matches!(error, LaunchError::MissingFile { .. }),
        "unexpected error: {error:?}"
    );
    std::fs::write(&index_path, index_bytes).expect("restore index");

    // category roots are the documented default layout
    assert_eq!(
        env.category_root(StorageCategory::Libraries),
        data.join("storage/libraries")
    );
}
