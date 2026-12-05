//! End-to-end tests for `.mrpack`: detection, import, draft finalization, export
//! round-trip, hostile archives and loss policy.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Cursor, Read, Write};
use std::path::Path;

use launcher_utils::{HashAlgorithm, hash_reader};
use pack_core::{
    Artifact, ArtifactHashes, ArtifactId, ArtifactKind, ArtifactSource, Dependency, DependencyId,
    DependencyKind, DependencyOrigin, DependencyRelation, EnvironmentMatrix, EnvironmentSupport,
    GameRef, Links, LoaderType, LockStage, LockedPack, LockedRuntime, OverrideLayout, OverrideSet,
    PackLock, PackManifest, Side, validation,
};
use pack_format_api::{
    ExportOptions, FormatError, FormatKind, ImportInput, LossLevel, NormalizedPack, PackExporter,
    PackImporter, ResolvedPack, TargetSide,
};
use pack_format_modrinth::{ModrinthExporter, ModrinthImporter};
use semver::Version;
use serde_json::json;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipWriter};

fn digest(algorithm: HashAlgorithm, bytes: &[u8]) -> String {
    hash_reader(algorithm, Cursor::new(bytes)).expect("hash")
}

fn sha1(bytes: &[u8]) -> String {
    digest(HashAlgorithm::Sha1, bytes)
}

fn sha512(bytes: &[u8]) -> String {
    digest(HashAlgorithm::Sha512, bytes)
}

fn sha256(bytes: &[u8]) -> String {
    digest(HashAlgorithm::Sha256, bytes)
}

fn zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .last_modified_time(DateTime::default());
    for (name, bytes) in entries {
        writer.start_file(*name, options).expect("start entry");
        writer.write_all(bytes).expect("write entry");
    }
    writer.finish().expect("finish zip").into_inner()
}

fn index_bytes(files: serde_json::Value, dependencies: serde_json::Value) -> Vec<u8> {
    let value = json!({
        "formatVersion": 1,
        "game": "minecraft",
        "versionId": "1.2.3",
        "name": "Test Pack",
        "summary": "A fixture pack",
        "files": files,
        "dependencies": dependencies,
    });
    serde_json::to_vec_pretty(&value).expect("index json")
}

fn external_file(path: &str, client: &str, server: &str, url: &str) -> serde_json::Value {
    let bytes = format!("bytes for {path}");
    json!({
        "path": path,
        "hashes": { "sha1": sha1(bytes.as_bytes()), "sha512": sha512(bytes.as_bytes()) },
        "env": { "client": client, "server": server },
        "downloads": [url],
        "fileSize": bytes.len(),
    })
}

fn fixture_index() -> Vec<u8> {
    index_bytes(
        json!([
            external_file(
                "mods/sodium.jar",
                "required",
                "unsupported",
                "https://cdn.modrinth.com/data/AANobbMI/versions/x/sodium.jar",
            ),
            external_file(
                "config/example.json",
                "optional",
                "required",
                "https://cdn.example.org/config/example.json",
            ),
        ]),
        json!({ "minecraft": "1.21.1", "fabric-loader": "0.16.9" }),
    )
}

fn fixture_mrpack() -> Vec<u8> {
    mrpack(
        &fixture_index(),
        &[
            ("overrides/config/settings.json", b"{\"a\":1}\n"),
            ("client-overrides/options.txt", b"fov:90\n"),
            ("server-overrides/server.properties", b"online-mode=false\n"),
        ],
    )
}

fn mrpack(index: &[u8], overrides: &[(&str, &[u8])]) -> Vec<u8> {
    let mut entries: Vec<(&str, &[u8])> = vec![("modrinth.index.json", index)];
    entries.extend_from_slice(overrides);
    zip_bytes(&entries)
}

async fn import(bytes: Vec<u8>, staging: &Path) -> Result<NormalizedPack, FormatError> {
    ModrinthImporter::new()
        .import(&ImportInput::bytes("fixture.mrpack", bytes).with_staging_dir(staging))
        .await
}

