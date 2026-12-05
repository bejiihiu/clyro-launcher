//! Scenario 4: real release A -> release B update with a user-edited config and rollback.

#![forbid(unsafe_code)]

use launcher_core::InstanceState;
use launcher_e2e::env::E2eEnv;
use launcher_e2e::fixture::FixtureServer;
use launcher_e2e::fixtures::{publish_vanilla, sha256};
use launcher_e2e::packs::{
    commit_and_tag, direct_artifact, lock, manifest, open_git_remote, override_entry,
    stage_release, write_native_pack,
};
use launcher_utils::{ContentHash, HashAlgorithm, read_json};
use pack_core::OverrideSet;
use pack_format_api::ImportInput;
use pack_install::InstalledPackState;
use pack_sync::SyncActionKind;
use pack_workflow::{InstallTarget, RemoteSelector, RollbackOptions, UpdateCheckRequest};
use repository_git::RepositoryWriter;
use semver::Version;
use tempfile::TempDir;

const GAME: &str = "1.20.8";

#[tokio::test]
async fn update_keeps_the_user_config_and_rollback_restores_release_a() {
    let server = FixtureServer::start().await;
    let base = server.base_url();
    let _vanilla = publish_vanilla(&server, &base, GAME);
    let temp = TempDir::new().expect("temp dir");
    let env = E2eEnv::open(&temp.path().join("data"), &server).await;

    let mod_a_old = b"e2e mod a release 1".to_vec();
    let mod_a_new = b"e2e mod a release 2".to_vec();
    let mod_b = b"e2e mod b release 2".to_vec();
    let config_a = b"mode = \"pack\"\nvalue = 1\n".to_vec();
    let user_config = b"mode = \"user\"\nvalue = 1\n".to_vec();

    server.set_bytes("/packs/a-v1.jar", mod_a_old.clone());
    server.set_bytes("/packs/a-v2.jar", mod_a_new.clone());
    server.set_bytes("/packs/b.jar", mod_b.clone());

    let manifest_a = manifest("com.example.update", "1.0.0", GAME);
    let lock_a = lock(
        "com.example.update",
        "1.0.0",
        GAME,
        vec![direct_artifact(
            "a",
            "mods/a.jar",
            &format!("{base}/packs/a-v1.jar"),
            &mod_a_old,
        )],
        OverrideSet {
            common: vec![override_entry("config/settings.toml", &config_a)],
            ..Default::default()
        },
    );
    let pack_a = temp.path().join("pack-a");
    write_native_pack(
        &pack_a,
        &manifest_a,
        &lock_a,
        &[("config/settings.toml", config_a.as_slice())],
    );

    let instance = launcher_core::InstanceId::parse("updated").expect("instance id");
    let installed = env
        .import_workflow
        .install(
            &ImportInput::directory(pack_a),
            &InstallTarget::new(instance.clone()),
        )
        .await
        .expect("install release A");
    assert_eq!(installed.pack_version, "1.0.0");
    assert_eq!(env.state(&instance).await, InstanceState::Ready);

    let game = env.paths(&instance).game_dir_for("game").expect("game dir");
    assert_eq!(
        std::fs::read(game.join("mods/a.jar")).expect("a"),
        mod_a_old
    );
    assert_eq!(
        std::fs::read(game.join("config/settings.toml")).expect("config"),
        config_a
    );
    std::fs::write(game.join("config/settings.toml"), &user_config).expect("user edit");

    // Release B: `a` updated, `b` added, the config is unchanged by the pack.
    let manifest_b = manifest("com.example.update", "1.1.0", GAME);
    let lock_b = lock(
        "com.example.update",
        "1.1.0",
        GAME,
        vec![
            direct_artifact(
                "a",
                "mods/a.jar",
                &format!("{base}/packs/a-v2.jar"),
                &mod_a_new,
            ),
            direct_artifact("b", "mods/b.jar", &format!("{base}/packs/b.jar"), &mod_b),
        ],
        OverrideSet {
            common: vec![override_entry("config/settings.toml", &config_a)],
            ..Default::default()
        },
    );
    let work = temp.path().join("remote");
    let writer = RepositoryWriter::init(&work, "main").expect("init remote");
    stage_release(
        &writer,
        &manifest_b,
        &lock_b,
        &[("config/settings.toml", config_a.as_slice())],
    );
    commit_and_tag(&writer, "release 1.1.0", "v1.1.0");
    let remote = open_git_remote(&work, &temp.path().join("cache")).await;

    let review = env
        .update_workflow
        .check(&UpdateCheckRequest::new(
            instance.clone(),
            remote,
            RemoteSelector::Tag("v1.1.0".to_owned()),
        ))
        .await
        .expect("update review");

    assert_eq!(review.current_version, Version::new(1, 0, 0));
    assert_eq!(review.target_version, Version::new(1, 1, 0));
    assert!(review.conflicts.is_empty(), "no decision should be needed");
    assert_eq!(review.diff.artifacts.added.len(), 1);
    assert_eq!(review.diff.artifacts.updated.len(), 1);
    assert_eq!(review.diff.artifacts.removed.len(), 0);
    assert!(review.download_bytes > 0);

    let a_action = review.sync_plan.action("mods/a.jar").expect("a action");
    assert_eq!(a_action.kind, SyncActionKind::Replace);
    let b_action = review.sync_plan.action("mods/b.jar").expect("b action");
    assert_eq!(b_action.kind, SyncActionKind::Download);
    let config_action = review
        .sync_plan
        .action("config/settings.toml")
        .expect("config action");
    assert_eq!(
        config_action.kind,
        SyncActionKind::Keep,
        "a local edit with no remote change is kept"
    );

    let applied = env
        .update_workflow
        .apply(review.into_plan())
        .await
        .expect("apply update");
    assert_eq!(applied.from_version, Version::new(1, 0, 0));
    assert_eq!(applied.to_version, Version::new(1, 1, 0));
    assert_eq!(
        std::fs::read(game.join("mods/a.jar")).expect("a"),
        mod_a_new
    );
    assert_eq!(std::fs::read(game.join("mods/b.jar")).expect("b"), mod_b);
    assert_eq!(
        std::fs::read(game.join("config/settings.toml")).expect("config"),
        user_config,
        "the user's config edit must survive the update"
    );

    let state_path = pack_workflow::installed_state_path(env.paths(&instance).root());
    let after_update: InstalledPackState = read_json(&state_path).expect("installed state");
    assert_eq!(after_update.pack_version, "1.1.0");
    assert_eq!(after_update.lock.pack.version.to_string(), "1.1.0");
    let install_row = env
        .db
        .pack_installs()
        .get_by_instance(instance.as_str())
        .await
        .expect("query install")
        .expect("install row");
    assert_eq!(install_row.pack_id, "com.example.update");
    assert_eq!(
        install_row.lock_digest.as_deref(),
        Some(after_update.lock_digest.as_str())
    );
    assert_eq!(
        install_row.mode,
        launcher_db::PackInstallMode::Snapshot,
        "an explicit update keeps the install mode"
    );
    assert_eq!(install_row.state, launcher_db::PackInstallState::Ready);

    let history_path =
        pack_workflow::pack_state_dir(env.paths(&instance).root()).join("history.json");
    let history: serde_json::Value = read_json(&history_path).expect("history");
    assert_eq!(
        history["entries"].as_array().map(Vec::len),
        Some(1),
        "release A is saved for rollback"
    );

    let b_requests_before = server.count("/packs/b.jar");

    let rolled_back = env
        .update_workflow
        .rollback(&instance, RollbackOptions::default())
        .await
        .expect("rollback");
    assert_eq!(rolled_back.to_version, Version::new(1, 0, 0));
    assert_eq!(
        std::fs::read(game.join("mods/a.jar")).expect("a"),
        mod_a_old
    );
    assert!(
        !game.join("mods/b.jar").exists(),
        "rollback removes the artifact added by B"
    );
    assert_eq!(
        std::fs::read(game.join("config/settings.toml")).expect("config"),
        user_config,
        "rollback is another three-way sync, not a wipe"
    );
    assert_eq!(
        server.count("/packs/b.jar"),
        b_requests_before,
        "b is not fetched again"
    );

    let after_rollback: InstalledPackState = read_json(&state_path).expect("installed state");
    assert_eq!(after_rollback.pack_version, "1.0.0");
    let history: serde_json::Value = read_json(&history_path).expect("history");
    assert_eq!(
        history["entries"].as_array().map(Vec::len),
        Some(0),
        "rollback consumes the history entry"
    );
    assert_eq!(env.state(&instance).await, InstanceState::Ready);
}

