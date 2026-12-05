//! End-to-end workflow tests: detection, review, install, update, rollback and
//! channel resolution. Everything runs against local files and a loopback HTTP
//! origin; no test touches the public network.

mod support;

use std::path::Path;
use std::sync::Arc;

use launcher_core::{InstanceId, PackLink, PackMode};
use launcher_install::CancelToken;
use launcher_utils::{ContentHash, HashAlgorithm};
use pack_core::{FilePolicy, PackLock, ReleaseChannel};
use pack_format_api::{FormatKind, ImportInput};
use pack_install::{
    BaseFile, InstalledArtifact, InstalledOverride, InstalledPackState, OverrideScope,
    PackBaseManifest,
};
use pack_sync::{
    MergeStrategy, OverrideScope as SyncOverrideScope, StrategyRule, SyncActionKind, SyncPolicy,
};
use pack_workflow::{
    ImportWorkflow, InstallTarget, PackRemote, RollbackOptions, UpdateCheckRequest, UpdateWorkflow,
    WorkflowError,
    registry::ImporterRegistry,
    remote::{GitPackRemote, RemoteSelector},
};
use semver::Version;
use support::{
    FakeRemote, TestEnv, direct_artifact, embedded_artifact, lock, manifest, override_entry,
    sha256, write_native_pack, zip_bytes,
};
use tempfile::TempDir;

fn instance(id: &str) -> InstanceId {
    InstanceId::parse(id).expect("instance id")
}