fn artifact<'a>(pack: &'a NormalizedPack, target: &str) -> &'a Artifact {
    pack.lock
        .artifacts
        .iter()
        .find(|artifact| artifact.target == target)
        .unwrap_or_else(|| panic!("missing artifact {target}"))
}

fn computed_hashes(pack: &NormalizedPack) -> BTreeMap<String, String> {
    pack.lock
        .artifacts
        .iter()
        .map(|artifact| {
            (
                artifact.id.to_string(),
                sha256(format!("downloaded {}", artifact.target).as_bytes()),
            )
        })
        .collect()
}

fn finalized(pack: NormalizedPack) -> (NormalizedPack, PackLock) {
    let hashes = computed_hashes(&pack);
    let lock = pack_core::finalize_lock(&pack.lock, &hashes).expect("finalize");
    (pack, lock)
}

#[tokio::test]
async fn detection_finds_a_root_index_and_reports_evidence() {
    let importer = ModrinthImporter::new();
    let detected = importer
        .detect(&ImportInput::bytes("fixture.mrpack", fixture_mrpack()))
        .await
        .expect("detect");
    assert_eq!(detected.format, FormatKind::Modrinth);
    assert!(detected.is_confident(), "{}", detected.confidence);
    assert!(detected.evidence("marker.present").is_some());
    assert!(detected.evidence("index.parses").is_some());
    assert!(detected.evidence("index.format_version").is_some());
    assert!(detected.evidence("index.game").is_some());
}

#[tokio::test]
async fn nested_index_is_not_a_mrpack() {
    let archive = zip_bytes(&[
        ("sub/modrinth.index.json", fixture_index().as_slice()),
        ("sub/modrinth.index.json.bak", b"{}"),
    ]);
    let detected = ModrinthImporter::new()
        .detect(&ImportInput::bytes("nested.mrpack", archive))
        .await
        .expect("detect");
    assert_eq!(detected.format, FormatKind::Unknown);
    assert!(detected.evidence("marker.nested").is_some());
}

#[tokio::test]
async fn unsupported_format_version_is_not_confident() {
    let index = index_bytes(json!([]), json!({ "minecraft": "1.21.1" }));
    let text = String::from_utf8(index)
        .expect("utf8")
        .replace("\"formatVersion\": 1", "\"formatVersion\": 2");
    let archive = mrpack(text.as_bytes(), &[]);
    let detected = ModrinthImporter::new()
        .detect(&ImportInput::bytes("future.mrpack", archive))
        .await
        .expect("detect");
    assert_eq!(detected.format, FormatKind::Unknown);
    assert!(
        detected
            .evidence
            .iter()
            .any(|item| item.code == "index.format_version.unsupported")
    );
}

#[tokio::test]
async fn import_produces_a_draft_lock_with_external_hashes() {
    let staging = tempfile::tempdir().expect("staging");
    let pack = import(fixture_mrpack(), staging.path())
        .await
        .expect("import");

    assert_eq!(pack.lock.stage, LockStage::Draft);
    assert!(pack.manifest.id.as_str().starts_with("modrinth."));
    assert_eq!(pack.manifest.version, Version::new(1, 2, 3));
    assert_eq!(pack.manifest.game.version, "1.21.1");
    assert_eq!(
        pack.manifest.loader.as_ref().expect("loader").loader_type,
        LoaderType::Fabric
    );
    assert_eq!(pack.lock.artifacts.len(), 2);
    assert_eq!(pack.manifest.dependencies.len(), 2);

    let sodium = artifact(&pack, "mods/sodium.jar");
    assert!(sodium.hashes.sha256.is_none(), "draft has no sha256 yet");
    assert!(sodium.hashes.sha1.is_some());
    assert!(sodium.hashes.sha512.is_some());
    assert_eq!(sodium.side, Side::Client);
    assert!(matches!(sodium.source, ArtifactSource::Direct { .. }));

    // overrides are materialized and already carry sha256
    assert_eq!(pack.overrides.common.files.len(), 1);
    assert_eq!(pack.overrides.client.files.len(), 1);
    assert_eq!(pack.overrides.server.files.len(), 1);
    assert!(pack.overrides.common.files[0].sha256().is_some());
    validation::validate_lock(&pack.lock).expect("draft is valid");
    assert_eq!(pack.manifest.overrides.common, "overrides");
}

