//! Scenario 6: integrity scan -> repair only the broken library/asset -> clean scan.

#![forbid(unsafe_code)]

use launcher_diagnostics::integrity::{RepairRequest, RepairStatus};
use launcher_e2e::env::E2eEnv;
use launcher_e2e::fixture::FixtureServer;
use launcher_e2e::fixtures::publish_vanilla;
use launcher_storage::{
    ExpectedArtifact, IntegrityRequest, StorageCategory, asset_relative_path, object_path,
};
use launcher_utils::{ContentHash, HashAlgorithm, verify_file};
use tempfile::TempDir;

const GAME: &str = "1.20.10";

#[tokio::test]
async fn repair_fetches_only_the_corrupt_library_and_missing_asset() {
    let server = FixtureServer::start().await;
    let base = server.base_url();
    let fixture = publish_vanilla(&server, &base, GAME);
    let temp = TempDir::new().expect("temp dir");
    let env = E2eEnv::open(&temp.path().join("data"), &server).await;
    let instance = env.create_vanilla_instance("repair", GAME).await;
    env.install_vanilla(&instance, GAME).await;

    let libraries_root = env.category_root(StorageCategory::Libraries);
    let assets_root = env.category_root(StorageCategory::Assets);
    let objects_root = env.category_root(StorageCategory::Objects);

    let library = fixture.libraries[0].clone();
    let library_hash = ContentHash::new(HashAlgorithm::Sha1, &library.sha1).expect("library hash");
    let library_path = libraries_root.join(&library.relative);

    let missing_asset = fixture.assets[1].clone();
    let asset_hash =
        ContentHash::new(HashAlgorithm::Sha1, &missing_asset.sha1).expect("asset hash");
    let asset_relative = asset_relative_path(&asset_hash).expect("asset relative");
    let asset_path = launcher_storage::asset_path(&assets_root, &asset_hash).expect("asset path");

    // Corrupt the library file and drop its CAS copy, then delete one asset file and
    // its CAS copy. The other library and asset stay valid.
    std::fs::write(&library_path, b"corrupted on purpose").expect("corrupt library");
    let library_object = object_path(&objects_root, &library_hash).expect("object path");
    std::fs::remove_file(&library_object).expect("remove library object");
    std::fs::remove_file(&asset_path).expect("remove asset");
    let asset_object = object_path(&objects_root, &asset_hash).expect("object path");
    std::fs::remove_file(&asset_object).expect("remove asset object");

    let libraries: Vec<ExpectedArtifact> = fixture
        .libraries
        .iter()
        .map(|library| {
            ExpectedArtifact::new(
                library.name.clone(),
                StorageCategory::Libraries,
                &library.relative,
            )
            .with_size(library.size)
            .with_hash(ContentHash::new(HashAlgorithm::Sha1, &library.sha1).expect("hash"))
        })
        .collect();
    let assets: Vec<ExpectedArtifact> = fixture
        .assets
        .iter()
        .map(|asset| {
            let hash = ContentHash::new(HashAlgorithm::Sha1, &asset.sha1).expect("hash");
            ExpectedArtifact::new(
                asset.logical.clone(),
                StorageCategory::Assets,
                asset_relative_path(&hash).expect("relative"),
            )
            .with_size(asset.size)
            .with_hash(hash)
        })
        .collect();
    let integrity = IntegrityRequest {
        libraries,
        assets,
        ..IntegrityRequest::new(instance.clone())
    };

    let before = env.integrity.scan(&integrity).await.expect("scan before");
    assert!(before.has_errors(), "the fixture damage must be visible");

    let library_target = launcher_diagnostics::integrity::RepairTarget::new(
        "example library",
        StorageCategory::Libraries,
        &library.relative,
        library_hash.clone(),
        server.url(&library.route),
    )
    .with_size(library.size)
    .with_reference_purpose("library");
    let asset_target = launcher_diagnostics::integrity::RepairTarget::new(
        missing_asset.logical.clone(),
        StorageCategory::Assets,
        asset_relative,
        asset_hash.clone(),
        server.url(&missing_asset.route),
    )
    .with_size(missing_asset.size)
    .with_reference_purpose("asset");

    let request = RepairRequest {
        integrity,
        targets: vec![library_target, asset_target],
        ..RepairRequest::new(instance.clone())
    };
    let report = env.integrity.repair(request).await.expect("repair");
    assert!(report.before.has_errors());
    assert!(report.after.is_healthy(), "after: {:?}", report.after);
    assert_eq!(report.planned, 2);
    assert_eq!(report.repaired, 2);
    assert_eq!(report.failed, 0);
    assert_eq!(
        report.bytes_downloaded,
        (library.size + missing_asset.size) as u64
    );
    assert!(
        report
            .outcomes
            .iter()
            .all(|outcome| outcome.status == RepairStatus::Repaired)
    );

    // Only the two damaged files were fetched. The healthy library/asset were not.
    assert_eq!(server.count(&library.route), 2, "initial install + repair");
    assert_eq!(server.count(&missing_asset.route), 2);
    assert_eq!(server.count(&fixture.libraries[1].route), 1);
    assert_eq!(server.count(&fixture.assets[0].route), 1);

    assert!(verify_file(&library_path, &library_hash).expect("verify library"));
    assert!(verify_file(&asset_path, &asset_hash).expect("verify asset"));
    assert!(
        env.storage
            .cas()
            .contains(&library_hash)
            .await
            .expect("cas lookup"),
        "the repaired library is back in the CAS"
    );
    assert!(
        env.storage
            .cas()
            .contains(&asset_hash)
            .await
            .expect("cas lookup"),
        "the repaired asset is back in the CAS"
    );

    let after = env
        .integrity
        .scan(&IntegrityRequest {
            libraries: Vec::new(),
            assets: Vec::new(),
            ..IntegrityRequest::new(instance)
        })
        .await
        .expect("scan after");
    assert!(
        after.is_healthy(),
        "a full reference/object scan must be clean: {:?}",
        after.findings
    );
}
