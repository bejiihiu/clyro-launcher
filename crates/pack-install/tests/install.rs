//! Integration tests for the pack install pipeline.
//!
//! Every test uses a temp database/storage tree, a loopback HTTP origin and the
//! provider/base-install seams. No live network.

mod support;

use launcher_core::InstanceId;
use launcher_db::PackInstallState;
use pack_core::{
    ArtifactHashes, ArtifactSource, FilePolicy, LockStage, OverrideEntry, OverrideSet,
};
use pack_install::{
    InstalledPackState, OverrideRoots, PackInstallError, PackInstallOptions, PackSources,
};
use support::*;

fn instance_id(value: &str) -> InstanceId {
    InstanceId::parse(value).expect("instance id")
}

fn sha256_of(bytes: &[u8]) -> String {
    sha256(bytes)
}

#[tokio::test]
async fn draft_lock_downloads_computes_sha256_and_finalizes() {
    let env = TestEnv::new().await;
    let id = instance_id("draft");
    env.create_instance(&id, "1.21.1").await;
    let bytes = b"draft mod bytes".to_vec();
    env.server.put("/draft.jar", bytes.clone());

    let source = ArtifactSource::Modrinth {
        project_id: "p".into(),
        version_id: "v".into(),
        file_id: "f".into(),
    };
    let artifact = draft_artifact("draft-mod", "mods/draft.jar", source, &bytes);
    let lock = lock(
        "com.example.pack",
        "1.0.0",
        "1.21.1",
        vec![artifact],
        OverrideSet::default(),
        LockStage::Draft,
    );
    let file = provider_file(
        "modrinth",
        "draft.jar",
        env.server.url("/draft.jar"),
        &bytes,
        false,
        true,
    );
    env.set_provider_file("f", file);

    let request = request(
        &id,
        manifest("com.example.pack", "1.0.0", "1.21.1"),
        lock,
        PackSources::none(),
        PackInstallOptions::client(),
    );

    let plan = env.installers.plan(&request).await.expect("plan");
    assert_eq!(plan.stage, LockStage::Draft);
    assert!(
        plan.steps
            .iter()
            .any(|step| matches!(step, pack_install::PackInstallStep::FinalizeLock { .. }))
    );

    let outcome = env.installers.install(request).await.expect("install");
    assert_eq!(env.server.requests(), 1);
    let game = env.manager.paths(&id).expect("paths").game_dir();
    assert_eq!(
        std::fs::read(game.join("mods/draft.jar")).expect("file"),
        bytes
    );

    let state_path = env
        .manager
        .paths(&id)
        .expect("paths")
        .state_dir()
        .join("pack/installed-pack.json");
    let state: InstalledPackState =
        serde_json::from_str(&std::fs::read_to_string(state_path).expect("read")).expect("json");
    assert_eq!(state.stage, LockStage::Final);
    assert_eq!(
        state.lock.artifacts[0].hashes.sha256.as_deref(),
        Some(sha256_of(&bytes).as_str())
    );
    assert_eq!(state.lock.artifacts[0].size, bytes.len() as u64);
    assert!(outcome.lock_digest.starts_with("sha256:"));

    let record = env
        .db
        .pack_installs()
        .get_by_instance(id.as_str())
        .await
        .expect("db")
        .expect("record");
    assert_eq!(record.state, PackInstallState::Ready);
    assert_eq!(
        record.lock_digest.as_deref(),
        Some(outcome.lock_digest.as_str())
    );
}

#[tokio::test]
async fn final_lock_with_existing_cas_does_not_download() {
    let env = TestEnv::new().await;
    let id = instance_id("final-cas");
    env.create_instance(&id, "1.21.1").await;
    let bytes = b"already in cas".to_vec();
    let sha256 = env.put_cas(&bytes).await;
    let url = env.server.url("/cached.jar");
    let source = ArtifactSource::Direct { url: url.clone() };
    let artifact = final_artifact("cached", "mods/cached.jar", source, &bytes);
    let lock = lock(
        "com.example.pack",
        "1.0.0",
        "1.21.1",
        vec![artifact],
        OverrideSet::default(),
        LockStage::Final,
    );
    env.set_provider_file(
        &url,
        provider_file("direct-http", "cached.jar", url.clone(), &bytes, true, true),
    );

    let request = request(
        &id,
        manifest("com.example.pack", "1.0.0", "1.21.1"),
        lock,
        PackSources::none(),
        PackInstallOptions::client(),
    );
    env.installers.install(request).await.expect("install");
    assert_eq!(env.server.requests(), 0);
    let game = env.manager.paths(&id).expect("paths").game_dir();
    assert_eq!(
        std::fs::read(game.join("mods/cached.jar")).expect("file"),
        bytes
    );
    assert_eq!(sha256_of(&bytes), sha256);
}

