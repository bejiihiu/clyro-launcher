//! Scenario 3: generated `.mrpack` -> review -> install -> final lock with SHA-256.

#![forbid(unsafe_code)]

use std::io::{Cursor, Write};

use launcher_core::InstanceState;
use launcher_db::{PackInstallState, StorageCategory};
use launcher_e2e::env::E2eEnv;
use launcher_e2e::fixture::FixtureServer;
use launcher_e2e::fixtures::{publish_vanilla, sha1, sha512};
use launcher_utils::ContentHash;
use pack_core::LockStage;
use pack_format_api::{FormatKind, ImportInput};
use pack_install::InstalledPackState;
use pack_workflow::InstallTarget;
use tempfile::TempDir;
use zip::write::SimpleFileOptions;

const GAME: &str = "1.20.7";

fn zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (name, bytes) in entries {
        writer.start_file(*name, options).expect("zip entry");
        writer.write_all(bytes).expect("zip body");
    }
    writer.finish().expect("zip finish").into_inner()
}

#[tokio::test]
async fn mrpack_review_install_records_a_final_lock() {
    let server = FixtureServer::start().await;
    let base = server.base_url();
    let _vanilla = publish_vanilla(&server, &base, GAME);
    let temp = TempDir::new().expect("temp dir");
    let env = E2eEnv::open(&temp.path().join("data"), &server).await;

    let mod_bytes = b"e2e mrpack direct mod".to_vec();
    let common_config = b"enabled = true\n".to_vec();
    let client_config = b"client_only = true\n".to_vec();
    server.set_bytes("/packs/direct.jar", mod_bytes.clone());

    let index = serde_json::json!({
        "formatVersion": 1,
        "game": "minecraft",
        "versionId": "1.0.0",
        "name": "E2E Import Pack",
        "summary": "generated fixture",
        "files": [{
            "path": "mods/direct.jar",
            "hashes": {
                "sha1": sha1(&mod_bytes),
                "sha512": sha512(&mod_bytes)
            },
            "env": {"client": "required", "server": "required"},
            "downloads": [format!("{base}/packs/direct.jar")],
            "fileSize": mod_bytes.len() as u64
        }],
        "dependencies": {"minecraft": GAME}
    });
    let index_bytes = serde_json::to_vec(&index).expect("index json");
    let archive = zip_bytes(&[
        ("modrinth.index.json", index_bytes.as_slice()),
        ("overrides/config/e2e.toml", common_config.as_slice()),
        (
            "client-overrides/config/client-only.toml",
            client_config.as_slice(),
        ),
    ]);
    let input = ImportInput::bytes("pack.mrpack", archive);

    let instance = launcher_core::InstanceId::parse("imported").expect("instance id");
    let review = env
        .import_workflow
        .review(&input, &Default::default())
        .await
        .expect("review");
    assert_eq!(review.format, FormatKind::Modrinth);
    assert!(review.loss.draft_lock);
    assert_eq!(review.download_bytes, mod_bytes.len() as u64);
    assert!(
        review.unresolved_providers.is_empty(),
        "a direct artifact with external hashes needs no provider credentials"
    );
    assert_eq!(review.loss.override_files, 2);
    assert!(
        env.instances.get(&instance).await.is_err(),
        "review must not create or install anything"
    );

    let outcome = env
        .import_workflow
        .install(&input, &InstallTarget::new(instance.clone()))
        .await
        .expect("install imported pack");
    assert_eq!(outcome.pack_id, "modrinth.e2e-import-pack");
    assert_eq!(outcome.pack_version, "1.0.0");
    assert_eq!(outcome.artifacts, 1);
    assert_eq!(outcome.overrides, 2);
    assert_eq!(env.state(&instance).await, InstanceState::Ready);

    let game = env.paths(&instance).game_dir_for("game").expect("game dir");
    assert_eq!(
        std::fs::read(game.join("mods/direct.jar")).expect("installed mod"),
        mod_bytes
    );
    assert_eq!(
        std::fs::read(game.join("config/e2e.toml")).expect("common override"),
        common_config
    );
    assert_eq!(
        std::fs::read(game.join("config/client-only.toml")).expect("client override"),
        client_config
    );

    let install_row = env
        .db
        .pack_installs()
        .get_by_instance(instance.as_str())
        .await
        .expect("query pack install")
        .expect("pack install row");
    assert_eq!(install_row.state, PackInstallState::Ready);
    assert_eq!(install_row.pack_id, "modrinth.e2e-import-pack");
    assert!(install_row.lock_digest.is_some());
    assert!(
        env.db
            .packs()
            .get("modrinth.e2e-import-pack")
            .await
            .expect("query pack")
            .is_some(),
        "the installed pack must be recorded"
    );

    let state_path = env
        .paths(&instance)
        .state_dir()
        .join("pack/installed-pack.json");
    let installed: InstalledPackState =
        launcher_utils::read_json(&state_path).expect("installed pack state");
    assert_eq!(installed.stage, LockStage::Final);
    assert_eq!(installed.pack_id, "modrinth.e2e-import-pack");
    assert_eq!(installed.lock.pack.version.to_string(), "1.0.0");
    let artifact = installed
        .lock
        .artifacts
        .iter()
        .find(|artifact| artifact.target == "mods/direct.jar")
        .expect("installed artifact");
    assert_eq!(
        artifact.hashes.sha256.as_deref(),
        Some(launcher_e2e::fixtures::sha256(&mod_bytes).as_str())
    );
    assert!(
        installed
            .lock
            .artifacts
            .iter()
            .all(|artifact| artifact.hashes.sha256.is_some()),
        "a final lock has SHA-256 on every artifact"
    );
    assert!(
        installed
            .lock
            .overrides
            .common
            .iter()
            .all(|entry| entry.hashes.sha256.is_some())
    );
    let digest = pack_lock::digest::compute(&installed.lock).expect("canonical digest");
    assert_eq!(installed.lock_digest, digest.to_string());
    assert_eq!(
        install_row.lock_digest.as_deref(),
        Some(digest.to_string().as_str())
    );

    // A HEAD metadata probe plus the real body transfer.
    assert_eq!(server.count("/packs/direct.jar"), 2);
    let cas_hash = ContentHash::new(
        launcher_utils::HashAlgorithm::Sha256,
        launcher_e2e::fixtures::sha256(&mod_bytes),
    )
    .expect("cas hash");
    assert!(
        env.storage
            .cas()
            .contains(&cas_hash)
            .await
            .expect("cas lookup")
    );
    assert_eq!(
        env.category_root(StorageCategory::Instances),
        env.data_root.join("instances")
    );
}