#[tokio::test]
async fn text_merge_survives_update_and_rollback_without_missing_content() {
    let server = FixtureServer::start().await;
    let base = server.base_url();
    let _vanilla = publish_vanilla(&server, &base, GAME);
    let temp = TempDir::new().expect("temp dir");
    let env = E2eEnv::open(&temp.path().join("data"), &server).await;

    let mod_a_old = b"e2e merge mod release 1".to_vec();
    let mod_a_new = b"e2e merge mod release 2".to_vec();
    let config_a = b"mode = \"pack\"\ncomment = \"keep\"\nvalue = 1\n".to_vec();
    let config_b = b"mode = \"pack\"\ncomment = \"keep\"\nvalue = 2\n".to_vec();
    let user_config = b"mode = \"user\"\ncomment = \"keep\"\nvalue = 1\n".to_vec();
    let merged_b = b"mode = \"user\"\ncomment = \"keep\"\nvalue = 2\n".to_vec();
    let merged_back = user_config.clone();

    server.set_bytes("/packs/merge-a-v1.jar", mod_a_old.clone());
    server.set_bytes("/packs/merge-a-v2.jar", mod_a_new.clone());

    // release A is a native pack; its override bytes get cached by the import
    let manifest_a = manifest("com.example.merge", "1.0.0", GAME);
    let lock_a = lock(
        "com.example.merge",
        "1.0.0",
        GAME,
        vec![direct_artifact(
            "a",
            "mods/a.jar",
            &format!("{base}/packs/merge-a-v1.jar"),
            &mod_a_old,
        )],
        OverrideSet {
            common: vec![override_entry("config/settings.toml", &config_a)],
            ..Default::default()
        },
    );
    let pack_a = temp.path().join("pack-a");
    write_native_pack(
        &pack_a,
        &manifest_a,
        &lock_a,
        &[("config/settings.toml", config_a.as_slice())],
    );

    let instance = launcher_core::InstanceId::parse("merged").expect("instance id");
    env.import_workflow
        .install(
            &ImportInput::directory(pack_a),
            &InstallTarget::new(instance.clone()),
        )
        .await
        .expect("install release A");
    let game = env.paths(&instance).game_dir_for("game").expect("game dir");
    assert_eq!(
        std::fs::read(game.join("config/settings.toml")).expect("config"),
        config_a
    );
    std::fs::write(game.join("config/settings.toml"), &user_config).expect("user edit");

    // release B changes the value line; the user changed the mode line, so the
    // three-way merge is clean
    let manifest_b = manifest("com.example.merge", "1.1.0", GAME);
    let lock_b = lock(
        "com.example.merge",
        "1.1.0",
        GAME,
        vec![direct_artifact(
            "a",
            "mods/a.jar",
            &format!("{base}/packs/merge-a-v2.jar"),
            &mod_a_new,
        )],
        OverrideSet {
            common: vec![override_entry("config/settings.toml", &config_b)],
            ..Default::default()
        },
    );
    let work = temp.path().join("remote-merge");
    let writer = RepositoryWriter::init(&work, "main").expect("init remote");
    stage_release(
        &writer,
        &manifest_b,
        &lock_b,
        &[("config/settings.toml", config_b.as_slice())],
    );
    commit_and_tag(&writer, "release 1.1.0", "v1.1.0");
    let remote = open_git_remote(&work, &temp.path().join("cache")).await;

    let review = env
        .update_workflow
        .check(&UpdateCheckRequest::new(
            instance.clone(),
            remote,
            RemoteSelector::Tag("v1.1.0".to_owned()),
        ))
        .await
        .expect("update review");
    assert!(review.conflicts.is_empty(), "the config merge is clean");
    assert_eq!(
        review.pending_merges,
        vec!["config/settings.toml".to_owned()],
        "the config is planned as a text merge"
    );
    assert_eq!(
        review
            .sync_plan
            .action("config/settings.toml")
            .expect("config action")
            .kind,
        SyncActionKind::Merge
    );

    let applied = env
        .update_workflow
        .apply(review.into_plan())
        .await
        .expect("apply update");
    assert_eq!(applied.to_version, Version::new(1, 1, 0));
    assert_eq!(
        std::fs::read(game.join("config/settings.toml")).expect("config"),
        merged_b,
        "the update merges both sides"
    );
    assert_eq!(
        std::fs::read(game.join("mods/a.jar")).expect("a"),
        mod_a_new
    );

    // release B's override side must now be in the CAS; that copy is the base a
    // rollback merges against
    let b_hash = ContentHash::new(HashAlgorithm::Sha256, sha256(&config_b)).expect("hash");
    assert!(
        env.storage.cas().contains(&b_hash).await.expect("contains"),
        "apply caches the newer release's merge side"
    );

    // no remote is attached: both merge sides have to come from the CAS, and a
    // miss would surface as MissingContent instead of reverting
    let rolled_back = env
        .update_workflow
        .rollback(&instance, RollbackOptions::default())
        .await
        .expect("rollback after a text merge");
    assert_eq!(rolled_back.to_version, Version::new(1, 0, 0));
    assert_eq!(
        std::fs::read(game.join("config/settings.toml")).expect("config"),
        merged_back,
        "rollback merges the user's mode choice back onto release A"
    );
    assert_eq!(
        std::fs::read(game.join("mods/a.jar")).expect("a"),
        mod_a_old
    );

    let state_path = pack_workflow::installed_state_path(env.paths(&instance).root());
    let after: InstalledPackState = read_json(&state_path).expect("installed state");
    assert_eq!(after.pack_version, "1.0.0");
    assert_eq!(
        after.lock_digest,
        pack_lock::digest::compute(&after.lock)
            .expect("digest")
            .to_string(),
        "the stored digest matches the restored lock"
    );
    let base_manifest: serde_json::Value = read_json(
        pack_workflow::pack_state_dir(env.paths(&instance).root()).join("base-manifest.json"),
    )
    .expect("base manifest");
    assert_eq!(base_manifest["packVersion"], "1.0.0");
    assert_eq!(base_manifest["lockDigest"], after.lock_digest);
    let history: serde_json::Value =
        read_json(pack_workflow::pack_state_dir(env.paths(&instance).root()).join("history.json"))
            .expect("history");
    assert_eq!(
        history["entries"].as_array().map(Vec::len),
        Some(0),
        "the rollback consumes the history entry"
    );

    let install_row = env
        .db
        .pack_installs()
        .get_by_instance(instance.as_str())
        .await
        .expect("query install")
        .expect("install row");
    assert_eq!(
        install_row.lock_digest.as_deref(),
        Some(after.lock_digest.as_str())
    );
    assert_eq!(install_row.state, launcher_db::PackInstallState::Ready);
    assert_eq!(env.state(&instance).await, InstanceState::Ready);
}