#[tokio::test]
async fn optional_content_is_excluded_by_default_and_included_when_asked() {
    let env = TestEnv::new().await;
    let id = instance_id("optional");
    env.create_instance(&id, "1.21.1").await;
    let required = b"required".to_vec();
    let optional = b"optional".to_vec();
    let required_url = env.server.url("/required.jar");
    let optional_url = env.server.url("/optional.jar");
    env.server.put("/required.jar", required.clone());
    env.server.put("/optional.jar", optional.clone());

    let mut required_artifact = final_artifact(
        "required",
        "mods/required.jar",
        ArtifactSource::Direct {
            url: required_url.clone(),
        },
        &required,
    );
    required_artifact.required = true;
    let mut optional_artifact = final_artifact(
        "optional",
        "mods/optional.jar",
        ArtifactSource::Direct {
            url: optional_url.clone(),
        },
        &optional,
    );
    optional_artifact.required = false;
    optional_artifact.side = pack_core::Side::Optional(pack_core::EnvironmentMatrix::both());

    let lock = lock(
        "com.example.pack",
        "1.0.0",
        "1.21.1",
        vec![required_artifact, optional_artifact],
        OverrideSet::default(),
        LockStage::Final,
    );
    env.set_provider_file(
        &required_url,
        provider_file(
            "direct-http",
            "required.jar",
            required_url.clone(),
            &required,
            true,
            true,
        ),
    );
    env.set_provider_file(
        &optional_url,
        provider_file(
            "direct-http",
            "optional.jar",
            optional_url.clone(),
            &optional,
            true,
            true,
        ),
    );

    let first_request = request(
        &id,
        manifest("com.example.pack", "1.0.0", "1.21.1"),
        lock.clone(),
        PackSources::none(),
        PackInstallOptions::client(),
    );
    let plan = env.installers.plan(&first_request).await.expect("plan");
    let optional_plan = plan.artifact("optional").expect("optional");
    assert!(!optional_plan.included);
    assert_eq!(
        optional_plan.skip_reason,
        Some(pack_install::PackSkipReason::OptionalExcluded)
    );

    env.installers
        .install(first_request)
        .await
        .expect("install");
    let game = env.manager.paths(&id).expect("paths").game_dir();
    assert!(game.join("mods/required.jar").exists());
    assert!(!game.join("mods/optional.jar").exists());
    assert_eq!(env.server.requests(), 1);

    let second_request = request(
        &id,
        manifest("com.example.pack", "1.0.0", "1.21.1"),
        lock,
        PackSources::none(),
        PackInstallOptions::client().with_optional(true),
    );
    env.installers
        .install(second_request)
        .await
        .expect("install optional");
    assert!(game.join("mods/optional.jar").exists());
    assert_eq!(env.server.requests(), 2);
}