#[tokio::test]
async fn every_env_combination_maps_to_the_side_matrix() {
    let combos = [
        ("mods/req-req.jar", "required", "required"),
        ("mods/req-opt.jar", "required", "optional"),
        ("mods/req-uns.jar", "required", "unsupported"),
        ("mods/opt-req.jar", "optional", "required"),
        ("mods/opt-opt.jar", "optional", "optional"),
        ("mods/opt-uns.jar", "optional", "unsupported"),
        ("mods/uns-req.jar", "unsupported", "required"),
        ("mods/uns-opt.jar", "unsupported", "optional"),
    ];
    let files: Vec<_> = combos
        .iter()
        .map(|(path, client, server)| {
            external_file(path, client, server, "https://cdn.example.org/file.jar")
        })
        .collect();
    let index = index_bytes(json!(files), json!({ "minecraft": "1.21.1" }));
    let staging = tempfile::tempdir().expect("staging");
    let pack = import(mrpack(&index, &[]), staging.path())
        .await
        .expect("import");

    let optional = |client: EnvironmentSupport, server: EnvironmentSupport| {
        Side::Optional(EnvironmentMatrix::new(client, server))
    };
    assert_eq!(artifact(&pack, "mods/req-req.jar").side, Side::Both);
    assert_eq!(
        artifact(&pack, "mods/req-opt.jar").side,
        optional(EnvironmentSupport::Required, EnvironmentSupport::Optional)
    );
    assert_eq!(artifact(&pack, "mods/req-uns.jar").side, Side::Client);
    assert_eq!(
        artifact(&pack, "mods/opt-req.jar").side,
        optional(EnvironmentSupport::Optional, EnvironmentSupport::Required)
    );
    assert_eq!(
        artifact(&pack, "mods/opt-opt.jar").side,
        optional(EnvironmentSupport::Optional, EnvironmentSupport::Optional)
    );
    assert_eq!(
        artifact(&pack, "mods/opt-uns.jar").side,
        optional(
            EnvironmentSupport::Optional,
            EnvironmentSupport::Unsupported
        )
    );
    assert_eq!(artifact(&pack, "mods/uns-req.jar").side, Side::Server);
    assert_eq!(
        artifact(&pack, "mods/uns-opt.jar").side,
        optional(
            EnvironmentSupport::Unsupported,
            EnvironmentSupport::Optional
        )
    );
}

#[tokio::test]
async fn both_sides_unsupported_is_rejected() {
    let index = index_bytes(
        json!([external_file(
            "mods/never.jar",
            "unsupported",
            "unsupported",
            "https://cdn.example.org/never.jar"
        )]),
        json!({ "minecraft": "1.21.1" }),
    );
    let staging = tempfile::tempdir().expect("staging");
    let error = import(mrpack(&index, &[]), staging.path())
        .await
        .expect_err("uninstallable file");
    assert_eq!(error.code(), "side_inconsistent");
}

#[tokio::test]
async fn finalize_fills_sha256_and_validates() {
    let staging = tempfile::tempdir().expect("staging");
    let pack = import(fixture_mrpack(), staging.path())
        .await
        .expect("import");
    let (_, lock) = finalized(pack);
    assert_eq!(lock.stage, LockStage::Final);
    for artifact in &lock.artifacts {
        assert!(artifact.hashes.sha256.is_some());
    }
    validation::validate_lock(&lock).expect("final is valid");
}

