//! Scenario 2: Fabric install through the real loader adapter and Maven sidecars.

#![forbid(unsafe_code)]

use launcher_core::{InstanceState, LoaderId};
use launcher_e2e::env::E2eEnv;
use launcher_e2e::fixture::FixtureServer;
use launcher_e2e::fixtures::{publish_fabric, publish_vanilla, sha1, sha256};
use launcher_storage::{VersionLocation, versions};
use launcher_utils::{ContentHash, HashAlgorithm};
use serde_json::Value;
use tempfile::TempDir;

const GAME: &str = "1.20.1";
const LOADER: &str = "0.20.1";

#[tokio::test]
async fn fabric_install_lands_ready_with_a_derived_profile() {
    let server = FixtureServer::start().await;
    let base = server.base_url();
    let vanilla = publish_vanilla(&server, &base, GAME);
    let fabric = publish_fabric(&server, &base, GAME, LOADER);
    let temp = TempDir::new().expect("temp dir");
    let env = E2eEnv::open(&temp.path().join("data"), &server).await;

    let instance = env
        .create_loader_instance("fabric", GAME, LoaderId::Fabric, LOADER)
        .await;
    let request = env.loader_request(&instance, GAME, LoaderId::Fabric, LOADER);
    let outcome = env.engine.install(request).await.expect("fabric install");
    assert_eq!(outcome.generation, 1);
    assert_eq!(env.state(&instance).await, InstanceState::Ready);

    let data = &env.data_root;
    let location =
        VersionLocation::derived("fabric", fabric.profile_id.clone()).expect("derived location");
    let stored = versions::load(data.join("storage/versions"), &location).expect("derived profile");
    let profile: Value = serde_json::from_slice(&stored.raw).expect("profile json");
    assert_eq!(profile["inheritsFrom"], GAME);
    assert_eq!(
        profile["mainClass"],
        "net.fabricmc.loader.impl.launch.knot.KnotClient"
    );
    let names: Vec<&str> = profile["libraries"]
        .as_array()
        .expect("libraries")
        .iter()
        .map(|library| library["name"].as_str().expect("library name"))
        .collect();
    assert_eq!(
        names,
        [
            format!("net.fabricmc:fabric-loader:{LOADER}"),
            "org.ow2.asm:asm:9.10.1".to_owned()
        ]
    );

    let loader_jar = data
        .join("storage/libraries")
        .join("net/fabricmc/fabric-loader")
        .join(LOADER)
        .join(format!("fabric-loader-{LOADER}.jar"));
    assert!(loader_jar.is_file(), "{}", loader_jar.display());
    let asm_jar = data.join("storage/libraries").join(&fabric.asm_relative);
    assert!(asm_jar.is_file(), "{}", asm_jar.display());

    // The hashless loader profile entry is only verifiable through its sidecar.
    assert_eq!(server.count(&fabric.loader_sidecar_route), 1);
    assert_eq!(server.count(&fabric.loader_route), 1);
    assert_eq!(server.count(&fabric.asm_route), 1);

    let loader_bytes = std::fs::read(&loader_jar).expect("loader jar bytes");
    assert_eq!(sha1(&loader_bytes), fabric.loader_sha1);
    let computed = ContentHash::new(HashAlgorithm::Sha256, sha256(&loader_bytes)).expect("hash");
    assert!(
        env.storage
            .cas()
            .contains(&computed)
            .await
            .expect("cas lookup"),
        "sidecar-verified loader jar must be identified by our SHA-256"
    );
    let asm_bytes = std::fs::read(&asm_jar).expect("asm jar bytes");
    assert_eq!(sha1(&asm_bytes), fabric.asm_sha1);

    // The vanilla parent is installed too, and its client jar is shared.
    let client_hash =
        ContentHash::new(HashAlgorithm::Sha1, &vanilla.client_sha1).expect("client hash");
    assert!(
        env.storage
            .cas()
            .contains(&client_hash)
            .await
            .expect("cas lookup")
    );
    assert_eq!(server.count(&vanilla.client_route), 1);
}
