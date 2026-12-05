//! End-to-end tests for CurseForge detection, import and export.
//!
//! Fixtures are real ZIP bytes built in the test. No test touches the network.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Cursor, Write};
use std::path::Path;

use pack_core::{
    Artifact, ArtifactHashes, ArtifactKind, ArtifactSource, GameRef, LoaderRef, LoaderType,
    LockStage, LockedRuntime, OverrideSet, PackId, PackManifest, Side, validation,
};
use pack_format_api::{
    ArchiveLimits, EmbeddedFile, ExportLocation, ExportOptions, FormatError, FormatKind,
    ImportInput, LossLevel, NormalizedPack, PackExporter, PackImporter, ResolvedPack,
    read_override_tree,
};
use pack_format_curseforge::{
    CurseForgeExporter, CurseForgeImporter, MANIFEST_FILE, MANIFEST_TYPE,
    SUPPORTED_MANIFEST_VERSION,
};
use semver::Version;
use sha2::{Digest, Sha256};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .unix_permissions(0o644);
    for (path, data) in entries {
        writer.start_file(*path, options).expect("start entry");
        writer.write_all(data).expect("write entry");
    }
    writer.finish().expect("finish zip").into_inner()
}

fn manifest_json(
    name: &str,
    version: &str,
    game: &str,
    loaders: serde_json::Value,
    files: serde_json::Value,
    overrides: &str,
) -> Vec<u8> {
    serde_json::json!({
        "minecraft": { "version": game, "modLoaders": loaders },
        "manifestType": MANIFEST_TYPE,
        "manifestVersion": SUPPORTED_MANIFEST_VERSION,
        "name": name,
        "version": version,
        "author": "Example Author",
        "files": files,
        "overrides": overrides,
    })
    .to_string()
    .into_bytes()
}

async fn import_bytes(bytes: Vec<u8>) -> Result<(NormalizedPack, tempfile::TempDir), FormatError> {
    let staging = tempfile::tempdir().expect("staging");
    let input = ImportInput::bytes("pack.zip", bytes).with_staging_dir(staging.path());
    let pack = CurseForgeImporter::new().import(&input).await?;
    Ok((pack, staging))
}

fn zip_entries(bytes: &[u8]) -> BTreeMap<String, Vec<u8>> {
    let mut archive = ZipArchive::new(Cursor::new(bytes)).expect("zip");
    let mut entries = BTreeMap::new();
    for index in 0..archive.len() {
        let mut file = archive.by_index(index).expect("entry");
        let name = file.name().expect("name").into_owned();
        let mut data = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut data).expect("read");
        entries.insert(name, data);
    }
    entries
}

fn artifact(
    id: &str,
    source: ArtifactSource,
    side: Side,
    size: u64,
    hashes: ArtifactHashes,
) -> Artifact {
    Artifact {
        id: pack_core::ArtifactId::new(id).expect("id"),
        kind: ArtifactKind::Mod,
        target: format!("mods/{id}.jar"),
        side,
        required: true,
        size,
        hashes,
        source,
        metadata: None,
    }
}

fn test_manifest() -> PackManifest {
    PackManifest {
        schema_version: 1,
        id: PackId::new("com.example.test").expect("id"),
        name: "Test Pack".to_owned(),
        version: Version::new(1, 0, 0),
        summary: None,
        description: None,
        authors: vec!["Example Author".to_owned()],
        license: None,
        links: pack_core::Links::default(),
        game: GameRef::minecraft("1.20.1"),
        loader: None,
        java: None,
        distribution: pack_core::Distribution::default(),
        requires: Vec::new(),
        dependencies: Vec::new(),
        overrides: pack_core::OverrideLayout::default(),
        icon: None,
        screenshots: Vec::new(),
    }
}