#[tokio::test]
async fn missing_or_malformed_hashes_are_typed() {
    for (hashes, expected) in [
        (json!({ "sha512": sha512(b"x") }), "missing_hash"),
        (json!({ "sha1": sha1(b"x") }), "missing_hash"),
        (
            json!({ "sha1": "abc", "sha512": sha512(b"x") }),
            "invalid_hash",
        ),
    ] {
        let file = json!({
            "path": "mods/a.jar",
            "hashes": hashes,
            "downloads": ["https://cdn.example.org/a.jar"],
            "fileSize": 10,
        });
        let index = index_bytes(json!([file]), json!({ "minecraft": "1.21.1" }));
        let staging = tempfile::tempdir().expect("staging");
        let error = import(mrpack(&index, &[]), staging.path())
            .await
            .expect_err("bad hashes");
        assert_eq!(error.code(), expected);
    }
}

#[tokio::test]
async fn insecure_download_url_is_rejected() {
    let index = index_bytes(
        json!([external_file(
            "mods/a.jar",
            "required",
            "required",
            "http://cdn.example.org/a.jar"
        )]),
        json!({ "minecraft": "1.21.1" }),
    );
    let staging = tempfile::tempdir().expect("staging");
    let error = import(mrpack(&index, &[]), staging.path())
        .await
        .expect_err("http");
    assert_eq!(error.code(), "invalid_url");
}

#[tokio::test]
async fn traversal_and_duplicate_targets_are_rejected() {
    let traversing = index_bytes(
        json!([external_file(
            "mods/a.jar",
            "required",
            "required",
            "https://cdn.example.org/a.jar"
        )]),
        json!({ "minecraft": "1.21.1" }),
    );
    let traversing = String::from_utf8(traversing)
        .expect("utf8")
        .replace("mods/a.jar", "../escape.jar");
    let staging = tempfile::tempdir().expect("staging");
    let error = import(mrpack(traversing.as_bytes(), &[]), staging.path())
        .await
        .expect_err("traversal");
    assert_eq!(error.code(), "unsafe_path");

    let duplicate = index_bytes(
        json!([
            external_file(
                "mods/A.jar",
                "required",
                "required",
                "https://cdn.example.org/a.jar"
            ),
            external_file(
                "mods/a.jar",
                "required",
                "required",
                "https://cdn.example.org/b.jar"
            ),
        ]),
        json!({ "minecraft": "1.21.1" }),
    );
    let staging = tempfile::tempdir().expect("staging");
    let error = import(mrpack(&duplicate, &[]), staging.path())
        .await
        .expect_err("duplicate targets");
    assert_eq!(error.code(), "duplicate_target");
}

#[tokio::test]
async fn hostile_archives_are_rejected_by_the_zip_gate() {
    let index = fixture_index();
    let mut entries: Vec<(&str, &[u8])> = vec![("modrinth.index.json", index.as_slice())];
    entries.push(("../evil.txt", b"boom".as_slice()));
    let staging = tempfile::tempdir().expect("staging");
    let error = import(zip_bytes(&entries), staging.path())
        .await
        .expect_err("traversal entry");
    assert_eq!(error.code(), "security");

    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = ZipWriter::new(&mut cursor);
        let options = SimpleFileOptions::default();
        writer
            .start_file("modrinth.index.json", options)
            .expect("index");
        writer.write_all(&fixture_index()).expect("index body");
        writer
            .add_symlink("mods/link", "../../outside", options)
            .expect("symlink");
        writer.finish().expect("finish");
    }
    let staging = tempfile::tempdir().expect("staging");
    let error = import(cursor.into_inner(), staging.path())
        .await
        .expect_err("symlink entry");
    assert_eq!(error.code(), "security");
}

#[tokio::test]
async fn export_requires_a_final_lock() {
    let staging = tempfile::tempdir().expect("staging");
    let pack = import(fixture_mrpack(), staging.path())
        .await
        .expect("import");
    let error = ModrinthExporter::new()
        .export(&pack.resolved(), ExportOptions::default())
        .await
        .expect_err("draft cannot be exported");
    assert_eq!(error.code(), "unsupported");
}