fn mrpack_index() -> Vec<u8> {
    let bytes = b"mod-bytes";
    serde_json::json!({
        "formatVersion": 1,
        "game": "minecraft",
        "versionId": "1.0.0",
        "name": "Review Pack",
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

fn curseforge_manifest() -> Vec<u8> {
    serde_json::json!({
        "minecraft": { "version": "1.21.1", "modLoaders": [] },
        "manifestType": "minecraftModpack",
        "manifestVersion": 1,
        "name": "Curse Pack",
        "version": "1.0.0",
        "author": "Tester",
        "files": [{ "projectID": 123, "fileID": 456, "required": true }],
        "overrides": "overrides"
    })
    .to_string()
    .into_bytes()
}

fn prism_entries() -> Vec<(String, Vec<u8>)> {
    vec![
        (
            "instance.cfg".to_owned(),
            b"InstanceType=OneSix\nname=Prism Pack\n".to_vec(),
        ),
        (
            "mmc-pack.json".to_owned(),
            br#"{"formatVersion":1,"components":[{"uid":"net.minecraft","version":"1.21.1","important":true}]}"#
                .to_vec(),
        ),
        ("minecraft/mods/example.jar".to_owned(), b"jar".to_vec()),
    ]
}

fn packwiz_dir(root: &Path) {
    let config = "{\n  \"fov\": 90\n}\n";
    std::fs::create_dir_all(root.join("config")).expect("config");
    std::fs::write(root.join("config/example.json"), config).expect("config file");
    let index = format!(
        "hash-format = \"sha256\"\n\n[[files]]\nfile = \"config/example.json\"\nhash = \"{}\"\n",
        sha256(config.as_bytes())
    );
    std::fs::write(root.join("index.toml"), &index).expect("index");
    let pack = format!(
        "name = \"Packwiz Pack\"\nversion = \"1.0.0\"\npack-format = \"packwiz:1.1.0\"\n\n[index]\nfile = \"index.toml\"\nhash-format = \"sha256\"\nhash = \"{}\"\n\n[versions]\nminecraft = \"1.21.1\"\n",
        sha256(index.as_bytes())
    );
    std::fs::write(root.join("pack.toml"), pack).expect("pack");
}

#[tokio::test]
async fn detects_every_supported_format_and_rejects_an_ambiguous_archive() {
    let temp = TempDir::new().expect("temp");
    let registry = ImporterRegistry::new();

    let native_dir = temp.path().join("native");
    let native_manifest = manifest("com.example.native", "1.0.0", "1.21.1");
    let native_lock = lock(
        "com.example.native",
        "1.0.0",
        "1.21.1",
        Vec::new(),
        Default::default(),
    );
    write_native_pack(&native_dir, &native_manifest, &native_lock);

    let mrpack_input = ImportInput::bytes(
        "pack.mrpack",
        zip_bytes(&[("modrinth.index.json", &mrpack_index())]),
    );
    let curseforge_input = ImportInput::bytes(
        "pack.zip",
        zip_bytes(&[("manifest.json", &curseforge_manifest())]),
    );
    let prism_input = ImportInput::bytes(
        "prism.zip",
        zip_bytes(
            &prism_entries()
                .iter()
                .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
                .collect::<Vec<_>>(),
        ),
    );
    let packwiz = temp.path().join("packwiz");
    packwiz_dir(&packwiz);

    for (input, expected) in [
        (
            ImportInput::directory(native_dir.clone()),
            FormatKind::Native,
        ),
        (mrpack_input, FormatKind::Modrinth),
        (curseforge_input, FormatKind::CurseForge),
        (prism_input, FormatKind::Prism),
        (ImportInput::directory(packwiz.clone()), FormatKind::Packwiz),
    ] {
        let results = registry.detect(&input).await;
        let winner = results
            .iter()
            .find(|result| result.format == expected)
            .unwrap_or_else(|| panic!("missing {expected} probe"));
        assert!(
            winner.is_confident(),
            "{expected} probe was not confident: {winner:?}"
        );
    }

    let ambiguous = zip_bytes(&[
        ("modrinth.index.json", &mrpack_index()),
        ("manifest.json", &curseforge_manifest()),
    ]);
    let error = registry
        .import_best(&ImportInput::bytes("ambiguous.zip", ambiguous))
        .await
        .expect_err("two formats must be ambiguous");
    match error {
        WorkflowError::AmbiguousFormat { candidates } => {
            assert!(candidates.contains(&"modrinth".to_owned()));
            assert!(candidates.contains(&"curseforge".to_owned()));
        }
        other => panic!("expected ambiguity, got {other:?}"),
    }
}

#[tokio::test]
async fn reviews_mrpack_curseforge_and_packwiz_without_installing() {
    let env = TestEnv::new().await;
    let workflow = ImportWorkflow::new(
        ImporterRegistry::new(),
        env.installer.clone(),
        env.manager.clone(),
        env.storage.clone(),
        env.staging_root(),
    );
    let id = instance("review");

    let mrpack = workflow
        .review(
            &ImportInput::bytes(
                "pack.mrpack",
                zip_bytes(&[("modrinth.index.json", &mrpack_index())]),
            ),
            &Default::default(),
        )
        .await
        .expect("review mrpack");
    assert_eq!(mrpack.format, FormatKind::Modrinth);
    assert!(mrpack.loss.draft_lock);
    assert_eq!(mrpack.download_bytes, 9);
    assert!(mrpack.unresolved_providers.is_empty());
    assert_eq!(mrpack.trust.format, FormatKind::Modrinth);

    let curseforge = workflow
        .review(
            &ImportInput::bytes(
                "pack.zip",
                zip_bytes(&[("manifest.json", &curseforge_manifest())]),
            ),
            &Default::default(),
        )
        .await
        .expect("review curseforge");
    assert_eq!(curseforge.format, FormatKind::CurseForge);
    assert!(curseforge.loss.draft_lock);
    assert_eq!(curseforge.unresolved_providers.len(), 1);
    assert_eq!(curseforge.unresolved_providers[0].provider, "curseforge");
    assert_eq!(curseforge.download_bytes, 0);

    let packwiz_path = env.temp.path().join("packwiz-review");
    packwiz_dir(&packwiz_path);
    let packwiz = workflow
        .review(&ImportInput::directory(packwiz_path), &Default::default())
        .await
        .expect("review packwiz");
    assert_eq!(packwiz.format, FormatKind::Packwiz);
    assert!(packwiz.loss.override_files >= 1);

    assert!(
        env.manager.get(&id).await.is_err(),
        "review must not install"
    );
}

#[tokio::test]
async fn installs_a_native_pack_through_a_fake_provider_and_local_http() {
    let env = TestEnv::new().await;
    let bytes = b"remote mod".to_vec();
    env.server.put("/mods/a.jar", bytes.clone());

    let id = instance("installed");
    let artifact = direct_artifact("a", "mods/a.jar", &env.server.url("/mods/a.jar"), &bytes);
    let url = env.server.url("/mods/a.jar");
    env.set_provider_file(
        &url,
        support::provider_file("direct-http", "a.jar", url.clone(), &bytes),
    );
    let manifest = manifest("com.example.install", "1.0.0", "1.21.1");
    let lock = lock(
        "com.example.install",
        "1.0.0",
        "1.21.1",
        vec![artifact],
        Default::default(),
    );
    let pack_dir = env.temp.path().join("native-install");
    write_native_pack(&pack_dir, &manifest, &lock);

    let workflow = ImportWorkflow::new(
        ImporterRegistry::new(),
        env.installer.clone(),
        env.manager.clone(),
        env.storage.clone(),
        env.staging_root(),
    );
    let outcome = workflow
        .install(
            &ImportInput::directory(pack_dir.clone()),
            &InstallTarget::new(id.clone()),
        )
        .await
        .expect("install");

    assert_eq!(outcome.pack_id, "com.example.install");
    assert_eq!(outcome.artifacts, 1);
    let game_file = env
        .manager
        .paths(&id)
        .expect("paths")
        .game_dir()
        .join("mods/a.jar");
    assert_eq!(std::fs::read(game_file).expect("installed file"), bytes);
    assert!(env.server.requests() >= 1);
    assert_eq!(env.base.calls(), 1);
    let manifest = env.manager.get(&id).await.expect("manifest");
    assert!(manifest.pack.is_some());
}

fn write_installed(dir: &Path, state: &InstalledPackState, base: &PackBaseManifest) {
    let state_dir = pack_workflow::pack_state_dir(dir);
    std::fs::create_dir_all(&state_dir).expect("state dir");
    launcher_utils::atomic_write_json(state_dir.join("installed-pack.json"), state)
        .expect("installed state");
    launcher_utils::atomic_write_json(state_dir.join("base-manifest.json"), base)
        .expect("base manifest");
}

fn installed_state(lock: &PackLock) -> (InstalledPackState, PackBaseManifest) {
    let digest = pack_lock::digest::compute(lock)
        .expect("digest")
        .to_string();
    let mut artifacts = Vec::new();
    let mut files = Vec::new();
    for artifact in &lock.artifacts {
        let sha256 = artifact.hashes.sha256.clone().expect("sha256");
        artifacts.push(InstalledArtifact {
            id: artifact.id.to_string(),
            target: artifact.target.clone(),
            size: artifact.size,
            sha256: sha256.clone(),
            side: artifact.side,
            optional: false,
        });
        files.push(BaseFile {
            path: artifact.target.clone(),
            size: artifact.size,
            sha256,
            policy: FilePolicy::default_for(&artifact.target),
            origin: "artifact".to_owned(),
        });
    }
    let mut overrides = Vec::new();
    for (scope, entries) in [
        (OverrideScope::Common, &lock.overrides.common),
        (OverrideScope::Client, &lock.overrides.client),
        (OverrideScope::Server, &lock.overrides.server),
    ] {
        for entry in entries {
            let sha256 = entry.hashes.sha256.clone().expect("sha256");
            let policy = FilePolicy::default_for(&entry.path);
            overrides.push(InstalledOverride {
                scope,
                path: entry.path.clone(),
                size: entry.size,
                sha256: sha256.clone(),
                policy,
            });
            files.push(BaseFile {
                path: entry.path.clone(),
                size: entry.size,
                sha256,
                policy,
                origin: "override".to_owned(),
            });
        }
    }
    files.sort_by(|left, right| left.path.cmp(&right.path));
    let state = InstalledPackState {
        schema_version: 1,
        pack_id: lock.pack.id.to_string(),
        pack_version: lock.pack.version.to_string(),
        release_id: None,
        lock_digest: digest.clone(),
        stage: pack_core::LockStage::Final,
        installed_at: 1,
        lock: lock.clone(),
        artifacts,
        overrides,
    };
    let base = PackBaseManifest {
        schema_version: 1,
        pack_id: lock.pack.id.to_string(),
        pack_version: lock.pack.version.to_string(),
        lock_digest: digest,
        files,
    };
    (state, base)
}

struct UpdateFixture {
    env: TestEnv,
    id: InstanceId,
    remote: Arc<FakeRemote>,
    old_remote: Arc<FakeRemote>,
    old_jar: Vec<u8>,
    new_jar: Vec<u8>,
    added_jar: Vec<u8>,
    old_config: Vec<u8>,
    new_config: Vec<u8>,
}

async fn update_fixture() -> UpdateFixture {
    let env = TestEnv::new().await;
    let id = instance("updated");
    env.create_instance(&id, "1.21.1").await;
    let paths = env.manager.paths(&id).expect("paths");
    let game = paths.game_dir();
    std::fs::create_dir_all(game.join("mods")).expect("mods");
    std::fs::create_dir_all(game.join("config")).expect("config");

    let old_jar = b"old-jar".to_vec();
    let new_jar = b"new-jar-v2".to_vec();
    let added_jar = b"added".to_vec();
    let old_config = b"value = 1\n".to_vec();
    let new_config = b"value = 2\n".to_vec();
    std::fs::write(game.join("mods/a.jar"), &old_jar).expect("old jar");
    std::fs::write(game.join("config/x.toml"), &old_config).expect("old config");

    let base_manifest = manifest("com.example.update", "1.0.0", "1.21.1");
    let base_lock = lock(
        "com.example.update",
        "1.0.0",
        "1.21.1",
        vec![embedded_artifact("a", "mods/a.jar", &old_jar)],
        pack_core::OverrideSet {
            common: vec![override_entry("config/x.toml", &old_config)],
            ..Default::default()
        },
    );
    let (state, base) = installed_state(&base_lock);
    write_installed(paths.root(), &state, &base);
    let old_release = pack_workflow::remote::ResolvedRemote::new(
        "b".repeat(40),
        None,
        Some("b".repeat(40)),
        base_manifest.clone(),
        base_lock.clone(),
    )
    .expect("old release");
    let old_remote = Arc::new(FakeRemote::new(old_release));
    old_remote.put_file(&format!("files/sha256/{}", sha256(&old_jar)), &old_jar);
    old_remote.put_override(SyncOverrideScope::Common, "config/x.toml", &old_config);
    env.manager
        .set_pack(
            &id,
            Some(PackLink {
                id: "com.example.update".to_owned(),
                release: Some("1.0.0".to_owned()),
                channel: Some("stable".to_owned()),
                mode: PackMode::Track,
            }),
        )
        .await
        .expect("link");

    let remote_manifest = manifest("com.example.update", "1.1.0", "1.21.1");
    let remote_lock = lock(
        "com.example.update",
        "1.1.0",
        "1.21.1",
        vec![
            embedded_artifact("a", "mods/a.jar", &new_jar),
            embedded_artifact("b", "mods/b.jar", &added_jar),
        ],
        pack_core::OverrideSet {
            common: vec![override_entry("config/x.toml", &new_config)],
            ..Default::default()
        },
    );
    let release = pack_workflow::remote::ResolvedRemote::new(
        "a".repeat(40),
        Some("v1.1.0".to_owned()),
        Some("a".repeat(40)),
        remote_manifest,
        remote_lock,
    )
    .expect("release");
    let remote = Arc::new(FakeRemote::new(release));
    remote.put_file(&format!("files/sha256/{}", sha256(&new_jar)), &new_jar);
    remote.put_file(&format!("files/sha256/{}", sha256(&added_jar)), &added_jar);
    remote.put_override(SyncOverrideScope::Common, "config/x.toml", &new_config);
    remote.put_file(&format!("files/sha256/{}", sha256(&old_jar)), &old_jar);
    remote.put_override(SyncOverrideScope::Common, "config/x.toml", &new_config);

    UpdateFixture {
        env,
        id,
        remote,
        old_remote,
        old_jar,
        new_jar,
        added_jar,
        old_config,
        new_config,
    }
}

#[tokio::test]
async fn reviews_and_applies_an_update_from_two_locks_with_local_files() {
    let fixture = update_fixture().await;
    let workflow = UpdateWorkflow::new(
        fixture.env.manager.clone(),
        fixture.env.downloads.clone(),
        fixture.env.providers.clone(),
        fixture.env.storage.clone(),
    );
    let request = UpdateCheckRequest::new(
        fixture.id.clone(),
        fixture.remote.clone(),
        RemoteSelector::Channel(ReleaseChannel::Stable),
    );
    let review = workflow.check(&request).await.expect("review");

    assert_eq!(review.current_version, Version::new(1, 0, 0));
    assert_eq!(review.target_version, Version::new(1, 1, 0));
    assert!(review.conflicts.is_empty());
    assert!(review.download_bytes > 0);
    assert_eq!(
        review
            .sync_plan
            .action("mods/a.jar")
            .expect("a action")
            .kind,
        SyncActionKind::Replace
    );
    assert_eq!(
        review
            .sync_plan
            .action("mods/b.jar")
            .expect("b action")
            .kind,
        SyncActionKind::Download
    );
    assert_eq!(
        review
            .sync_plan
            .action("config/x.toml")
            .expect("config action")
            .kind,
        SyncActionKind::Replace
    );

    let outcome = workflow.apply(review.into_plan()).await.expect("apply");
    assert_eq!(outcome.from_version, Version::new(1, 0, 0));
    assert_eq!(outcome.to_version, Version::new(1, 1, 0));
    let game = fixture
        .env
        .manager
        .paths(&fixture.id)
        .expect("paths")
        .game_dir();
    assert_eq!(
        std::fs::read(game.join("mods/a.jar")).expect("a"),
        fixture.new_jar
    );
    assert_eq!(
        std::fs::read(game.join("mods/b.jar")).expect("b"),
        fixture.added_jar
    );
    assert_eq!(
        std::fs::read(game.join("config/x.toml")).expect("config"),
        fixture.new_config
    );
    let state: InstalledPackState = launcher_utils::read_json(pack_workflow::installed_state_path(
        fixture
            .env
            .manager
            .paths(&fixture.id)
            .expect("paths")
            .root(),
    ))
    .expect("state");
    assert_eq!(state.pack_version, "1.1.0");
}

#[tokio::test]
async fn rollback_restores_the_previous_release() {
    let fixture = update_fixture().await;
    let workflow = UpdateWorkflow::new(
        fixture.env.manager.clone(),
        fixture.env.downloads.clone(),
        fixture.env.providers.clone(),
        fixture.env.storage.clone(),
    );
    let review = workflow
        .check(&UpdateCheckRequest::new(
            fixture.id.clone(),
            fixture.remote.clone(),
            RemoteSelector::Channel(ReleaseChannel::Stable),
        ))
        .await
        .expect("review");
    workflow.apply(review.into_plan()).await.expect("apply");

    let rollback_remote: Arc<dyn pack_workflow::PackRemote> = fixture.old_remote.clone();
    let outcome = workflow
        .rollback(
            &fixture.id,
            RollbackOptions {
                remote: Some(rollback_remote),
                ..RollbackOptions::default()
            },
        )
        .await
        .expect("rollback");

    assert_eq!(outcome.to_version, Version::new(1, 0, 0));
    let game = fixture
        .env
        .manager
        .paths(&fixture.id)
        .expect("paths")
        .game_dir();
    assert_eq!(
        std::fs::read(game.join("mods/a.jar")).expect("a"),
        fixture.old_jar
    );
    assert!(!game.join("mods/b.jar").exists());
    assert_eq!(
        std::fs::read(game.join("config/x.toml")).expect("config"),
        fixture.old_config
    );
    let state: InstalledPackState = launcher_utils::read_json(pack_workflow::installed_state_path(
        fixture
            .env
            .manager
            .paths(&fixture.id)
            .expect("paths")
            .root(),
    ))
    .expect("state");
    assert_eq!(state.pack_version, "1.0.0");
}

struct MergeFixture {
    env: TestEnv,
    id: InstanceId,
    remote: Arc<FakeRemote>,
    old_remote: Arc<FakeRemote>,
    old_jar: Vec<u8>,
    new_jar: Vec<u8>,
    added_jar: Vec<u8>,
    config_a: Vec<u8>,
    config_b: Vec<u8>,
    user_config: Vec<u8>,
}

/// Release A installed with the override bytes cached like a real import, plus a
/// release B whose config edit merges cleanly with a local user edit.
async fn merge_fixture() -> MergeFixture {
    let env = TestEnv::new().await;
    let id = instance("merged");
    env.create_instance(&id, "1.21.1").await;
    let paths = env.manager.paths(&id).expect("paths");
    let game = paths.game_dir();
    std::fs::create_dir_all(game.join("mods")).expect("mods");
    std::fs::create_dir_all(game.join("config")).expect("config");

    let old_jar = b"old-jar".to_vec();
    let new_jar = b"new-jar-v2".to_vec();
    let added_jar = b"added".to_vec();
    let config_a = b"mode = \"pack\"\ncomment = \"keep\"\nvalue = 1\n".to_vec();
    let config_b = b"mode = \"pack\"\ncomment = \"keep\"\nvalue = 2\n".to_vec();
    let user_config = b"mode = \"user\"\ncomment = \"keep\"\nvalue = 1\n".to_vec();

    std::fs::write(game.join("mods/a.jar"), &old_jar).expect("old jar");
    std::fs::write(game.join("config/x.toml"), &user_config).expect("user config");

    let manifest_a = manifest("com.example.merge", "1.0.0", "1.21.1");
    let base_lock = lock(
        "com.example.merge",
        "1.0.0",
        "1.21.1",
        vec![embedded_artifact("a", "mods/a.jar", &old_jar)],
        pack_core::OverrideSet {
            common: vec![override_entry("config/x.toml", &config_a)],
            ..Default::default()
        },
    );
    let (state, base) = installed_state(&base_lock);
    write_installed(paths.root(), &state, &base);

    // an install caches every artifact and override in the CAS; that cache is the
    // base side a later merge reads
    for (bytes, label) in [(&old_jar, "old jar"), (&config_a, "config a")] {
        let hash = ContentHash::new(HashAlgorithm::Sha256, sha256(bytes)).expect("hash");
        env.storage
            .cas()
            .put_reader(Some(&hash), bytes.as_slice())
            .await
            .expect(label);
    }
    env.manager
        .set_pack(
            &id,
            Some(PackLink {
                id: "com.example.merge".to_owned(),
                release: Some("1.0.0".to_owned()),
                channel: Some("stable".to_owned()),
                mode: PackMode::Track,
            }),
        )
        .await
        .expect("link");

    let old_release = pack_workflow::remote::ResolvedRemote::new(
        "b".repeat(40),
        None,
        Some("b".repeat(40)),
        manifest_a,
        base_lock.clone(),
    )
    .expect("old release");
    let old_remote = Arc::new(FakeRemote::new(old_release));
    old_remote.put_file(&format!("files/sha256/{}", sha256(&old_jar)), &old_jar);
    old_remote.put_override(SyncOverrideScope::Common, "config/x.toml", &config_a);

    let remote_manifest = manifest("com.example.merge", "1.1.0", "1.21.1");
    let remote_lock = lock(
        "com.example.merge",
        "1.1.0",
        "1.21.1",
        vec![
            embedded_artifact("a", "mods/a.jar", &new_jar),
            embedded_artifact("b", "mods/b.jar", &added_jar),
        ],
        pack_core::OverrideSet {
            common: vec![override_entry("config/x.toml", &config_b)],
            ..Default::default()
        },
    );
    let release = pack_workflow::remote::ResolvedRemote::new(
        "a".repeat(40),
        Some("v1.1.0".to_owned()),
        Some("a".repeat(40)),
        remote_manifest,
        remote_lock,
    )
    .expect("release");
    let remote = Arc::new(FakeRemote::new(release));
    remote.put_file(&format!("files/sha256/{}", sha256(&new_jar)), &new_jar);
    remote.put_file(&format!("files/sha256/{}", sha256(&added_jar)), &added_jar);
    remote.put_override(SyncOverrideScope::Common, "config/x.toml", &config_b);

    MergeFixture {
        env,
        id,
        remote,
        old_remote,
        old_jar,
        new_jar,
        added_jar,
        config_a,
        config_b,
        user_config,
    }
}

fn update_workflow(env: &TestEnv) -> UpdateWorkflow {
    UpdateWorkflow::new(
        env.manager.clone(),
        env.downloads.clone(),
        env.providers.clone(),
        env.storage.clone(),
    )
}

fn game_dir(env: &TestEnv, id: &InstanceId) -> std::path::PathBuf {
    env.manager.paths(id).expect("paths").game_dir()
}

fn read_config(game: &Path) -> Vec<u8> {
    std::fs::read(game.join("config/x.toml")).expect("config")
}

fn read_state(env: &TestEnv, id: &InstanceId) -> InstalledPackState {
    launcher_utils::read_json(pack_workflow::installed_state_path(
        env.manager.paths(id).expect("paths").root(),
    ))
    .expect("installed state")
}

#[tokio::test]
async fn clean_text_merge_is_cached_and_rollback_restores_the_older_release() {
    let fixture = merge_fixture().await;
    let workflow = update_workflow(&fixture.env);
    let review = workflow
        .check(&UpdateCheckRequest::new(
            fixture.id.clone(),
            fixture.remote.clone(),
            RemoteSelector::Channel(ReleaseChannel::Stable),
        ))
        .await
        .expect("review");

    assert!(review.conflicts.is_empty(), "the merge should be clean");
    assert_eq!(review.pending_merges, vec!["config/x.toml".to_owned()]);
    assert_eq!(
        review
            .sync_plan
            .action("config/x.toml")
            .expect("config action")
            .kind,
        SyncActionKind::Merge
    );

    workflow.apply(review.into_plan()).await.expect("apply");
    let game = game_dir(&fixture.env, &fixture.id);
    assert_eq!(
        read_config(&game),
        b"mode = \"user\"\ncomment = \"keep\"\nvalue = 2\n".to_vec(),
        "the user's mode choice survives and the pack's value lands"
    );
    assert_eq!(
        std::fs::read(game.join("mods/b.jar")).expect("b"),
        fixture.added_jar
    );

    // the apply must have put release B's override side into the CAS; without it
    // rollback can never reconstruct B as its own base
    let b_hash = ContentHash::new(HashAlgorithm::Sha256, sha256(&fixture.config_b)).expect("hash");
    assert!(
        fixture
            .env
            .storage
            .cas()
            .contains(&b_hash)
            .await
            .expect("contains"),
        "release B's merge side is ingested during apply"
    );

    // simulate a cache eviction of release A's merge side; rollback has to fetch
    // it from the attached remote and put it back for later operations
    let a_hash = ContentHash::new(HashAlgorithm::Sha256, sha256(&fixture.config_a)).expect("hash");
    let a_path = fixture
        .env
        .storage
        .cas()
        .path_for(&a_hash)
        .await
        .expect("cached A side");
    std::fs::remove_file(&a_path).expect("evict A side");
    assert!(
        !fixture
            .env
            .storage
            .cas()
            .contains(&a_hash)
            .await
            .expect("contains")
    );

    let outcome = workflow
        .rollback(
            &fixture.id,
            RollbackOptions {
                remote: Some(fixture.old_remote.clone() as Arc<dyn PackRemote>),
                ..Default::default()
            },
        )
        .await
        .expect("rollback after a clean merge");
    assert_eq!(outcome.to_version, Version::new(1, 0, 0));
    assert!(
        fixture
            .env
            .storage
            .cas()
            .contains(&a_hash)
            .await
            .expect("contains"),
        "rollback re-caches the older release's merge side"
    );
    assert_eq!(
        read_config(&game),
        b"mode = \"user\"\ncomment = \"keep\"\nvalue = 1\n".to_vec(),
        "rollback merges back instead of wiping the user's edit"
    );
    assert_eq!(
        std::fs::read(game.join("mods/a.jar")).expect("a"),
        fixture.old_jar
    );
    assert!(!game.join("mods/b.jar").exists());

    let state = read_state(&fixture.env, &fixture.id);
    assert_eq!(state.pack_version, "1.0.0");
    assert_eq!(
        state.lock_digest,
        pack_lock::digest::compute(&state.lock)
            .expect("digest")
            .to_string()
    );
    let root = fixture
        .env
        .manager
        .paths(&fixture.id)
        .expect("paths")
        .root()
        .to_path_buf();
    let base: PackBaseManifest =
        launcher_utils::read_json(pack_workflow::pack_state_dir(&root).join("base-manifest.json"))
            .expect("base manifest");
    assert_eq!(base.pack_version, "1.0.0");
    assert_eq!(base.lock_digest, state.lock_digest);
    let history: serde_json::Value =
        launcher_utils::read_json(pack_workflow::pack_state_dir(&root).join("history.json"))
            .expect("history");
    assert_eq!(history["entries"].as_array().map(Vec::len), Some(0));
}

#[tokio::test]
async fn conflicting_rollback_is_deterministic_with_an_explicit_strategy() {
    let fixture = merge_fixture().await;
    let workflow = update_workflow(&fixture.env);
    let review = workflow
        .check(&UpdateCheckRequest::new(
            fixture.id.clone(),
            fixture.remote.clone(),
            RemoteSelector::Channel(ReleaseChannel::Stable),
        ))
        .await
        .expect("review");
    workflow.apply(review.into_plan()).await.expect("apply");

    let game = game_dir(&fixture.env, &fixture.id);
    let conflicting = b"mode = \"user\"\ncomment = \"keep\"\nvalue = 99\n".to_vec();
    std::fs::write(game.join("config/x.toml"), &conflicting).expect("conflicting edit");

    let error = workflow
        .rollback(&fixture.id, RollbackOptions::default())
        .await
        .expect_err("a conflicting merge must ask first");
    assert!(matches!(error, WorkflowError::ConflictsPending { .. }));
    assert_eq!(
        read_config(&game),
        conflicting,
        "a failed rollback leaves the instance untouched"
    );
    assert_eq!(
        std::fs::read(game.join("mods/a.jar")).expect("a"),
        fixture.new_jar
    );
    assert!(game.join("mods/b.jar").exists());
    assert_eq!(read_state(&fixture.env, &fixture.id).pack_version, "1.1.0");

    let policy = SyncPolicy {
        strategies: vec![StrategyRule {
            pattern: "config/x.toml".to_owned(),
            strategy: MergeStrategy::Replace,
        }],
        ..Default::default()
    };
    let outcome = workflow
        .rollback(
            &fixture.id,
            RollbackOptions {
                policy,
                remote: Some(fixture.old_remote.clone() as Arc<dyn PackRemote>),
                ..Default::default()
            },
        )
        .await
        .expect("explicit strategy resolves the conflict");
    assert_eq!(outcome.to_version, Version::new(1, 0, 0));
    assert_eq!(
        read_config(&game),
        fixture.config_a,
        "the explicit replace strategy puts release A back exactly"
    );
    assert_eq!(
        std::fs::read(game.join("mods/a.jar")).expect("a"),
        fixture.old_jar
    );
    assert!(!game.join("mods/b.jar").exists());

    let state = read_state(&fixture.env, &fixture.id);
    assert_eq!(state.pack_version, "1.0.0");
    assert_eq!(
        state.lock_digest,
        pack_lock::digest::compute(&state.lock)
            .expect("digest")
            .to_string()
    );
    let root = fixture
        .env
        .manager
        .paths(&fixture.id)
        .expect("paths")
        .root()
        .to_path_buf();
    let history: serde_json::Value =
        launcher_utils::read_json(pack_workflow::pack_state_dir(&root).join("history.json"))
            .expect("history");
    assert_eq!(history["entries"].as_array().map(Vec::len), Some(0));
    let _ = fixture.user_config;
}

#[tokio::test]
async fn cancellation_leaves_the_instance_and_state_consistent() {
    let fixture = update_fixture().await;
    let workflow = UpdateWorkflow::new(
        fixture.env.manager.clone(),
        fixture.env.downloads.clone(),
        fixture.env.providers.clone(),
        fixture.env.storage.clone(),
    );
    let review = workflow
        .check(&UpdateCheckRequest::new(
            fixture.id.clone(),
            fixture.remote.clone(),
            RemoteSelector::Channel(ReleaseChannel::Stable),
        ))
        .await
        .expect("review");
    let token = CancelToken::new();
    token.cancel();
    let error = workflow
        .apply_cancellable(review.into_plan(), token)
        .await
        .expect_err("cancelled");
    assert!(matches!(error, WorkflowError::Cancelled));

    let game = fixture
        .env
        .manager
        .paths(&fixture.id)
        .expect("paths")
        .game_dir();
    assert_eq!(
        std::fs::read(game.join("mods/a.jar")).expect("a"),
        fixture.old_jar
    );
    assert!(!game.join("mods/b.jar").exists());
    let state: InstalledPackState = launcher_utils::read_json(pack_workflow::installed_state_path(
        fixture
            .env
            .manager
            .paths(&fixture.id)
            .expect("paths")
            .root(),
    ))
    .expect("state");
    assert_eq!(state.pack_version, "1.0.0");
    assert_eq!(
        std::fs::read_to_string(
            pack_workflow::pack_state_dir(
                fixture
                    .env
                    .manager
                    .paths(&fixture.id)
                    .expect("paths")
                    .root(),
            )
            .join("history.json"),
        )
        .expect("history")
        .matches("\"packVersion\"")
        .count(),
        0
    );
}

#[tokio::test]
async fn resolves_a_channel_pointer_to_an_immutable_git_release() {
    use credential_store::MemoryStore;
    use repository_git::{
        ClonePolicy, CommitIdentity, RefSelector, RemoteRef, RepositoryCache, RepositoryWriter,
        TagMode, TagSpec,
    };

    let temp = TempDir::new().expect("temp");
    let work = temp.path().join("work");
    let writer = RepositoryWriter::init(&work, "main").expect("init");
    let manifest = manifest("com.example.git", "1.0.0", "1.21.1");
    let lock = lock(
        "com.example.git",
        "1.0.0",
        "1.21.1",
        vec![embedded_artifact("a", "mods/a.jar", b"abc")],
        Default::default(),
    );
    write_native_pack(&work, &manifest, &lock);
    std::fs::create_dir_all(work.join(".clyro")).expect("clyro dir");
    std::fs::create_dir_all(work.join("overrides/common/config")).expect("override dir");
    std::fs::write(work.join(".clyro/channels.json"), r#"{"stable":"v1.0.0"}"#).expect("channels");
    std::fs::write(work.join("overrides/common/config/x.toml"), "value = 1\n").expect("override");
    for path in [
        "pack.toml",
        "pack.lock.json",
        ".clyro/channels.json",
        "overrides/common/config/x.toml",
    ] {
        let bytes = std::fs::read(work.join(path)).expect("staged bytes");
        writer.stage_bytes(path, &bytes, false).expect("stage");
    }
    let identity = CommitIdentity {
        name: "Tester".to_owned(),
        email: "tester@example.com".to_owned(),
        time_unix: 1_700_000_000,
        offset_minutes: 0,
    };
    let commit = writer
        .commit("release", &identity, &identity)
        .expect("commit");
    writer
        .tag(&TagSpec {
            name: "v1.0.0".to_owned(),
            target: commit.clone(),
            mode: TagMode::Lightweight,
            force: false,
        })
        .expect("tag");

    let cache = RepositoryCache::new(temp.path().join("cache"));
    let url = file_url(&work);
    let remote_ref = RemoteRef::new(url)
        .expect("remote")
        .with_selector(RefSelector::Default);
    let store = MemoryStore::new();
    let cached = cache
        .ensure_cloned(&remote_ref, &store, ClonePolicy::default())
        .await
        .expect("clone");
    let remote = GitPackRemote::new(cached);
    let resolved = remote
        .resolve(&RemoteSelector::Channel(ReleaseChannel::Stable))
        .await
        .expect("resolve channel");
    assert_eq!(resolved.tag.as_deref(), Some("v1.0.0"));
    assert_eq!(resolved.reference, commit.to_string());
    let override_bytes = remote
        .read_override(&resolved, SyncOverrideScope::Common, "config/x.toml")
        .await
        .expect("override");
    assert_eq!(override_bytes, b"value = 1\n");
}

fn file_url(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    if text.starts_with('/') {
        format!("file://{text}")
    } else {
        format!("file:///{text}")
    }
}
