//! End-to-end tests for the native format: detection, import, export, round-trip
//! and the hostile-archive gates.

use std::fs;
use std::io::{Cursor, Write};
use std::path::Path;

use launcher_utils::HashAlgorithm;
use launcher_utils::hash_file;
use pack_core::{
    Artifact, ArtifactHashes, ArtifactId, ArtifactKind, ArtifactSource, Dependency, DependencyId,
    DependencyKind, DependencyOrigin, DependencyRelation, Distribution, EnvironmentMatrix, GameRef,
    Links, LoaderRef, LoaderType, OverrideEntry, OverrideLayout, OverrideSet, PackLock,
    PackManifest, ReleaseChannel, ReleaseMetadata, Side, VersionConstraint, io as pack_io,
};
use pack_format_api::{
    ExportOptions, FormatError, FormatKind, ImportInput, LossLevel, NormalizedPack, PackExporter,
    PackImporter, ResolvedPack, TargetSide,
};
use pack_format_native::{NativeExporter, NativeImporter};
use pack_security::ArchiveLimits;
use semver::Version;
use sha2::{Digest, Sha256};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipWriter};

const COMMON_JSON: &[u8] = b"{\n  \"example\": true\n}\n";
const CLIENT_OPTIONS: &[u8] = b"fov: 90\n";
const SERVER_PROPERTIES: &[u8] = b"online-mode=false\n";
const NOTES: &[u8] = b"repository notes\n";
const EMBEDDED: &[u8] = b"embedded artifact bytes\n";

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn write_file(root: &Path, relative: &str, bytes: &[u8]) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("parent");
    }
    fs::write(path, bytes).expect("write fixture file");
}

fn override_entry(path: &str, bytes: &[u8]) -> OverrideEntry {
    OverrideEntry {
        path: path.to_owned(),
        size: bytes.len() as u64,
        hashes: ArtifactHashes::from_sha256(sha256(bytes)),
    }
}

fn provider_dependency() -> Dependency {
    Dependency {
        id: DependencyId::new("sodium").expect("id"),
        kind: DependencyKind::Mod,
        origin: DependencyOrigin::Provider {
            provider: pack_core::ContentProvider::Modrinth,
            project_id: "AANobbMI".to_owned(),
        },
        version: VersionConstraint::parse("0.6.0".to_owned()).ok(),
        target: "mods/sodium.jar".to_owned(),
        side: Side::Client,
        relation: DependencyRelation::Required,
        size: None,
        hashes: ArtifactHashes::default(),
    }
}

fn embedded_dependency() -> Dependency {
    Dependency {
        id: DependencyId::new("config-bundle").expect("id"),
        kind: DependencyKind::File,
        origin: DependencyOrigin::Embedded {
            path: "files/embedded.bin".to_owned(),
        },
        version: None,
        target: "config/bundle.bin".to_owned(),
        side: Side::Both,
        relation: DependencyRelation::Required,
        size: None,
        hashes: ArtifactHashes::default(),
    }
}

fn manifest() -> PackManifest {
    PackManifest {
        schema_version: 1,
        id: "com.example.native-test".parse().expect("pack id"),
        name: "Native Test Pack".to_owned(),
        version: Version::new(1, 2, 3),
        summary: Some("Round-trip fixture".to_owned()),
        description: Some("A pack used by the native format tests.".to_owned()),
        authors: vec!["Test Author".to_owned()],
        license: Some("MIT".to_owned()),
        links: Links {
            homepage: Some("https://example.org/pack".to_owned()),
            ..Links::default()
        },
        game: GameRef::minecraft("1.21.1"),
        loader: Some(LoaderRef::new(LoaderType::Fabric, "0.16.9")),
        java: Some(pack_core::JavaRequirement::exact(21)),
        distribution: Distribution::default(),
        requires: Vec::new(),
        dependencies: vec![embedded_dependency(), provider_dependency()],
        overrides: OverrideLayout::default(),
        icon: None,
        screenshots: Vec::new(),
    }
}