fn resolved_pack(
    root: &Path,
    artifacts: Vec<Artifact>,
    overrides: pack_format_api::OverrideTrees,
    embedded: Vec<EmbeddedFile>,
) -> ResolvedPack {
    let manifest = test_manifest();
    let lock = pack_lock::LockBuilder::new(manifest.clone())
        .runtime(LockedRuntime {
            game: GameRef::minecraft("1.20.1"),
            loader: None,
            java: None,
        })
        .artifacts(artifacts)
        .overrides(OverrideSet::default())
        .build()
        .expect("lock");
    ResolvedPack {
        manifest,
        lock,
        overrides,
        embedded,
        repository_files: Vec::new(),
        content_root: root.to_path_buf(),
    }
}

fn finalize_with_resolution(mut pack: NormalizedPack) -> NormalizedPack {
    let mut digests = BTreeMap::new();
    let mut artifacts = pack.lock.artifacts.clone();
    for artifact in &mut artifacts {
        if matches!(artifact.source, ArtifactSource::CurseForge { .. }) {
            artifact.target = format!("mods/resolved-{}.jar", artifact.id);
            artifact.size = 42;
            artifact.hashes = ArtifactHashes {
                sha1: Some("a".repeat(40)),
                ..ArtifactHashes::default()
            };
        }
        digests.insert(
            artifact.id.as_str().to_owned(),
            sha256(artifact.id.as_str().as_bytes()),
        );
    }
    let mut draft = pack.lock.clone();
    draft.artifacts = artifacts;
    let final_lock = pack_core::finalize_lock(&draft, &digests).expect("finalize");
    pack.lock = final_lock;
    pack
}

#[tokio::test]
async fn detects_a_forge_pack_and_imports_an_unresolved_draft() {
    let manifest = manifest_json(
        "Example Pack",
        "1.0.0",
        "1.20.1",
        serde_json::json!([{ "id": "forge-47.2.0", "primary": true }]),
        serde_json::json!([
            { "projectID": 123456, "fileID": 4567890, "required": true },
            { "projectID": 42, "fileID": 7, "required": false }
        ]),
        "overrides",
    );
    let bytes = zip_bytes(&[
        (MANIFEST_FILE, manifest.as_slice()),
        ("overrides/config/example.json", b"{\"a\":1}"),
    ]);

    let detection = CurseForgeImporter::new()
        .detect(&ImportInput::bytes("pack.zip", bytes.clone()))
        .await
        .expect("detect");
    assert_eq!(detection.format, FormatKind::CurseForge);
    assert!(detection.is_confident());
    assert!(detection.evidence("manifest.type").is_some());

    let (pack, _staging) = import_bytes(bytes).await.expect("import");
    assert_eq!(pack.lock.stage, LockStage::Draft);
    assert_eq!(
        pack.manifest.loader,
        Some(LoaderRef::new(LoaderType::Forge, "47.2.0"))
    );
    assert_eq!(pack.lock.artifacts.len(), 2);

    let first = pack
        .lock
        .artifacts
        .iter()
        .find(|a| a.id.as_str() == "cf-123456-4567890")
        .expect("first");
    assert_eq!(first.target, "mods/123456-4567890.jar");
    assert_eq!(first.size, 0);
    assert!(first.hashes.is_empty());
    assert!(first.required);
    assert_eq!(
        first.source,
        ArtifactSource::CurseForge {
            project_id: 123456,
            file_id: 4567890
        }
    );

    let optional = pack
        .lock
        .artifacts
        .iter()
        .find(|a| a.id.as_str() == "cf-42-7")
        .expect("optional");
    assert!(!optional.required);

    validation::validate_lock(&pack.lock).expect("draft is valid");
    assert!(
        pack.warnings
            .iter()
            .any(|warning| warning.contains("unresolved")),
        "import should warn about unresolved provider files"
    );

    assert_eq!(pack.overrides.common.files.len(), 1);
    assert_eq!(pack.overrides.common.files[0].path, "config/example.json");
    assert_eq!(pack.overrides.common.files[0].size, 7);
    assert!(pack.overrides.common.files[0].sha256().is_some());
    assert!(pack.overrides.client.is_empty());
    assert!(pack.overrides.server.is_empty());
}

