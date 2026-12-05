//! End-to-end tests for the packwiz adapter.
//!
//! The fixtures are real-shape packwiz projects: `pack.toml` + `index.toml` +
//! `*.pw.toml` metafiles, with the same hash split real packs use (index hash of
//! the metafile, download hash of the jar). No network, no mock provider.

use std::fs::{self, File};
use std::io::{Cursor, Write};
use std::path::Path;

use launcher_utils::{HashAlgorithm, hash_reader};
use pack_core::{
    Artifact, ArtifactHashes, ArtifactId, ArtifactKind, ArtifactMetadata, ArtifactSource, GameRef,
    JavaRequirement, LoaderRef, LoaderType, LockStage, LockedPack, LockedRuntime, OverrideEntry,
    OverrideSet, PackId, PackLock, PackManifest, ReleaseChannel, ReleaseMetadata, Side,
};
use pack_format_api::{
    ExportLocation, ExportOptions, FormatError, FormatKind, ImportInput, NormalizedPack,
    OverrideTree, OverrideTrees, PackExporter, PackFile, PackImporter, ResolvedPack,
};
use pack_format_packwiz::{PackwizExporter, PackwizImporter};
use semver::Version;
use tempfile::TempDir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

fn digest(algorithm: HashAlgorithm, bytes: &[u8]) -> String {
    hash_reader(algorithm, Cursor::new(bytes)).expect("hash")
}

fn sha256(bytes: &[u8]) -> String {
    digest(HashAlgorithm::Sha256, bytes)
}

fn sha1(bytes: &[u8]) -> String {
    digest(HashAlgorithm::Sha1, bytes)
}

fn write_file(root: &Path, relative: &str, contents: &str) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("parent dir");
    }
    fs::write(path, contents).expect("write fixture");
}

fn write_project(root: &Path, name: &str, versions: &str, entries: &[(String, String, bool)]) {
    let mut index = String::from("hash-format = \"sha256\"\n\n");
    for (file, hash, metafile) in entries {
        index.push_str("[[files]]\n");
        index.push_str(&format!("file = \"{file}\"\n"));
        index.push_str(&format!("hash = \"{hash}\"\n"));
        if *metafile {
            index.push_str("metafile = true\n");
        }
        index.push('\n');
    }
    write_file(root, "index.toml", &index);
    let index_hash = sha256(index.as_bytes());
    let pack = format!(
        "name = \"{name}\"\nversion = \"1.0.0\"\npack-format = \"packwiz:1.1.0\"\n\n[index]\nfile = \"index.toml\"\nhash-format = \"sha256\"\nhash = \"{index_hash}\"\n\n[versions]\n{versions}\n"
    );
    write_file(root, "pack.toml", &pack);
}

fn real_pack() -> TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();

    let config = "{\n  \"fov\": 90\n}\n";
    write_file(root, "config/example.json", config);

    let modrinth_hash = sha1(b"borderless-mining");
    let modrinth = format!(
        "name = \"Borderless Mining\"\nfilename = \"borderless-mining-1.1.5+1.19.jar\"\nside = \"client\"\n\n[download]\nurl = \"https://cdn.modrinth.com/data/kYq5qkSL/versions/1.1.5+1.19/borderless-mining-1.1.5%2B1.19.jar\"\nhash-format = \"sha1\"\nhash = \"{modrinth_hash}\"\n\n[update]\n[update.modrinth]\nmod-id = \"kYq5qkSL\"\nversion = \"gqoXgtxO\"\n"
    );
    write_file(root, "mods/borderless.pw.toml", &modrinth);

    let curseforge_hash = sha1(b"screenshot");
    let curseforge = format!(
        "name = \"Screenshot to Clipboard\"\nfilename = \"screenshot-to-clipboard.jar\"\nside = \"both\"\n\n[download]\nhash-format = \"sha1\"\nhash = \"{curseforge_hash}\"\nmode = \"metadata:curseforge\"\n\n[update]\n[update.curseforge]\nfile-id = 3643025\nproject-id = 327154\n"
    );
    write_file(root, "mods/screenshot.pw.toml", &curseforge);

    let entries = vec![
        (
            "config/example.json".to_owned(),
            sha256(config.as_bytes()),
            false,
        ),
        (
            "mods/borderless.pw.toml".to_owned(),
            sha256(modrinth.as_bytes()),
            true,
        ),
        (
            "mods/screenshot.pw.toml".to_owned(),
            sha256(curseforge.as_bytes()),
            true,
        ),
    ];
    write_project(
        root,
        "Example Pack",
        "minecraft = \"1.20.1\"\nfabric = \"0.15.0\"\n",
        &entries,
    );
    dir
}