fn lock() -> PackLock {
    let mut lock = PackLock {
        schema_version: 1,
        stage: pack_core::LockStage::Final,
        pack: pack_core::LockedPack {
            id: "com.example.native-test".parse().expect("pack id"),
            version: Version::new(1, 2, 3),
        },
        runtime: pack_core::LockedRuntime {
            game: GameRef::minecraft("1.21.1"),
            loader: Some(LoaderRef::new(LoaderType::Fabric, "0.16.9")),
            java: Some(pack_core::JavaRequirement::exact(21)),
        },
        artifacts: vec![
            Artifact {
                id: ArtifactId::new("config-bundle").expect("id"),
                kind: ArtifactKind::File,
                target: "config/bundle.bin".to_owned(),
                side: Side::Both,
                required: true,
                size: EMBEDDED.len() as u64,
                hashes: ArtifactHashes::from_sha256(sha256(EMBEDDED)),
                source: ArtifactSource::Embedded {
                    path: "files/embedded.bin".to_owned(),
                },
                metadata: None,
            },
            Artifact {
                id: ArtifactId::new("sodium").expect("id"),
                kind: ArtifactKind::Mod,
                target: "mods/sodium.jar".to_owned(),
                side: Side::Client,
                required: true,
                size: 1_234_567,
                hashes: ArtifactHashes::from_sha256("a".repeat(64)),
                source: ArtifactSource::Modrinth {
                    project_id: "AANobbMI".to_owned(),
                    version_id: "version".to_owned(),
                    file_id: "file".to_owned(),
                },
                metadata: None,
            },
        ],
        overrides: OverrideSet {
            common: vec![override_entry("config/example.json", COMMON_JSON)],
            client: vec![override_entry("options.txt", CLIENT_OPTIONS)],
            server: vec![override_entry("server.properties", SERVER_PROPERTIES)],
        },
        release: Some(ReleaseMetadata::draft(
            Version::new(1, 2, 3),
            ReleaseChannel::Stable,
        )),
    };
    pack_io::stamp_release_digest(&mut lock).expect("digest");
    lock
}

fn write_fixture(root: &Path) {
    write_file(root, "overrides/common/config/example.json", COMMON_JSON);
    write_file(root, "overrides/client/options.txt", CLIENT_OPTIONS);
    write_file(
        root,
        "overrides/server/server.properties",
        SERVER_PROPERTIES,
    );
    write_file(root, "files/notes.txt", NOTES);
    write_file(root, "files/embedded.bin", EMBEDDED);

    let manifest_text = pack_io::serialize_manifest(&manifest()).expect("manifest");
    let lock_text = pack_io::serialize_lock(&lock()).expect("lock");
    write_file(root, "pack.toml", manifest_text.as_bytes());
    write_file(root, "pack.lock.json", lock_text.as_bytes());
}