#[tokio::test]
async fn reads_a_custom_overrides_directory() {
    let manifest = manifest_json(
        "Custom Overrides",
        "1.0.0",
        "1.20.1",
        serde_json::json!([]),
        serde_json::json!([]),
        "pack-overrides",
    );
    let bytes = zip_bytes(&[
        (MANIFEST_FILE, manifest.as_slice()),
        ("pack-overrides/config/custom.json", b"{}"),
    ]);
    let (pack, _staging) = import_bytes(bytes).await.expect("import");
    assert_eq!(pack.manifest.overrides.common, "pack-overrides");
    assert_eq!(pack.overrides.common.files.len(), 1);
    assert_eq!(pack.overrides.common.files[0].path, "config/custom.json");
}

#[tokio::test]
async fn maps_every_supported_loader_family() {
    let cases = [
        ("forge-47.2.0", LoaderType::Forge, "47.2.0"),
        ("fabric-0.15.0", LoaderType::Fabric, "0.15.0"),
        ("quilt-0.23.0", LoaderType::Quilt, "0.23.0"),
        ("neoforge-21.1.80", LoaderType::NeoForge, "21.1.80"),
    ];
    for (wire, expected_type, expected_version) in cases {
        let manifest = manifest_json(
            "Loader Pack",
            "1.0.0",
            "1.20.1",
            serde_json::json!([{ "id": wire, "primary": true }]),
            serde_json::json!([]),
            "overrides",
        );
        let bytes = zip_bytes(&[(MANIFEST_FILE, manifest.as_slice())]);
        let (pack, _staging) = import_bytes(bytes).await.expect("import");
        let loader = pack.manifest.loader.expect("loader");
        assert_eq!(loader.loader_type, expected_type);
        assert_eq!(loader.version, expected_version);
        assert_eq!(pack.lock.runtime.loader, Some(loader));
    }
}

#[tokio::test]
async fn selects_the_primary_loader_when_several_are_listed() {
    let manifest = manifest_json(
        "Multi Loader",
        "1.0.0",
        "1.20.1",
        serde_json::json!([
            { "id": "fabric-0.15.0", "primary": false },
            { "id": "quilt-0.23.0", "primary": true }
        ]),
        serde_json::json!([]),
        "overrides",
    );
    let bytes = zip_bytes(&[(MANIFEST_FILE, manifest.as_slice())]);
    let (pack, _staging) = import_bytes(bytes).await.expect("import");
    assert_eq!(
        pack.manifest.loader,
        Some(LoaderRef::new(LoaderType::Quilt, "0.23.0"))
    );
    assert!(
        pack.warnings
            .iter()
            .any(|warning| warning.contains("primary"))
    );
}

#[tokio::test]
async fn finalizes_after_provider_resolution() {
    let manifest = manifest_json(
        "Resolve Me",
        "1.0.0",
        "1.20.1",
        serde_json::json!([{ "id": "fabric-0.15.0", "primary": true }]),
        serde_json::json!([{ "projectID": 10, "fileID": 20 }]),
        "overrides",
    );
    let bytes = zip_bytes(&[(MANIFEST_FILE, manifest.as_slice())]);
    let (pack, _staging) = import_bytes(bytes).await.expect("import");
    let draft = pack.lock.clone();
    assert_eq!(draft.stage, LockStage::Draft);

    let resolved = finalize_with_resolution(pack);
    assert_eq!(resolved.lock.stage, LockStage::Final);
    let artifact = &resolved.lock.artifacts[0];
    assert_eq!(artifact.target, "mods/resolved-cf-10-20.jar");
    assert_eq!(artifact.size, 42);
    assert!(artifact.hashes.sha256.is_some());
    assert!(artifact.hashes.sha1.is_some());

    // the draft is untouched
    assert_eq!(draft.stage, LockStage::Draft);
    assert_eq!(draft.artifacts[0].size, 0);
    assert!(draft.artifacts[0].hashes.is_empty());
}