fn artifact<'a>(pack: &'a NormalizedPack, target: &str) -> &'a Artifact {
    pack.lock
        .artifacts
        .iter()
        .find(|artifact| artifact.target == target)
        .unwrap_or_else(|| panic!("missing artifact {target}"))
}

#[tokio::test]
async fn imports_a_real_shape_pack() {
    let dir = real_pack();
    let pack = PackwizImporter::new()
        .import(&ImportInput::directory(dir.path()))
        .await
        .expect("import");

    assert_eq!(pack.provenance.format, FormatKind::Packwiz);
    assert_eq!(pack.manifest.name, "Example Pack");
    assert_eq!(pack.manifest.version, Version::new(1, 0, 0));
    assert_eq!(
        pack.manifest.loader.as_ref().expect("loader").loader_type,
        LoaderType::Fabric
    );
    assert_eq!(pack.lock.stage, LockStage::Draft);
    assert_eq!(pack.lock.artifacts.len(), 2);
    assert_eq!(pack.overrides.common.files.len(), 1);
    assert!(pack.embedded.is_empty());

    let modrinth = artifact(&pack, "mods/borderless-mining-1.1.5+1.19.jar");
    assert_eq!(modrinth.side, Side::Client);
    assert!(modrinth.hashes.sha1.is_some());
    assert!(modrinth.hashes.sha256.is_none());
    assert_eq!(modrinth.size, 0);
    match &modrinth.source {
        ArtifactSource::Modrinth {
            project_id,
            version_id,
            ..
        } => {
            assert_eq!(project_id, "kYq5qkSL");
            assert_eq!(version_id, "gqoXgtxO");
        }
        other => panic!("expected modrinth source, got {other:?}"),
    }

    let curseforge = artifact(&pack, "mods/screenshot-to-clipboard.jar");
    assert_eq!(curseforge.side, Side::Both);
    assert!(curseforge.required);
    match &curseforge.source {
        ArtifactSource::CurseForge {
            project_id,
            file_id,
        } => {
            assert_eq!(*project_id, 327154);
            assert_eq!(*file_id, 3643025);
        }
        other => panic!("expected curseforge source, got {other:?}"),
    }
}

#[tokio::test]
async fn rejects_a_bad_index_hash() {
    let dir = real_pack();
    let index_bytes = fs::read(dir.path().join("index.toml")).expect("index");
    let index_hash = sha256(&index_bytes);
    let pack_path = dir.path().join("pack.toml");
    let text = fs::read_to_string(&pack_path).expect("pack");
    let broken = text.replace(&index_hash, &"0".repeat(64));
    fs::write(&pack_path, broken).expect("write broken pack");

    let error = PackwizImporter::new()
        .import(&ImportInput::directory(dir.path()))
        .await
        .expect_err("bad index hash");
    assert_eq!(error.code(), "integrity_mismatch");
}

#[tokio::test]
async fn detects_a_metafile_target_conflict() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let first = format!(
        "name = \"First\"\nfilename = \"same.jar\"\n\n[download]\nurl = \"https://example.org/first.jar\"\nhash-format = \"sha1\"\nhash = \"{}\"\n",
        sha1(b"first")
    );
    let second = format!(
        "name = \"Second\"\nfilename = \"same.jar\"\n\n[download]\nurl = \"https://example.org/second.jar\"\nhash-format = \"sha1\"\nhash = \"{}\"\n",
        sha1(b"second")
    );
    write_file(root, "mods/first.pw.toml", &first);
    write_file(root, "mods/second.pw.toml", &second);
    let entries = vec![
        (
            "mods/first.pw.toml".to_owned(),
            sha256(first.as_bytes()),
            true,
        ),
        (
            "mods/second.pw.toml".to_owned(),
            sha256(second.as_bytes()),
            true,
        ),
    ];
    write_project(root, "Conflict", "minecraft = \"1.20.1\"\n", &entries);

    let error = PackwizImporter::new()
        .import(&ImportInput::directory(root))
        .await
        .expect_err("target conflict");
    assert_eq!(error.code(), "invalid_input");
    assert!(error.to_string().contains("both install"));
}