#[tokio::test]
async fn export_roundtrip_is_semantically_equal() {
    let staging = tempfile::tempdir().expect("staging");
    let pack = import(fixture_mrpack(), staging.path())
        .await
        .expect("import");
    let (pack, lock) = finalized(pack);
    let hashes = computed_hashes(&pack);

    let mut resolved = pack.resolved();
    resolved.lock = lock.clone();
    let artifact = ModrinthExporter::new()
        .export(&resolved, ExportOptions::default())
        .await
        .expect("export");
    assert_eq!(artifact.format, FormatKind::Modrinth);
    assert!(
        artifact.is_lossless(),
        "{:?}",
        artifact.loss_report.entries()
    );

    let bytes = artifact.location.as_bytes().expect("bytes").to_vec();
    let archive = zip::ZipArchive::new(Cursor::new(bytes.clone())).expect("zip");
    let names: Vec<String> = archive
        .file_names()
        .map(|name| name.expect("entry name").into_owned())
        .collect();
    assert!(names.iter().any(|name| name == "modrinth.index.json"));
    assert!(
        names
            .iter()
            .any(|name| name == "overrides/config/settings.json")
    );
    assert!(
        names
            .iter()
            .any(|name| name == "client-overrides/options.txt")
    );
    assert!(
        names
            .iter()
            .any(|name| name == "server-overrides/server.properties")
    );

    let mut archive = zip::ZipArchive::new(Cursor::new(bytes.clone())).expect("zip");
    let mut index_text = String::new();
    archive
        .by_name("modrinth.index.json")
        .expect("index")
        .read_to_string(&mut index_text)
        .expect("read index");
    let index: serde_json::Value = serde_json::from_str(&index_text).expect("parse index");
    assert_eq!(index["formatVersion"], 1);
    assert_eq!(index["game"], "minecraft");
    assert_eq!(index["dependencies"]["minecraft"], "1.21.1");
    assert_eq!(index["dependencies"]["fabric-loader"], "0.16.9");
    assert_eq!(index["files"].as_array().expect("files").len(), 2);

    let staging = tempfile::tempdir().expect("staging");
    let second = import(bytes, staging.path()).await.expect("re-import");
    let second_lock = pack_core::finalize_lock(&second.lock, &hashes).expect("refinalize");
    assert_eq!(second_lock, lock);
    assert_eq!(
        pack_core::digest::compute(&second_lock).expect("digest"),
        pack_core::digest::compute(&lock).expect("digest")
    );
}

#[tokio::test]
async fn repeated_exports_are_byte_identical() {
    let staging = tempfile::tempdir().expect("staging");
    let pack = import(fixture_mrpack(), staging.path())
        .await
        .expect("import");
    let (pack, lock) = finalized(pack);
    let mut resolved = pack.resolved();
    resolved.lock = lock;

    let exporter = ModrinthExporter::new();
    let first = exporter
        .export(&resolved, ExportOptions::default())
        .await
        .expect("export one");
    let second = exporter
        .export(&resolved, ExportOptions::default())
        .await
        .expect("export two");
    assert_eq!(first.location.as_bytes(), second.location.as_bytes());
}