#[tokio::test]
async fn exports_a_final_lock_deterministically() {
    let manifest = manifest_json(
        "Example Pack",
        "1.0.0",
        "1.20.1",
        serde_json::json!([{ "id": "forge-47.2.0", "primary": true }]),
        serde_json::json!([
            { "projectID": 222, "fileID": 333, "required": true },
            { "projectID": 111, "fileID": 444, "required": false }
        ]),
        "overrides",
    );
    let bytes = zip_bytes(&[
        (MANIFEST_FILE, manifest.as_slice()),
        ("overrides/config/example.json", b"{\"a\":1}"),
    ]);
    let (pack, _staging) = import_bytes(bytes).await.expect("import");
    let resolved = finalize_with_resolution(pack);

    let exporter = CurseForgeExporter::new();
    let first = exporter
        .export(&resolved.resolved(), ExportOptions::default())
        .await
        .expect("export");
    let second = exporter
        .export(&resolved.resolved(), ExportOptions::default())
        .await
        .expect("export");
    let first_bytes = first.location.as_bytes().expect("bytes");
    let second_bytes = second.location.as_bytes().expect("bytes");
    assert_eq!(first_bytes, second_bytes, "exports must be byte-identical");

    let entries = zip_entries(first_bytes);
    assert!(entries.contains_key("manifest.json"));
    assert!(entries.contains_key("overrides/config/example.json"));

    let wire: serde_json::Value =
        serde_json::from_slice(entries.get("manifest.json").expect("manifest")).expect("json");
    assert_eq!(wire["manifestType"], MANIFEST_TYPE);
    assert_eq!(wire["manifestVersion"], 1);
    assert_eq!(wire["minecraft"]["version"], "1.20.1");
    assert_eq!(wire["minecraft"]["modLoaders"][0]["id"], "forge-47.2.0");
    assert_eq!(wire["minecraft"]["modLoaders"][0]["primary"], true);
    assert_eq!(wire["overrides"], "overrides");
    assert_eq!(wire["files"][0]["projectID"], 111);
    assert_eq!(wire["files"][0]["fileID"], 444);
    assert_eq!(wire["files"][0]["required"], false);
    assert_eq!(wire["files"][1]["projectID"], 222);
    assert!(first.is_lossless(), "common overrides and CF ids are exact");
}