#[tokio::test]
async fn maps_side_and_optional_and_warns_about_lost_option_fields() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let metafile = format!(
        "name = \"Server Mod\"\nfilename = \"server.jar\"\nside = \"server\"\n\n[download]\nurl = \"https://example.org/server.jar\"\nhash-format = \"sha256\"\nhash = \"{}\"\nsize = 42\n\n[option]\noptional = true\ndefault = false\ndescription = \"only on the server\"\n",
        sha256(b"server mod")
    );
    write_file(root, "mods/server.pw.toml", &metafile);
    let entries = vec![(
        "mods/server.pw.toml".to_owned(),
        sha256(metafile.as_bytes()),
        true,
    )];
    write_project(root, "Server Pack", "minecraft = \"1.20.1\"\n", &entries);

    let pack = PackwizImporter::new()
        .import(&ImportInput::directory(root))
        .await
        .expect("import");
    let server = artifact(&pack, "mods/server.jar");
    assert_eq!(server.side, Side::Server);
    assert!(!server.required);
    assert_eq!(server.size, 42);
    assert_eq!(pack.lock.stage, LockStage::Final);
    assert!(
        pack.warnings
            .iter()
            .any(|warning| warning.contains("description"))
    );
    assert!(
        pack.warnings
            .iter()
            .any(|warning| warning.contains("option default"))
    );
}

#[tokio::test]
async fn sha256_with_a_known_size_is_final_but_sha1_without_one_is_a_draft() {
    let sha_dir = tempfile::tempdir().expect("tempdir");
    let sha_meta = format!(
        "name = \"Direct\"\nfilename = \"direct.jar\"\n\n[download]\nurl = \"https://example.org/direct.jar\"\nhash-format = \"sha256\"\nhash = \"{}\"\nsize = 10\n",
        sha256(b"direct")
    );
    write_file(sha_dir.path(), "mods/direct.pw.toml", &sha_meta);
    let sha_entries = vec![(
        "mods/direct.pw.toml".to_owned(),
        sha256(sha_meta.as_bytes()),
        true,
    )];
    write_project(
        sha_dir.path(),
        "Sha Pack",
        "minecraft = \"1.20.1\"\n",
        &sha_entries,
    );
    let sha_pack = PackwizImporter::new()
        .import(&ImportInput::directory(sha_dir.path()))
        .await
        .expect("sha import");
    assert_eq!(sha_pack.lock.stage, LockStage::Final);

    let sha1_dir = tempfile::tempdir().expect("tempdir");
    let sha1_meta = format!(
        "name = \"Modrinth\"\nfilename = \"modrinth.jar\"\n\n[download]\nurl = \"https://cdn.modrinth.com/data/AAAA/versions/1/modrinth.jar\"\nhash-format = \"sha1\"\nhash = \"{}\"\n\n[update]\n[update.modrinth]\nmod-id = \"AAAA\"\nversion = \"BBBB\"\n",
        sha1(b"modrinth")
    );
    write_file(sha1_dir.path(), "mods/modrinth.pw.toml", &sha1_meta);
    let sha1_entries = vec![(
        "mods/modrinth.pw.toml".to_owned(),
        sha256(sha1_meta.as_bytes()),
        true,
    )];
    write_project(
        sha1_dir.path(),
        "Sha1 Pack",
        "minecraft = \"1.20.1\"\n",
        &sha1_entries,
    );
    let sha1_pack = PackwizImporter::new()
        .import(&ImportInput::directory(sha1_dir.path()))
        .await
        .expect("sha1 import");
    assert_eq!(sha1_pack.lock.stage, LockStage::Draft);
    assert_eq!(
        artifact(&sha1_pack, "mods/modrinth.jar").size,
        0,
        "packwiz carries no size; the draft says so honestly"
    );
}