fn embedded_pack(root: &Path) -> ResolvedPack {
    let bytes = b"embedded config bytes\n";
    fs::create_dir_all(root.join("files")).expect("files dir");
    fs::write(root.join("files/foo.json"), bytes).expect("embedded file");

    let manifest = PackManifest {
        schema_version: 1,
        id: "com.example.embedded".parse().expect("id"),
        name: "Embedded".to_owned(),
        version: Version::new(1, 0, 0),
        summary: None,
        description: None,
        authors: Vec::new(),
        license: None,
        links: Links::default(),
        game: GameRef::minecraft("1.21.1"),
        loader: None,
        java: None,
        distribution: pack_core::Distribution::default(),
        requires: Vec::new(),
        dependencies: vec![Dependency {
            id: DependencyId::new("foo").expect("id"),
            kind: DependencyKind::File,
            origin: DependencyOrigin::Embedded {
                path: "files/foo.json".to_owned(),
            },
            version: None,
            target: "config/foo.json".to_owned(),
            side: Side::Both,
            relation: DependencyRelation::Required,
            size: None,
            hashes: ArtifactHashes::default(),
        }],
        overrides: OverrideLayout::default(),
        icon: None,
        screenshots: Vec::new(),
    };
    let lock = PackLock {
        schema_version: 1,
        stage: LockStage::Final,
        pack: LockedPack {
            id: "com.example.embedded".parse().expect("id"),
            version: Version::new(1, 0, 0),
        },
        runtime: LockedRuntime {
            game: GameRef::minecraft("1.21.1"),
            loader: None,
            java: None,
        },
        artifacts: vec![Artifact {
            id: ArtifactId::new("foo").expect("id"),
            kind: ArtifactKind::File,
            target: "config/foo.json".to_owned(),
            side: Side::Both,
            required: true,
            size: bytes.len() as u64,
            hashes: ArtifactHashes::from_sha256(sha256(bytes)),
            source: ArtifactSource::Embedded {
                path: "files/foo.json".to_owned(),
            },
            metadata: None,
        }],
        overrides: OverrideSet::default(),
        release: None,
    };
    ResolvedPack {
        manifest,
        lock,
        overrides: pack_format_api::OverrideTrees::empty(root.join("overrides")),
        embedded: vec![pack_format_api::EmbeddedFile {
            path: "files/foo.json".to_owned(),
            size: bytes.len() as u64,
            hashes: ArtifactHashes::from_sha256(sha256(bytes)),
            artifact_id: Some(ArtifactId::new("foo").expect("id")),
        }],
        repository_files: Vec::new(),
        content_root: root.to_path_buf(),
    }
}

#[tokio::test]
async fn embedded_artifacts_need_redistribution_permission() {
    let temp = tempfile::tempdir().expect("tempdir");
    let pack = embedded_pack(temp.path());
    let exporter = ModrinthExporter::new();

    let artifact = exporter
        .export(&pack, ExportOptions::default())
        .await
        .expect("permissive export");
    let bytes = artifact.location.as_bytes().expect("bytes").to_vec();
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).expect("zip");
    assert!(archive.by_name("overrides/config/foo.json").is_ok());

    let options = ExportOptions {
        include_embedded: false,
        ..ExportOptions::default()
    };
    let error = exporter
        .export(&pack, options)
        .await
        .expect_err("embedded cannot be dropped");
    assert_eq!(error.code(), "loss_exceeded");
    match error {
        FormatError::LossExceeded { report, .. } => {
            assert_eq!(report.level(), LossLevel::DistributionBlocked);
            assert!(report.is_blocking());
        }
        other => panic!("unexpected error: {other}"),
    }
}