#[tokio::test]
async fn overrides_layer_common_then_side_and_protect_user_data() {
    let env = TestEnv::new().await;
    let id = instance_id("overrides");
    env.create_instance(&id, "1.21.1").await;
    let mod_bytes = b"mod".to_vec();
    let url = env.server.url("/mod.jar");
    env.server.put("/mod.jar", mod_bytes.clone());
    let artifact = final_artifact(
        "mod",
        "mods/mod.jar",
        ArtifactSource::Direct { url: url.clone() },
        &mod_bytes,
    );
    env.set_provider_file(
        &url,
        provider_file(
            "direct-http",
            "mod.jar",
            url.clone(),
            &mod_bytes,
            true,
            true,
        ),
    );

    let common = env.temp.path().join("overrides/common");
    let client = env.temp.path().join("overrides/client");
    let server = env.temp.path().join("overrides/server");
    for directory in [&common, &client, &server] {
        std::fs::create_dir_all(directory).expect("dirs");
    }
    let write = |root: &std::path::Path, path: &str, bytes: &[u8]| {
        let target = root.join(path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).expect("parent");
        }
        std::fs::write(&target, bytes).expect("write");
        OverrideEntry {
            path: path.to_owned(),
            size: bytes.len() as u64,
            hashes: ArtifactHashes::from_sha256(sha256_of(bytes)),
        }
    };
    let _common_a = write(&common, "config/a.json", b"common-a");
    let common_b = write(&common, "config/b.json", b"common-b");
    let options = write(&common, "options.txt", b"keep-me");
    let world = write(&common, "saves/world/level.dat", b"world");
    let client_a = write(&client, "config/a.json", b"client-a");
    let server_props = write(&server, "server.properties", b"server");
    let overrides = OverrideSet {
        common: vec![common_b, options, world],
        client: vec![client_a],
        server: vec![server_props],
    };

    let lock = lock(
        "com.example.pack",
        "1.0.0",
        "1.21.1",
        vec![artifact],
        overrides,
        LockStage::Final,
    );
    let sources = PackSources {
        overrides: OverrideRoots {
            common: Some(common),
            client: Some(client),
            server: Some(server),
        },
        embedded_root: None,
    };
    let request = request(
        &id,
        manifest("com.example.pack", "1.0.0", "1.21.1"),
        lock,
        sources,
        PackInstallOptions::client(),
    );
    let plan = env.installers.plan(&request).await.expect("plan");
    let protected = plan
        .overrides
        .iter()
        .find(|entry| entry.path == "options.txt")
        .expect("options");
    assert!(!protected.included);
    assert_eq!(protected.policy, FilePolicy::Preserve);

    env.installers.install(request).await.expect("install");
    let game = env.manager.paths(&id).expect("paths").game_dir();
    assert_eq!(
        std::fs::read(game.join("config/a.json")).expect("a"),
        b"client-a"
    );
    assert_eq!(
        std::fs::read(game.join("config/b.json")).expect("b"),
        b"common-b"
    );
    assert_ne!(
        std::fs::read(game.join("options.txt")).expect("options"),
        b"keep-me".to_vec()
    );
    assert!(!game.join("saves/world/level.dat").exists());
    assert!(!game.join("server.properties").exists());
}

#[tokio::test]
async fn distribution_denied_fails_before_any_download() {
    let env = TestEnv::new().await;
    let id = instance_id("denied");
    env.create_instance(&id, "1.21.1").await;
    let bytes = b"denied".to_vec();
    let url = env.server.url("/denied.jar");
    env.server.put("/denied.jar", bytes.clone());
    let artifact = final_artifact(
        "denied",
        "mods/denied.jar",
        ArtifactSource::Direct { url: url.clone() },
        &bytes,
    );
    let lock = lock(
        "com.example.pack",
        "1.0.0",
        "1.21.1",
        vec![artifact],
        OverrideSet::default(),
        LockStage::Final,
    );
    env.set_provider_file(
        &url,
        provider_file(
            "direct-http",
            "denied.jar",
            url.clone(),
            &bytes,
            true,
            false,
        ),
    );
    let request = request(
        &id,
        manifest("com.example.pack", "1.0.0", "1.21.1"),
        lock,
        PackSources::none(),
        PackInstallOptions::client(),
    );
    let error = env.installers.install(request).await.expect_err("denied");
    assert!(matches!(error, PackInstallError::DistributionDenied { .. }));
    assert_eq!(env.server.requests(), 0);
    let game = env.manager.paths(&id).expect("paths").game_dir();
    assert!(!game.join("mods/denied.jar").exists());
    assert!(
        env.db
            .pack_installs()
            .get_by_instance(id.as_str())
            .await
            .expect("db")
            .is_none()
    );
}