#[tokio::test]
async fn a_mixed_draft_keeps_its_already_final_entries() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    // one provider file knows sha256 and its size, another only has sha1 and no size
    let final_meta = format!(
        "name = \"Modrinth\"\nfilename = \"known.jar\"\n\n[download]\nurl = \"https://cdn.modrinth.com/data/AAAA/versions/1/known.jar\"\nhash-format = \"sha256\"\nhash = \"{}\"\nsize = 10\n\n[update]\n[update.modrinth]\nmod-id = \"AAAA\"\nversion = \"CCCC\"\n",
        sha256(b"known")
    );
    let draft_meta = format!(
        "name = \"Modrinth\"\nfilename = \"unknown.jar\"\n\n[download]\nurl = \"https://cdn.modrinth.com/data/BBBB/versions/1/unknown.jar\"\nhash-format = \"sha1\"\nhash = \"{}\"\n\n[update]\n[update.modrinth]\nmod-id = \"BBBB\"\nversion = \"DDDD\"\n",
        sha1(b"unknown")
    );
    write_file(root, "mods/known.pw.toml", &final_meta);
    write_file(root, "mods/unknown.pw.toml", &draft_meta);
    let entries = vec![
        (
            "mods/known.pw.toml".to_owned(),
            sha256(final_meta.as_bytes()),
            true,
        ),
        (
            "mods/unknown.pw.toml".to_owned(),
            sha256(draft_meta.as_bytes()),
            true,
        ),
    ];
    write_project(root, "Mixed Pack", "minecraft = \"1.20.1\"\n", &entries);

    let pack = PackwizImporter::new()
        .import(&ImportInput::directory(root))
        .await
        .expect("mixed draft import");
    assert_eq!(pack.lock.stage, LockStage::Draft);
    let known = artifact(&pack, "mods/known.jar");
    assert_eq!(known.size, 10);
    assert_eq!(
        known.hashes.sha256.as_deref(),
        Some(sha256(b"known").as_str())
    );
    assert_eq!(artifact(&pack, "mods/unknown.jar").size, 0);
}

#[tokio::test]
async fn md5_only_is_a_typed_refusal() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let metafile = format!(
        "name = \"Md5\"\nfilename = \"md5.jar\"\n\n[download]\nurl = \"https://example.org/md5.jar\"\nhash-format = \"md5\"\nhash = \"{}\"\n",
        "a".repeat(32)
    );
    write_file(root, "mods/md5.pw.toml", &metafile);
    let entries = vec![(
        "mods/md5.pw.toml".to_owned(),
        sha256(metafile.as_bytes()),
        true,
    )];
    write_project(root, "Md5 Pack", "minecraft = \"1.20.1\"\n", &entries);

    let error = PackwizImporter::new()
        .import(&ImportInput::directory(root))
        .await
        .expect_err("md5");
    assert_eq!(error.code(), "unsupported");
    assert!(error.to_string().contains("md5"));
}

#[tokio::test]
async fn rejects_path_traversal_in_the_index() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let entries = vec![("../escape.jar".to_owned(), sha256(b"escape"), false)];
    write_project(root, "Traversal", "minecraft = \"1.20.1\"\n", &entries);

    let error = PackwizImporter::new()
        .import(&ImportInput::directory(root))
        .await
        .expect_err("traversal");
    assert_eq!(error.code(), "unsafe_path");
}