#[tokio::test]
async fn non_curseforge_sources_are_blocking_losses() {
    let temp = tempfile::tempdir().expect("tempdir");
    let manifest = test_manifest();
    let pack = resolved_pack(
        temp.path(),
        vec![artifact(
            "direct",
            ArtifactSource::Direct {
                url: "https://example.org/direct.jar".to_owned(),
            },
            Side::Both,
            10,
            ArtifactHashes::from_sha256(sha256(b"direct")),
        )],
        pack_format_api::OverrideTrees::empty(temp.path()),
        Vec::new(),
    );
    assert_eq!(pack.manifest.id, manifest.id);

    let error = CurseForgeExporter::new()
        .export(&pack, ExportOptions::default())
        .await
        .expect_err("a direct-only pack cannot be exported");
    match error {
        FormatError::LossExceeded { report, .. } => {
            assert!(report.is_blocking());
            assert!(
                report.entries().iter().any(|entry| {
                    entry.level == LossLevel::Unsupported
                        && entry.reason.contains("project/file ids")
                }),
                "report should explain the missing ids"
            );
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn client_server_split_and_side_rules_need_a_decision() {
    let manifest = manifest_json(
        "Side Pack",
        "1.0.0",
        "1.20.1",
        serde_json::json!([{ "id": "fabric-0.15.0", "primary": true }]),
        serde_json::json!([{ "projectID": 5, "fileID": 6, "required": true }]),
        "overrides",
    );
    let bytes = zip_bytes(&[(MANIFEST_FILE, manifest.as_slice())]);
    let (pack, staging) = import_bytes(bytes).await.expect("import");
    let mut resolved = finalize_with_resolution(pack);
    resolved.lock.artifacts[0].side = Side::Client;

    let client_root = staging.path().join("client-layer");
    fs::create_dir_all(client_root.join("config")).expect("dir");
    fs::write(client_root.join("config/client.json"), b"{}").expect("write");
    resolved.overrides.client =
        read_override_tree(&client_root, &ArchiveLimits::default()).expect("tree");

    let exporter = CurseForgeExporter::new();
    let error = exporter
        .export(&resolved.resolved(), ExportOptions::strict())
        .await
        .expect_err("strict export rejects side loss");
    match error {
        FormatError::LossExceeded { report, .. } => {
            assert!(
                report
                    .entries()
                    .iter()
                    .any(|entry| entry.field.as_deref() == Some("overrides.client"))
            );
            assert!(report.entries().iter().any(|entry| {
                entry.level == LossLevel::NeedsUserDecision
                    && entry.reason.contains("client/server side model")
            }));
        }
        other => panic!("unexpected error: {other:?}"),
    }

    let permissive = exporter
        .export(&resolved.resolved(), ExportOptions::default())
        .await
        .expect("permissive export continues with a loss report");
    assert!(permissive.loss_report.is_loss());
    let entries = zip_entries(permissive.location.as_bytes().expect("bytes"));
    assert!(entries.contains_key("manifest.json"));
    assert!(
        !entries.contains_key("overrides/config/client.json"),
        "client-only overrides must not be silently merged into common"
    );
}

#[tokio::test]
async fn embedded_bytes_need_explicit_redistribution_permission() {
    let temp = tempfile::tempdir().expect("tempdir");
    let content = b"embedded bytes";
    fs::create_dir_all(temp.path().join("files")).expect("dir");
    fs::write(temp.path().join("files/embedded.jar"), content).expect("write");
    let embedded = EmbeddedFile {
        path: "files/embedded.jar".to_owned(),
        size: content.len() as u64,
        hashes: ArtifactHashes::from_sha256(sha256(content)),
        artifact_id: Some(pack_core::ArtifactId::new("embedded").expect("id")),
    };
    let pack = resolved_pack(
        temp.path(),
        vec![artifact(
            "embedded",
            ArtifactSource::Embedded {
                path: "files/embedded.jar".to_owned(),
            },
            Side::Both,
            content.len() as u64,
            ArtifactHashes::from_sha256(sha256(content)),
        )],
        pack_format_api::OverrideTrees::empty(temp.path()),
        vec![embedded],
    );

    let denied = ExportOptions {
        include_embedded: false,
        ..ExportOptions::default()
    };
    let error = CurseForgeExporter::new()
        .export(&pack, denied)
        .await
        .expect_err("no redistribution permission");
    match error {
        FormatError::LossExceeded { report, .. } => {
            assert!(
                report
                    .entries()
                    .iter()
                    .any(|entry| entry.level == LossLevel::DistributionBlocked)
            );
        }
        other => panic!("unexpected error: {other:?}"),
    }

    let exported = CurseForgeExporter::new()
        .export(&pack, ExportOptions::default())
        .await
        .expect("allowed export");
    let entries = zip_entries(exported.location.as_bytes().expect("bytes"));
    assert_eq!(
        entries
            .get("overrides/mods/embedded.jar")
            .map(Vec::as_slice),
        Some(content.as_slice())
    );
}

#[tokio::test]
async fn malicious_zip_is_rejected_by_the_security_gate() {
    let manifest = manifest_json(
        "Evil",
        "1.0.0",
        "1.20.1",
        serde_json::json!([]),
        serde_json::json!([]),
        "overrides",
    );
    let bytes = zip_bytes(&[
        (MANIFEST_FILE, manifest.as_slice()),
        ("../escape.txt", b"owned"),
    ]);
    let staging = tempfile::tempdir().expect("staging");
    let input = ImportInput::bytes("evil.zip", bytes).with_staging_dir(staging.path());
    let error = CurseForgeImporter::new()
        .import(&input)
        .await
        .expect_err("zip slip");
    assert_eq!(error.code(), "security");
}

#[tokio::test]
async fn nested_manifest_is_not_a_curseforge_pack() {
    let manifest = manifest_json(
        "Nested",
        "1.0.0",
        "1.20.1",
        serde_json::json!([]),
        serde_json::json!([]),
        "overrides",
    );
    let bytes = zip_bytes(&[("sub/manifest.json", manifest.as_slice())]);
    let detection = CurseForgeImporter::new()
        .detect(&ImportInput::bytes("nested.zip", bytes))
        .await
        .expect("detect");
    assert_eq!(detection.format, FormatKind::Unknown);
    assert_eq!(detection.confidence, 0.0);
    assert!(detection.evidence("marker.nested").is_some());
}

#[tokio::test]
async fn malformed_manifests_produce_typed_errors() {
    let cases: Vec<(serde_json::Value, &str)> = vec![
        (
            serde_json::json!({
                "minecraft": {"version": "1.20.1"},
                "manifestType": "somethingElse",
                "manifestVersion": 1,
                "name": "Bad",
                "version": "1.0.0"
            }),
            "invalid_input",
        ),
        (
            serde_json::json!({
                "minecraft": {"version": "1.20.1"},
                "manifestType": MANIFEST_TYPE,
                "manifestVersion": 2,
                "name": "Bad",
                "version": "1.0.0"
            }),
            "invalid_input",
        ),
        (
            serde_json::json!({
                "minecraft": {},
                "manifestType": MANIFEST_TYPE,
                "manifestVersion": 1,
                "name": "Bad",
                "version": "1.0.0"
            }),
            "json",
        ),
        (
            serde_json::json!({
                "minecraft": {"version": "1.20.1", "modLoaders": [{"id": "rift-1.0", "primary": true}]},
                "manifestType": MANIFEST_TYPE,
                "manifestVersion": 1,
                "name": "Bad",
                "version": "1.0.0"
            }),
            "unknown_required_feature",
        ),
        (
            serde_json::json!({
                "minecraft": {"version": "1.20.1"},
                "manifestType": MANIFEST_TYPE,
                "manifestVersion": 1,
                "name": "Bad",
                "version": "1.0.0",
                "files": [
                    {"projectID": 1, "fileID": 2},
                    {"projectID": 1, "fileID": 2}
                ]
            }),
            "invalid_input",
        ),
        (
            serde_json::json!({
                "minecraft": {"version": "1.20.1"},
                "manifestType": MANIFEST_TYPE,
                "manifestVersion": 1,
                "name": "Bad",
                "version": "1.0.0",
                "files": [{"projectID": 0, "fileID": 2}]
            }),
            "invalid_id",
        ),
        (
            serde_json::json!({
                "minecraft": {"version": "1.20.1"},
                "manifestType": MANIFEST_TYPE,
                "manifestVersion": 1,
                "name": "Bad",
                "version": "1.0.0",
                "overrides": "../escape"
            }),
            "unsafe_path",
        ),
    ];

    for (wire, expected) in cases {
        let bytes = zip_bytes(&[(MANIFEST_FILE, wire.to_string().as_bytes())]);
        let staging = tempfile::tempdir().expect("staging");
        let input = ImportInput::bytes("bad.zip", bytes).with_staging_dir(staging.path());
        let error = CurseForgeImporter::new()
            .import(&input)
            .await
            .expect_err("bad manifest");
        assert_eq!(error.code(), expected, "{wire}");
    }
}

#[tokio::test]
async fn roundtrips_through_export_and_reimport() {
    let manifest = manifest_json(
        "Roundtrip Pack",
        "2.3.4",
        "1.20.1",
        serde_json::json!([{ "id": "neoforge-21.1.80", "primary": true }]),
        serde_json::json!([
            { "projectID": 900, "fileID": 901, "required": true },
            { "projectID": 902, "fileID": 903, "required": false }
        ]),
        "overrides",
    );
    let bytes = zip_bytes(&[
        (MANIFEST_FILE, manifest.as_slice()),
        ("overrides/config/roundtrip.json", b"{\"x\":true}"),
    ]);
    let (pack, _staging) = import_bytes(bytes).await.expect("import");
    let original_ids: Vec<_> = pack
        .lock
        .artifacts
        .iter()
        .map(|artifact| artifact.source.clone())
        .collect();
    let original_override_paths: Vec<_> = pack
        .overrides
        .common
        .files
        .iter()
        .map(|file| file.path.clone())
        .collect();

    let resolved = finalize_with_resolution(pack);
    let exported = CurseForgeExporter::new()
        .export(&resolved.resolved(), ExportOptions::default())
        .await
        .expect("export");
    let exported_bytes = exported.location.as_bytes().expect("bytes").to_vec();

    let (again, _staging) = import_bytes(exported_bytes).await.expect("reimport");
    assert_eq!(again.manifest.name, "Roundtrip Pack");
    assert_eq!(again.manifest.version, Version::new(2, 3, 4));
    assert_eq!(
        again.manifest.loader,
        Some(LoaderRef::new(LoaderType::NeoForge, "21.1.80"))
    );
    let ids: Vec<_> = again
        .lock
        .artifacts
        .iter()
        .map(|artifact| artifact.source.clone())
        .collect();
    assert_eq!(ids, original_ids);
    let required: Vec<_> = again
        .lock
        .artifacts
        .iter()
        .map(|artifact| artifact.required)
        .collect();
    assert_eq!(required, vec![true, false]);
    let override_paths: Vec<_> = again
        .overrides
        .common
        .files
        .iter()
        .map(|file| file.path.clone())
        .collect();
    assert_eq!(override_paths, original_override_paths);
}

#[tokio::test]
async fn export_requires_a_final_lock() {
    let manifest = manifest_json(
        "Draft",
        "1.0.0",
        "1.20.1",
        serde_json::json!([]),
        serde_json::json!([{ "projectID": 1, "fileID": 2 }]),
        "overrides",
    );
    let bytes = zip_bytes(&[(MANIFEST_FILE, manifest.as_slice())]);
    let (pack, _staging) = import_bytes(bytes).await.expect("import");
    let error = CurseForgeExporter::new()
        .export(&pack.resolved(), ExportOptions::default())
        .await
        .expect_err("draft cannot be exported");
    assert_eq!(error.code(), "unsupported");
}

#[tokio::test]
async fn directory_export_matches_the_archive_payload() {
    let manifest = manifest_json(
        "Dir Export",
        "1.0.0",
        "1.20.1",
        serde_json::json!([{ "id": "fabric-0.15.0", "primary": true }]),
        serde_json::json!([{ "projectID": 1, "fileID": 2 }]),
        "overrides",
    );
    let bytes = zip_bytes(&[(MANIFEST_FILE, manifest.as_slice())]);
    let (pack, _staging) = import_bytes(bytes).await.expect("import");
    let resolved = finalize_with_resolution(pack);

    let out = tempfile::tempdir().expect("out");
    let options = ExportOptions::default().into_directory(out.path());
    let artifact = CurseForgeExporter::new()
        .export(&resolved.resolved(), options)
        .await
        .expect("export");
    match &artifact.location {
        ExportLocation::Directory(path) => {
            let text = fs::read_to_string(path.join(MANIFEST_FILE)).expect("manifest");
            assert!(text.contains(MANIFEST_TYPE));
        }
        ExportLocation::Bytes(_) => panic!("expected a directory"),
    }
}
