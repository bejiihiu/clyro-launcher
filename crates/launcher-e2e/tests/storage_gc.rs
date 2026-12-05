//! Scenario 5: shared CAS objects, instance deletion and GC dry-run/apply.

#![forbid(unsafe_code)]

use launcher_e2e::env::E2eEnv;
use launcher_e2e::fixture::FixtureServer;
use launcher_e2e::fixtures::publish_vanilla;
use launcher_storage::{GarbageCollector, GcControl, RetentionPolicy, object_path};
use launcher_utils::{ContentHash, HashAlgorithm};
use tempfile::TempDir;

const GAME: &str = "1.20.9";

#[tokio::test]
async fn shared_objects_survive_delete_and_gc_only_removes_unreferenced_bytes() {
    let server = FixtureServer::start().await;
    let base = server.base_url();
    let fixture = publish_vanilla(&server, &base, GAME);
    let temp = TempDir::new().expect("temp dir");
    let env = E2eEnv::open(&temp.path().join("data"), &server).await;

    let first = env.create_vanilla_instance("shared-one", GAME).await;
    let second = env.create_vanilla_instance("shared-two", GAME).await;
    env.install_vanilla(&first, GAME).await;
    env.install_vanilla(&second, GAME).await;

    let client = ContentHash::new(HashAlgorithm::Sha1, &fixture.client_sha1).expect("client hash");
    let object = object_path(
        env.category_root(launcher_storage::StorageCategory::Objects),
        &client,
    )
    .expect("object path");
    assert!(object.is_file(), "{}", object.display());
    assert_eq!(
        server.count(&fixture.client_route),
        1,
        "one shared download"
    );

    let rows = env.db.artifacts().list().await.expect("artifact rows");
    let client_rows = rows
        .iter()
        .filter(|row| row.hash.eq_ignore_ascii_case(&fixture.client_sha1))
        .count();
    assert_eq!(
        client_rows, 1,
        "the CAS has one identity for the shared jar"
    );
    for library in &fixture.libraries {
        let matches = rows
            .iter()
            .filter(|row| row.hash.eq_ignore_ascii_case(&library.sha1))
            .count();
        assert_eq!(matches, 1, "shared library {} is one object", library.sha1);
    }

    assert!(env.instances.delete(&first).await.expect("delete first"));
    assert_eq!(server.count(&fixture.client_route), 1);
    assert!(
        object.is_file(),
        "shared bytes must survive one instance leaving"
    );
    let rows = env.db.artifacts().list().await.expect("artifact rows");
    assert!(
        rows.iter()
            .any(|row| row.hash.eq_ignore_ascii_case(&fixture.client_sha1)),
        "the remaining instance still references the object"
    );

    let collector =
        GarbageCollector::new(&env.data_root, env.db.clone()).expect("garbage collector");
    let retention = RetentionPolicy {
        grace_seconds: 0,
        keep_newest_unreferenced: 0,
        max_candidates: 10_000,
    };
    let dry_run = collector.plan(retention).await.expect("gc dry-run");
    assert!(
        dry_run.candidates.is_empty(),
        "referenced objects must not be candidates: {:?}",
        dry_run.candidates
    );
    assert!(
        dry_run.skipped.iter().any(|skip| matches!(
            skip.reason,
            launcher_storage::GcSkipReason::Referenced { .. }
        )),
        "the plan should explain the shared objects as referenced"
    );
    assert!(object.is_file(), "a dry run must not delete anything");

    assert!(env.instances.delete(&second).await.expect("delete second"));
    assert!(object.is_file(), "delete never removes shared bytes");
    let dry_run = collector.plan(retention).await.expect("gc dry-run");
    assert!(
        dry_run
            .candidates
            .iter()
            .any(|candidate| candidate.path == object),
        "the now-unreferenced jar is eligible"
    );

    let report = collector
        .apply(&dry_run, &GcControl::new())
        .await
        .expect("gc apply");
    assert!(!report.deleted.is_empty());
    assert!(report.reclaimed_bytes > 0);
    assert!(!object.exists(), "apply removes the unreferenced object");
    assert!(
        !env.storage
            .cas()
            .contains(&client)
            .await
            .expect("cas lookup"),
        "the artifact row is gone too"
    );
    let rows = env.db.artifacts().list().await.expect("artifact rows");
    assert!(
        !rows
            .iter()
            .any(|row| row.hash.eq_ignore_ascii_case(&fixture.client_sha1)),
        "GC removed the artifact row"
    );

    let after = collector.plan(retention).await.expect("gc dry-run after");
    assert!(after.candidates.is_empty(), "nothing is left to collect");
}