#[tokio::test]
async fn rejects_zip_slip_before_writing_anything() {
    let dir = real_pack();
    let zip_dir = tempfile::tempdir().expect("zip dir");
    let zip_path = zip_dir.path().join("pack.zip");
    let file = File::create(&zip_path).expect("zip file");
    let mut writer = ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    for relative in [
        "pack.toml",
        "index.toml",
        "config/example.json",
        "mods/borderless.pw.toml",
        "mods/screenshot.pw.toml",
    ] {
        let bytes = fs::read(dir.path().join(relative)).expect("fixture file");
        writer.start_file(relative, options).expect("zip entry");
        writer.write_all(&bytes).expect("zip write");
    }
    writer
        .start_file("../evil.txt", options)
        .expect("evil entry");
    writer.write_all(b"escape").expect("evil write");
    writer.finish().expect("zip finish");

    let staging = tempfile::tempdir().expect("staging");
    let input = ImportInput::file(&zip_path).with_staging_dir(staging.path());
    let error = PackwizImporter::new()
        .import(&input)
        .await
        .expect_err("zip slip");
    assert_eq!(error.code(), "security");
}

#[tokio::test]
async fn imports_a_zip_and_detects_it() {
    let dir = real_pack();
    let zip_dir = tempfile::tempdir().expect("zip dir");
    let zip_path = zip_dir.path().join("pack.zip");
    let file = File::create(&zip_path).expect("zip file");
    let mut writer = ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    for relative in [
        "pack.toml",
        "index.toml",
        "config/example.json",
        "mods/borderless.pw.toml",
        "mods/screenshot.pw.toml",
    ] {
        let bytes = fs::read(dir.path().join(relative)).expect("fixture file");
        writer.start_file(relative, options).expect("zip entry");
        writer.write_all(&bytes).expect("zip write");
    }
    writer.finish().expect("zip finish");

    let detection = PackwizImporter::new()
        .detect(&ImportInput::file(&zip_path))
        .await
        .expect("detect zip");
    assert_eq!(detection.format, FormatKind::Packwiz);
    assert!(detection.is_confident());

    let staging = tempfile::tempdir().expect("staging");
    let pack = PackwizImporter::new()
        .import(&ImportInput::file(&zip_path).with_staging_dir(staging.path()))
        .await
        .expect("import zip");
    assert_eq!(pack.lock.artifacts.len(), 2);
}

#[tokio::test]
async fn detection_needs_pack_and_index_and_the_packwiz_format() {
    let dir = real_pack();
    let detection = PackwizImporter::new()
        .detect(&ImportInput::directory(dir.path()))
        .await
        .expect("detect dir");
    assert_eq!(detection.format, FormatKind::Packwiz);
    assert!(detection.is_confident());

    let plain = tempfile::tempdir().expect("tempdir");
    write_file(
        plain.path(),
        "pack.toml",
        "name = \"Native\"\nschema_version = 1\n",
    );
    write_file(plain.path(), "index.toml", "hash-format = \"sha256\"\n");
    let detection = PackwizImporter::new()
        .detect(&ImportInput::directory(plain.path()))
        .await
        .expect("detect plain");
    assert_eq!(detection.format, FormatKind::Unknown);

    let future = tempfile::tempdir().expect("tempdir");
    write_file(
        future.path(),
        "pack.toml",
        "name = \"Future\"\npack-format = \"packwiz:2.0.0\"\n[index]\nfile = \"index.toml\"\nhash-format = \"sha256\"\nhash = \"x\"\n[versions]\nminecraft = \"1.20.1\"\n",
    );
    write_file(future.path(), "index.toml", "hash-format = \"sha256\"\n");
    let detection = PackwizImporter::new()
        .detect(&ImportInput::directory(future.path()))
        .await
        .expect("detect future");
    assert_eq!(detection.format, FormatKind::Unknown);
}