fn direct_pack(root: &Path, url: &str) -> ResolvedPack {
    let bytes = b"remote jar bytes\n";
    let artifact_id = ArtifactId::new("remote").expect("id");
    let manifest = PackManifest {
        schema_version: 1,
        id: "com.example.direct".parse().expect("id"),
        name: "Direct".to_owned(),
        version: Version::new(1, 0, 0),
        summary: None,
        description: None,
        authors: vec!["Someone".to_owned()],
        license: Some("MIT".to_owned()),
        links: Links::default(),
        game: GameRef::minecraft("1.21.1"),
        loader: None,
        java: None,
        distribution: pack_core::Distribution::default(),
        requires: Vec::new(),
        dependencies: vec![Dependency {
            id: DependencyId::new("remote").expect("id"),
            kind: DependencyKind::Mod,
            origin: DependencyOrigin::Direct {
                url: url.to_owned(),
            },
            version: None,
            target: "mods/remote.jar".to_owned(),
            side: Side::Both,
            relation: DependencyRelation::Required,
            size: None,
            hashes: ArtifactHashes::default(),
        }],
        overrides: OverrideLayout::default(),
        icon: None,
        screenshots: Vec::new(),
    };
    let lock = PackLock {
        schema_version: 1,
        stage: LockStage::Final,
        pack: LockedPack {
            id: "com.example.direct".parse().expect("id"),
            version: Version::new(1, 0, 0),
        },
        runtime: LockedRuntime {
            game: GameRef::minecraft("1.21.1"),
            loader: None,
            java: None,
        },
        artifacts: vec![Artifact {
            id: artifact_id,
            kind: ArtifactKind::Mod,
            target: "mods/remote.jar".to_owned(),
            side: Side::Both,
            required: true,
            size: bytes.len() as u64,
            hashes: ArtifactHashes {
                sha256: Some(sha256(bytes)),
                sha1: Some(sha1(bytes)),
                sha512: Some(sha512(bytes)),
            },
            source: ArtifactSource::Direct {
                url: url.to_owned(),
            },
            metadata: None,
        }],
        overrides: OverrideSet::default(),
        release: None,
    };
    validation::validate_manifest(&manifest).expect("manifest");
    validation::validate_lock(&lock).expect("lock");
    validation::validate_pair(&manifest, &lock).expect("pair");
    ResolvedPack {
        manifest,
        lock,
        overrides: pack_format_api::OverrideTrees::empty(root.join("overrides")),
        embedded: Vec::new(),
        repository_files: Vec::new(),
        content_root: root.to_path_buf(),
    }
}

#[tokio::test]
async fn metadata_losses_are_reported_and_fail_on_loss_is_honored() {
    let temp = tempfile::tempdir().expect("tempdir");
    let pack = direct_pack(temp.path(), "https://cdn.example.org/remote.jar");
    let exporter = ModrinthExporter::new();

    let artifact = exporter
        .export(&pack, ExportOptions::default())
        .await
        .expect("permissive export");
    assert_eq!(artifact.loss_report.level(), LossLevel::NeedsUserDecision);
    assert!(!artifact.is_lossless());
    assert!(
        artifact
            .loss_report
            .entries()
            .iter()
            .any(|entry| entry.field.as_deref() == Some("authors"))
    );

    let error = exporter
        .export(&pack, ExportOptions::strict())
        .await
        .expect_err("strict export rejects metadata loss");
    assert_eq!(error.code(), "loss_exceeded");
}

#[tokio::test]
async fn credential_download_urls_are_refused() {
    let temp = tempfile::tempdir().expect("tempdir");
    // build a valid pack first, then inject the credential URL the way a hostile
    // or careless lock would carry it; validation refuses it at the gate
    let mut pack = direct_pack(temp.path(), "https://cdn.example.org/remote.jar");
    let credentialed = "https://user:password@cdn.example.org/remote.jar";
    pack.lock.artifacts[0].source = ArtifactSource::Direct {
        url: credentialed.to_owned(),
    };
    let error = ModrinthExporter::new()
        .export(&pack, ExportOptions::default())
        .await
        .expect_err("credentials");
    assert_eq!(error.code(), "embedded_credentials");
}

#[tokio::test]
async fn target_side_filtering_is_reported() {
    let staging = tempfile::tempdir().expect("staging");
    let pack = import(fixture_mrpack(), staging.path())
        .await
        .expect("import");
    let (pack, lock) = finalized(pack);
    let mut resolved = pack.resolved();
    resolved.lock = lock;

    let artifact = ModrinthExporter::new()
        .export(
            &resolved,
            ExportOptions {
                target_side: TargetSide::Client,
                ..ExportOptions::default()
            },
        )
        .await
        .expect("client export");
    assert!(
        artifact
            .loss_report
            .entries()
            .iter()
            .any(|entry| entry.field.as_deref() == Some("target_side"))
    );

    let bytes = artifact.location.as_bytes().expect("bytes").to_vec();
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).expect("zip");
    assert!(archive.by_name("client-overrides/options.txt").is_ok());
    assert!(
        archive
            .by_name("server-overrides/server.properties")
            .is_err()
    );
}
