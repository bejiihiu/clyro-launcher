//! Scenario 7: two parallel installs dedupe a shared artifact through the download manager.

#![forbid(unsafe_code)]

use launcher_core::InstanceState;
use launcher_e2e::env::E2eEnv;
use launcher_e2e::fixture::FixtureServer;
use launcher_e2e::fixtures::publish_vanilla;
use launcher_utils::{ContentHash, HashAlgorithm, verify_file};
use tempfile::TempDir;

const GAME: &str = "1.20.11";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_installs_share_one_transfer_and_stay_consistent() {
    let server = FixtureServer::start().await;
    let base = server.base_url();
    let fixture = publish_vanilla(&server, &base, GAME);
    let temp = TempDir::new().expect("temp dir");
    let env = E2eEnv::open(&temp.path().join("data"), &server).await;

    let first = env.create_vanilla_instance("parallel-one", GAME).await;
    let second = env.create_vanilla_instance("parallel-two", GAME).await;
    // Keep the shared transfers in flight long enough for the second install to join
    // the same dedup group; without overlap this is just two sequential downloads.
    for route in [
        fixture.client_route.as_str(),
        fixture.libraries[0].route.as_str(),
        fixture.libraries[1].route.as_str(),
        fixture.asset_index_route.as_str(),
    ] {
        server.set_delay(route, std::time::Duration::from_millis(120));
    }

    let one = env.engine.install(env.vanilla_request(&first, GAME));
    let two = env.engine.install(env.vanilla_request(&second, GAME));
    let (left, right) = tokio::join!(one, two);
    let left = left.expect("first install");
    let right = right.expect("second install");
    assert_eq!(left.generation, 1);
    assert_eq!(right.generation, 1);
    assert_eq!(env.state(&first).await, InstanceState::Ready);
    assert_eq!(env.state(&second).await, InstanceState::Ready);

    // The transfer key is the expected digest, so the same bytes are fetched once even
    // though the two instances have different scratch destinations.
    assert_eq!(server.count(&fixture.client_route), 1);
    for library in &fixture.libraries {
        assert_eq!(
            server.count(&library.route),
            1,
            "{} was re-downloaded",
            library.name
        );
    }
    assert_eq!(server.count(&fixture.assets[0].route), 1);
    assert_eq!(server.count(&fixture.assets[1].route), 1);
    let index_reads = server.count(&fixture.asset_index_route);
    assert!(
        (2..=3).contains(&index_reads),
        "metadata reads plus the install transfer, got {index_reads}"
    );

    // Both layouts verify against the same metadata and point at the same CAS identity.
    let client_hash =
        ContentHash::new(HashAlgorithm::Sha1, &fixture.client_sha1).expect("client hash");
    let client_jar = env
        .category_root(launcher_storage::StorageCategory::Versions)
        .join("vanilla")
        .join(GAME)
        .join(format!("{GAME}.jar"));
    assert!(client_jar.is_file());
    assert!(verify_file(&client_jar, &client_hash).expect("verify client"));
    for instance in [&first, &second] {
        let status = env.instances.status(instance).await.expect("status");
        assert_eq!(status.state, InstanceState::Ready);
        assert_eq!(status.generation, 1);
    }
    for library in &fixture.libraries {
        let path = env
            .category_root(launcher_storage::StorageCategory::Libraries)
            .join(&library.relative);
        let hash = ContentHash::new(HashAlgorithm::Sha1, &library.sha1).expect("library hash");
        assert!(verify_file(&path, &hash).expect("verify library"));
    }

    let rows = env.db.artifacts().list().await.expect("artifact rows");
    let client_rows = rows
        .iter()
        .filter(|row| row.hash.eq_ignore_ascii_case(&fixture.client_sha1))
        .count();
    assert_eq!(client_rows, 1, "dedupe registers one artifact identity");
}