fn sample_pack() -> (TempDir, ResolvedPack) {
    let content = tempfile::tempdir().expect("content");
    let config = "{\n  \"fov\": 90\n}\n";
    let config_path = content.path().join("config/example.json");
    fs::create_dir_all(config_path.parent().expect("parent")).expect("config dir");
    fs::write(&config_path, config).expect("config");

    let manifest = PackManifest {
        schema_version: 1,
        id: "com.example.pack".parse::<PackId>().expect("id"),
        name: "Example Pack".to_owned(),
        version: Version::new(1, 0, 0),
        summary: None,
        description: Some("A round-trip pack".to_owned()),
        authors: vec!["Author".to_owned()],
        license: None,
        links: pack_core::Links::default(),
        game: GameRef::minecraft("1.20.1"),
        loader: Some(LoaderRef::new(LoaderType::Fabric, "0.15.0")),
        java: None,
        distribution: pack_core::Distribution::default(),
        requires: Vec::new(),
        dependencies: Vec::new(),
        overrides: pack_core::OverrideLayout::default(),
        icon: None,
        screenshots: Vec::new(),
    };

    let direct = Artifact {
        id: ArtifactId::new("example").expect("id"),
        kind: ArtifactKind::Mod,
        target: "mods/example.jar".to_owned(),
        side: Side::Both,
        required: true,
        size: 10,
        hashes: ArtifactHashes::from_sha256(sha256(b"example")),
        source: ArtifactSource::Direct {
            url: "https://example.org/example.jar".to_owned(),
        },
        metadata: Some(ArtifactMetadata {
            name: Some("Example".to_owned()),
            ..ArtifactMetadata::default()
        }),
    };
    let modrinth = Artifact {
        id: ArtifactId::new("sodium").expect("id"),
        kind: ArtifactKind::Mod,
        target: "mods/sodium.jar".to_owned(),
        side: Side::Client,
        required: true,
        size: 20,
        hashes: ArtifactHashes::from_sha256(sha256(b"sodium")),
        source: ArtifactSource::Modrinth {
            project_id: "AANobbMI".to_owned(),
            version_id: "abc".to_owned(),
            file_id: "abc".to_owned(),
        },
        metadata: Some(ArtifactMetadata {
            name: Some("Sodium".to_owned()),
            project_url: Some(
                "https://cdn.modrinth.com/data/AANobbMI/versions/abc/sodium.jar".to_owned(),
            ),
            provider_version: Some("packwiz:modrinth:AANobbMI@abc".to_owned()),
            ..ArtifactMetadata::default()
        }),
    };
    let curseforge = Artifact {
        id: ArtifactId::new("curseforge-mod").expect("id"),
        kind: ArtifactKind::Mod,
        target: "mods/curseforge.jar".to_owned(),
        side: Side::Both,
        required: false,
        size: 30,
        hashes: ArtifactHashes::from_sha256(sha256(b"curseforge")),
        source: ArtifactSource::CurseForge {
            project_id: 1,
            file_id: 2,
        },
        metadata: Some(ArtifactMetadata {
            name: Some("CurseForge Mod".to_owned()),
            provider_version: Some("packwiz:curseforge:1@2".to_owned()),
            ..ArtifactMetadata::default()
        }),
    };

    let mut artifacts = vec![direct, modrinth, curseforge];
    artifacts.sort_by(|left, right| left.id.cmp(&right.id));

    let common = OverrideEntry {
        path: "config/example.json".to_owned(),
        size: u64::try_from(config.len()).expect("size"),
        hashes: ArtifactHashes::from_sha256(sha256(config.as_bytes())),
    };

    let lock = PackLock {
        schema_version: 1,
        stage: LockStage::Final,
        pack: LockedPack {
            id: manifest.id.clone(),
            version: manifest.version.clone(),
        },
        runtime: LockedRuntime {
            game: manifest.game.clone(),
            loader: manifest.loader.clone(),
            java: None,
        },
        artifacts,
        overrides: OverrideSet {
            common: vec![common],
            ..OverrideSet::default()
        },
        release: None,
    };

    let overrides = OverrideTrees {
        common: OverrideTree {
            root: content.path().to_path_buf(),
            files: vec![PackFile::new(
                "config/example.json",
                u64::try_from(config.len()).expect("size"),
                sha256(config.as_bytes()),
            )],
        },
        client: OverrideTree::empty(content.path().join("client")),
        server: OverrideTree::empty(content.path().join("server")),
    };

    let pack = ResolvedPack {
        manifest,
        lock,
        overrides,
        embedded: Vec::new(),
        repository_files: Vec::new(),
        content_root: content.path().to_path_buf(),
    };
    (content, pack)
}