#[tokio::test]
async fn cancellation_leaves_no_files_and_no_installed_record() {
    let env = TestEnv::new().await;
    let id = instance_id("cancelled");
    env.create_instance(&id, "1.21.1").await;
    let bytes = b"cancel me".to_vec();
    let url = env.server.url("/cancel.jar");
    env.server.put("/cancel.jar", bytes.clone());
    let artifact = final_artifact(
        "cancel",
        "mods/cancel.jar",
        ArtifactSource::Direct { url: url.clone() },
        &bytes,
    );
    let lock = lock(
        "com.example.pack",
        "1.0.0",
        "1.21.1",
        vec![artifact],
        OverrideSet::default(),
        LockStage::Final,
    );
    env.set_provider_file(
        &url,
        provider_file("direct-http", "cancel.jar", url.clone(), &bytes, true, true),
    );
    let request = request(
        &id,
        manifest("com.example.pack", "1.0.0", "1.21.1"),
        lock,
        PackSources::none(),
        PackInstallOptions::client(),
    );
    let token = launcher_install::CancelToken::new();
    token.cancel();
    let error = env
        .installers
        .install_cancellable(request, token)
        .await
        .expect_err("cancelled");
    assert!(matches!(error, PackInstallError::Cancelled));
    assert_eq!(env.server.requests(), 0);
    let game = env.manager.paths(&id).expect("paths").game_dir();
    assert!(!game.join("mods/cancel.jar").exists());
    assert!(
        env.db
            .pack_installs()
            .get_by_instance(id.as_str())
            .await
            .expect("db")
            .is_none()
    );
}

#[tokio::test]
async fn repair_skips_valid_files_and_restores_missing_ones_from_cas() {
    let env = TestEnv::new().await;
    let id = instance_id("repair");
    env.create_instance(&id, "1.21.1").await;
    let bytes = b"repair bytes".to_vec();
    let url = env.server.url("/repair.jar");
    env.server.put("/repair.jar", bytes.clone());
    let artifact = final_artifact(
        "repair",
        "mods/repair.jar",
        ArtifactSource::Direct { url: url.clone() },
        &bytes,
    );
    let lock = lock(
        "com.example.pack",
        "1.0.0",
        "1.21.1",
        vec![artifact],
        OverrideSet::default(),
        LockStage::Final,
    );
    env.set_provider_file(
        &url,
        provider_file("direct-http", "repair.jar", url.clone(), &bytes, true, true),
    );
    let request = request(
        &id,
        manifest("com.example.pack", "1.0.0", "1.21.1"),
        lock,
        PackSources::none(),
        PackInstallOptions::client(),
    );
    env.installers
        .install(request.clone())
        .await
        .expect("install");
    assert_eq!(env.server.requests(), 1);
    let game = env.manager.paths(&id).expect("paths").game_dir();
    assert_eq!(
        std::fs::read(game.join("mods/repair.jar")).expect("file"),
        bytes
    );

    let outcome = env
        .installers
        .repair(request.clone())
        .await
        .expect("repair");
    assert!(outcome.repaired);
    assert_eq!(env.server.requests(), 1);

    std::fs::remove_file(game.join("mods/repair.jar")).expect("remove");
    env.installers
        .repair(request)
        .await
        .expect("repair missing");
    assert_eq!(env.server.requests(), 1);
    assert_eq!(
        std::fs::read(game.join("mods/repair.jar")).expect("file"),
        bytes
    );
}

#[tokio::test]
async fn plan_is_deterministic_for_the_same_inputs() {
    let env = TestEnv::new().await;
    let id = instance_id("deterministic");
    env.create_instance(&id, "1.21.1").await;
    let bytes = b"plan".to_vec();
    let url = env.server.url("/plan.jar");
    env.server.put("/plan.jar", bytes.clone());
    let artifact = final_artifact(
        "plan",
        "mods/plan.jar",
        ArtifactSource::Direct { url: url.clone() },
        &bytes,
    );
    let lock = lock(
        "com.example.pack",
        "1.0.0",
        "1.21.1",
        vec![artifact],
        OverrideSet::default(),
        LockStage::Final,
    );
    env.set_provider_file(
        &url,
        provider_file("direct-http", "plan.jar", url.clone(), &bytes, true, true),
    );
    let request = request(
        &id,
        manifest("com.example.pack", "1.0.0", "1.21.1"),
        lock,
        PackSources::none(),
        PackInstallOptions::client(),
    );
    let first = env.installers.plan(&request).await.expect("plan");
    let second = env.installers.plan(&request).await.expect("plan");
    assert_eq!(first, second);
    assert_eq!(env.base.calls(), 0);
}