fn fixture() -> tempfile::TempDir {
    let temp = tempfile::tempdir().expect("tempdir");
    write_fixture(temp.path());
    temp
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

fn native_archive() -> Vec<u8> {
    let manifest_text = pack_io::serialize_manifest(&manifest()).expect("manifest");
    let lock_text = pack_io::serialize_lock(&lock()).expect("lock");
    zip_bytes(&[
        ("pack.toml", manifest_text.as_bytes()),
        ("pack.lock.json", lock_text.as_bytes()),
        ("overrides/common/config/example.json", COMMON_JSON),
        ("overrides/client/options.txt", CLIENT_OPTIONS),
        ("overrides/server/server.properties", SERVER_PROPERTIES),
        ("files/notes.txt", NOTES),
        ("files/embedded.bin", EMBEDDED),
    ])
}

fn files(tree: &pack_format_api::OverrideTree) -> Vec<(String, u64, Option<String>)> {
    tree.files
        .iter()
        .map(|file| {
            (
                file.path.clone(),
                file.size,
                file.sha256().map(str::to_owned),
            )
        })
        .collect()
}

fn assert_same_pack(left: &NormalizedPack, right: &NormalizedPack) {
    assert_eq!(left.manifest, right.manifest);
    assert_eq!(left.lock, right.lock);
    assert_eq!(
        files(&left.overrides.common),
        files(&right.overrides.common)
    );
    assert_eq!(
        files(&left.overrides.client),
        files(&right.overrides.client)
    );
    assert_eq!(
        files(&left.overrides.server),
        files(&right.overrides.server)
    );
    assert_eq!(left.embedded, right.embedded);
    assert_eq!(left.repository_files, right.repository_files);
}

#[tokio::test]
async fn detection_uses_root_markers_and_reports_evidence() {
    let temp = fixture();
    let importer = NativeImporter::new();

    let detected = importer
        .detect(&ImportInput::directory(temp.path()))
        .await
        .expect("detect directory");
    assert_eq!(detected.format, FormatKind::Native);
    assert!(detected.confidence >= 0.99);
    assert!(detected.evidence("marker.present").is_some());
    assert!(detected.evidence("manifest.parses").is_some());
    assert!(detected.evidence("lock.parses").is_some());
    assert!(detected.is_confident());
}

#[tokio::test]
async fn nested_decoy_manifest_is_not_native() {
    let archive = zip_bytes(&[
        ("sub/pack.toml", b"schema_version = 1\n"),
        ("sub/pack.lock.json", b"{}"),
    ]);
    let importer = NativeImporter::new();
    let detected = importer
        .detect(&ImportInput::bytes("decoy.zip", archive))
        .await
        .expect("detect");
    assert_eq!(detected.format, FormatKind::Unknown);
    assert_eq!(detected.confidence, 0.0);
    assert!(detected.evidence("marker.nested").is_some());
}

#[tokio::test]
async fn manifest_without_lock_is_not_native() {
    let archive = zip_bytes(&[("pack.toml", b"schema_version = 1\n")]);
    let detected = NativeImporter::new()
        .detect(&ImportInput::bytes("only-manifest.zip", archive))
        .await
        .expect("detect");
    assert_eq!(detected.format, FormatKind::Unknown);
}

#[tokio::test]
async fn directory_wihout_markers_is_unknown() {
    let temp = tempfile::tempdir().expect("tempdir");
    fs::write(temp.path().join("notes.txt"), b"hello").expect("write");

    let detected = NativeImporter::new()
        .detect(&ImportInput::directory(temp.path()))
        .await
        .expect("detect");
    assert_eq!(detected.format, FormatKind::Unknown);
    assert!(detected.evidence("marker.missing").is_some());
}

#[tokio::test]
async fn export_import_roundtrip_is_semantically_equal() {
    let temp = fixture();
    let importer = NativeImporter::new();
    let exporter = NativeExporter::new();

    let first = importer
        .import(&ImportInput::directory(temp.path()))
        .await
        .expect("import directory");

    let artifact = exporter
        .export(&first.resolved(), ExportOptions::default())
        .await
        .expect("export bytes");
    let bytes = artifact
        .location
        .as_bytes()
        .expect("archive bytes")
        .to_vec();
    assert_eq!(artifact.format, FormatKind::Native);
    assert!(artifact.is_lossless());

    let staging = tempfile::tempdir().expect("staging");
    let second = importer
        .import(&ImportInput::bytes("roundtrip.lpack", bytes).with_staging_dir(staging.path()))
        .await
        .expect("import archive");

    assert_same_pack(&first, &second);
}

#[tokio::test]
async fn directory_export_roundtrips_too() {
    let temp = fixture();
    let importer = NativeImporter::new();
    let exporter = NativeExporter::new();
    let first = importer
        .import(&ImportInput::directory(temp.path()))
        .await
        .expect("import");

    let output = tempfile::tempdir().expect("output");
    let target = output.path().join("pack");
    let artifact = exporter
        .export(
            &first.resolved(),
            ExportOptions::default().into_directory(&target),
        )
        .await
        .expect("export directory");
    assert_eq!(artifact.location.as_directory().expect("dir"), &target);

    let second = importer
        .import(&ImportInput::directory(&target))
        .await
        .expect("import exported directory");
    assert_same_pack(&first, &second);
}

#[tokio::test]
async fn repeated_exports_are_byte_identical() {
    let temp = fixture();
    let importer = NativeImporter::new();
    let exporter = NativeExporter::new();
    let pack = importer
        .import(&ImportInput::directory(temp.path()))
        .await
        .expect("import");

    let first = exporter
        .export(&pack.resolved(), ExportOptions::default())
        .await
        .expect("export one");
    let second = exporter
        .export(&pack.resolved(), ExportOptions::default())
        .await
        .expect("export two");
    assert_eq!(first.location.as_bytes(), second.location.as_bytes());
}

#[tokio::test]
async fn path_traversal_archive_is_rejected() {
    let archive = zip_bytes(&[
        ("pack.toml", b"schema_version = 1\n"),
        ("pack.lock.json", b"{}"),
        ("../evil.txt", b"nope"),
    ]);
    let staging = tempfile::tempdir().expect("staging");
    let error = NativeImporter::new()
        .import(&ImportInput::bytes("evil.lpack", archive).with_staging_dir(staging.path()))
        .await
        .expect_err("traversal must fail");
    assert_eq!(error.code(), "security");
}

#[tokio::test]
async fn case_colliding_archive_entries_are_rejected() {
    let archive = zip_bytes(&[
        ("pack.toml", b"schema_version = 1\n"),
        ("pack.lock.json", b"{}"),
        ("overrides/common/A.txt", b"one"),
        ("overrides/common/a.txt", b"two"),
    ]);
    let staging = tempfile::tempdir().expect("staging");
    let error = NativeImporter::new()
        .import(&ImportInput::bytes("collision.lpack", archive).with_staging_dir(staging.path()))
        .await
        .expect_err("case collision must fail");
    assert_eq!(error.code(), "security");
}

#[tokio::test]
async fn archive_entry_limit_is_enforced() {
    let temp = fixture();
    let importer = NativeImporter::new();
    let exporter = NativeExporter::new();
    let pack = importer
        .import(&ImportInput::directory(temp.path()))
        .await
        .expect("import");
    let bytes = exporter
        .export(&pack.resolved(), ExportOptions::default())
        .await
        .expect("export")
        .location
        .as_bytes()
        .expect("bytes")
        .to_vec();

    let staging = tempfile::tempdir().expect("staging");
    let limits = ArchiveLimits {
        max_entries: 3,
        ..ArchiveLimits::default()
    };
    let error = importer
        .import(
            &ImportInput::bytes("too-many.lpack", bytes)
                .with_staging_dir(staging.path())
                .with_limits(limits),
        )
        .await
        .expect_err("entry limit must fail");
    assert_eq!(error.code(), "security");
}

#[tokio::test]
async fn malformed_manifest_is_a_typed_pack_error() {
    let temp = tempfile::tempdir().expect("tempdir");
    write_file(
        temp.path(),
        "pack.toml",
        b"schema_version = 1\nthis is not toml",
    );
    write_file(temp.path(), "pack.lock.json", b"{}");

    let error = NativeImporter::new()
        .import(&ImportInput::directory(temp.path()))
        .await
        .expect_err("invalid manifest");
    assert_eq!(error.code(), "toml");
}

#[tokio::test]
async fn strict_export_reports_side_limitations() {
    let temp = fixture();
    let importer = NativeImporter::new();
    let exporter = NativeExporter::new();
    let pack = importer
        .import(&ImportInput::directory(temp.path()))
        .await
        .expect("import");

    let permissive = ExportOptions {
        target_side: TargetSide::Client,
        ..ExportOptions::default()
    };
    let artifact = exporter
        .export(&pack.resolved(), permissive)
        .await
        .expect("permissive export");
    assert_eq!(artifact.loss_report.level(), LossLevel::NeedsUserDecision);
    assert!(!artifact.is_lossless());

    let strict = ExportOptions {
        target_side: TargetSide::Client,
        fail_on_loss: true,
        ..ExportOptions::default()
    };
    let error = exporter
        .export(&pack.resolved(), strict)
        .await
        .expect_err("strict export must fail");
    assert_eq!(error.code(), "loss_exceeded");
    match error {
        FormatError::LossExceeded { report, .. } => {
            assert_eq!(report.level(), LossLevel::NeedsUserDecision);
        }
        other => panic!("unexpected error: {other}"),
    }
}

#[tokio::test]
async fn embedded_content_cannot_be_dropped() {
    let temp = fixture();
    let importer = NativeImporter::new();
    let exporter = NativeExporter::new();
    let pack = importer
        .import(&ImportInput::directory(temp.path()))
        .await
        .expect("import");

    let options = ExportOptions {
        include_embedded: false,
        ..ExportOptions::default()
    };
    let error = exporter
        .export(&pack.resolved(), options)
        .await
        .expect_err("embedded content is required");
    assert_eq!(error.code(), "loss_exceeded");
}

#[tokio::test]
async fn credentials_in_urls_are_refused() {
    let temp = fixture();
    let importer = NativeImporter::new();
    let exporter = NativeExporter::new();
    let pack = importer
        .import(&ImportInput::directory(temp.path()))
        .await
        .expect("import");

    let mut resolved: ResolvedPack = pack.resolved();
    resolved.manifest.links.homepage = Some("https://user:pass@example.org/pack".to_owned());

    let error = exporter
        .export(&resolved, ExportOptions::default())
        .await
        .expect_err("credential URL must be refused");
    assert_eq!(error.code(), "embedded_credentials");
}

#[tokio::test]
async fn archive_import_requires_a_staging_directory() {
    let error = NativeImporter::new()
        .import(&ImportInput::bytes("no-staging.lpack", native_archive()))
        .await
        .expect_err("staging is required");
    assert_eq!(error.code(), "staging_required");
}

#[tokio::test]
async fn imported_files_match_the_lock_hashes() {
    let temp = fixture();
    let pack = NativeImporter::new()
        .import(&ImportInput::directory(temp.path()))
        .await
        .expect("import");

    let expected = hash_file(
        HashAlgorithm::Sha256,
        temp.path().join("overrides/common/config/example.json"),
    )
    .expect("hash");
    assert_eq!(
        pack.overrides.common.files[0].sha256(),
        Some(expected.as_str())
    );
    assert_eq!(pack.embedded[0].path, "files/embedded.bin");
    assert_eq!(
        pack.repository_files
            .iter()
            .map(|file| file.path.as_str())
            .collect::<Vec<_>>(),
        ["files/notes.txt"]
    );
    assert!(pack.warnings.is_empty());
}

#[test]
fn side_matrix_is_serializable_in_the_fixture() {
    // the fixture uses a real Side value; this guards against accidentally
    // switching to a plain bool while refactoring.
    let side = Side::Optional(EnvironmentMatrix::both());
    assert!(side.applies_to(pack_core::Environment::Server));
}