#[tokio::test]
async fn export_roundtrips_and_preserves_provider_updates() {
    let (_content, pack) = sample_pack();
    let out = tempfile::tempdir().expect("out");
    let destination = out.path().join("project");
    let exported = PackwizExporter::new()
        .export(&pack, ExportOptions::default().into_directory(&destination))
        .await
        .expect("export");
    assert!(matches!(exported.location, ExportLocation::Directory(_)));

    for relative in [
        "pack.toml",
        "index.toml",
        "config/example.json",
        "mods/example.pw.toml",
        "mods/sodium.pw.toml",
        "mods/curseforge.pw.toml",
    ] {
        assert!(destination.join(relative).exists(), "missing {relative}");
    }

    let sodium = fs::read_to_string(destination.join("mods/sodium.pw.toml")).expect("sodium");
    assert!(sodium.contains("[update.modrinth]"));
    assert!(sodium.contains("mod-id = \"AANobbMI\""));
    assert!(sodium.contains("version = \"abc\""));
    assert!(sodium.contains("size = 20"));
    assert!(sodium.contains("hash-format = \"sha256\""));

    let curseforge =
        fs::read_to_string(destination.join("mods/curseforge.pw.toml")).expect("curseforge");
    assert!(curseforge.contains("mode = \"metadata:curseforge\""));
    assert!(curseforge.contains("[update.curseforge]"));
    assert!(curseforge.contains("project-id = 1"));
    assert!(curseforge.contains("file-id = 2"));

    let pack_toml = fs::read_to_string(destination.join("pack.toml")).expect("pack");
    assert!(pack_toml.contains("pack-format = \"packwiz:1.1.0\""));

    let imported = PackwizImporter::new()
        .import(&ImportInput::directory(&destination))
        .await
        .expect("re-import");
    assert_eq!(imported.manifest.name, "Example Pack");
    assert_eq!(imported.lock.stage, LockStage::Final);
    assert_eq!(imported.lock.artifacts.len(), 3);
    assert_eq!(imported.overrides.common.files.len(), 1);

    let sodium = artifact(&imported, "mods/sodium.jar");
    assert_eq!(sodium.side, Side::Client);
    assert_eq!(sodium.size, 20);
    match &sodium.source {
        ArtifactSource::Modrinth {
            project_id,
            version_id,
            ..
        } => {
            assert_eq!(project_id, "AANobbMI");
            assert_eq!(version_id, "abc");
        }
        other => panic!("expected modrinth, got {other:?}"),
    }
    assert_eq!(
        sodium
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.provider_version.as_deref()),
        Some("packwiz:modrinth:AANobbMI@abc")
    );

    let curseforge = artifact(&imported, "mods/curseforge.jar");
    assert!(!curseforge.required);
    assert_eq!(curseforge.size, 30);
    assert!(matches!(
        curseforge.source,
        ArtifactSource::CurseForge {
            project_id: 1,
            file_id: 2
        }
    ));
}

#[tokio::test]
async fn export_is_deterministic() {
    let (_content, pack) = sample_pack();
    let first = PackwizExporter::new()
        .export(&pack, ExportOptions::default())
        .await
        .expect("first export");
    let second = PackwizExporter::new()
        .export(&pack, ExportOptions::default())
        .await
        .expect("second export");
    let first_bytes = first.location.as_bytes().expect("first bytes");
    let second_bytes = second.location.as_bytes().expect("second bytes");
    assert_eq!(first_bytes, second_bytes);
}

#[tokio::test]
async fn export_refuses_a_draft_lock() {
    let (_content, mut pack) = sample_pack();
    pack.lock.stage = LockStage::Draft;
    let out = tempfile::tempdir().expect("out");
    let error = PackwizExporter::new()
        .export(
            &pack,
            ExportOptions::default().into_directory(out.path().to_path_buf()),
        )
        .await
        .expect_err("draft");
    assert_eq!(error.code(), "unsupported");
}

#[tokio::test]
async fn exports_bytes_and_imports_them_back() {
    let (_content, pack) = sample_pack();
    let exported = PackwizExporter::new()
        .export(&pack, ExportOptions::default())
        .await
        .expect("export bytes");
    let ExportLocation::Bytes(bytes) = &exported.location else {
        panic!("expected bytes");
    };
    assert!(bytes.starts_with(b"PK"), "should be a zip");

    let staging = tempfile::tempdir().expect("staging");
    let imported = PackwizImporter::new()
        .import(&ImportInput::bytes("pack.zip", bytes.clone()).with_staging_dir(staging.path()))
        .await
        .expect("import bytes");
    assert_eq!(imported.lock.stage, LockStage::Final);
    assert_eq!(imported.lock.artifacts.len(), 3);
}

#[tokio::test]
async fn export_reports_metadata_it_cannot_carry() {
    let (_content, mut pack) = sample_pack();
    pack.lock.release = Some(ReleaseMetadata::draft(
        pack.lock.pack.version.clone(),
        ReleaseChannel::Stable,
    ));
    pack.manifest.java = Some(JavaRequirement::exact(21));

    let out = tempfile::tempdir().expect("out");
    let destination = out.path().join("project");
    let exported = PackwizExporter::new()
        .export(&pack, ExportOptions::default().into_directory(&destination))
        .await
        .expect("export with report");

    assert!(exported.loss_report.is_loss());
    assert!(
        exported
            .loss_report
            .entries()
            .iter()
            .any(|entry| entry.reason.contains("release"))
    );
    assert!(
        exported
            .loss_report
            .entries()
            .iter()
            .any(|entry| entry.reason.contains("Java"))
    );
    assert!(
        exported
            .loss_report
            .count(pack_format_api::LossLevel::NeedsUserDecision)
            >= 2
    );
}

#[tokio::test]
async fn export_refuses_a_git_artifact_with_a_blocking_report() {
    let (_content, mut pack) = sample_pack();
    pack.lock.artifacts.push(Artifact {
        id: ArtifactId::new("git-mod").expect("id"),
        kind: ArtifactKind::Mod,
        target: "mods/git.jar".to_owned(),
        side: Side::Both,
        required: true,
        size: 5,
        hashes: ArtifactHashes::from_sha256(sha256(b"git")),
        source: ArtifactSource::Git {
            repository: "https://example.org/repo.git".to_owned(),
            commit: "a".repeat(40),
            path: "mods/git.jar".to_owned(),
        },
        metadata: None,
    });
    pack.lock
        .artifacts
        .sort_by(|left, right| left.id.cmp(&right.id));

    let out = tempfile::tempdir().expect("out");
    let destination = out.path().join("project");
    let error = PackwizExporter::new()
        .export(&pack, ExportOptions::default().into_directory(&destination))
        .await
        .expect_err("git loss");
    match error {
        FormatError::LossExceeded { report, .. } => {
            assert!(report.is_blocking());
            assert!(
                report
                    .entries()
                    .iter()
                    .any(|entry| entry.reason.contains("git"))
            );
        }
        other => panic!("expected loss report, got {other:?}"),
    }
    assert!(
        !destination.exists(),
        "a strict export must not leave a partial target"
    );
}

#[tokio::test]
async fn export_to_a_non_empty_directory_is_rejected() {
    let (_content, pack) = sample_pack();
    let out = tempfile::tempdir().expect("out");
    fs::write(out.path().join("stale.txt"), b"stale").expect("stale");
    let error = PackwizExporter::new()
        .export(
            &pack,
            ExportOptions::default().into_directory(out.path().to_path_buf()),
        )
        .await
        .expect_err("non-empty");
    assert_eq!(error.code(), "destination_not_empty");
}

#[test]
fn export_capabilities_are_honest() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let capabilities = runtime.block_on(PackwizExporter::new().capabilities());
    assert!(capabilities.metadata.is_usable());
    assert!(capabilities.exact_pins.is_usable());
    assert!(capabilities.side_rules.client.is_usable());
    assert!(capabilities.side_rules.server.is_usable());
    assert!(!capabilities.channels.is_usable());
    assert!(!capabilities.merge_rules.is_usable());
    assert!(capabilities.provider_sources.modrinth.is_usable());
    assert!(capabilities.provider_sources.curseforge.is_usable());
}
