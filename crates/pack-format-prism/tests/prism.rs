//! End-to-end tests for the Prism / MultiMC adapter.
//!
//! Fixtures are real ZIPs built with the same writer the exporter uses, so the
//! safety gate, detection and import all see the layout a Prism export produces.

use std::collections::BTreeSet;
use std::fs;
use std::io::{Cursor, Read, Write};

use pack_core::{ArtifactSource, LoaderType};
use pack_format_api::{
    ExportOptions, FormatKind, ImportInput, NormalizedPack, PackExporter, PackImporter,
};
use pack_format_prism::{
    ComponentRole, GameDirectory, PrismExportOptions, PrismExporter, PrismImport,
    PrismImportOptions, PrismImporter,
};
use tempfile::TempDir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipArchive, ZipWriter};

fn entry(name: &str, data: impl Into<Vec<u8>>) -> (String, Vec<u8>) {
    (name.to_owned(), data.into())
}

fn zip_of(entries: Vec<(String, Vec<u8>)>) -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(6))
        .unix_permissions(0o644)
        .last_modified_time(DateTime::default());
    for (name, data) in entries {
        writer.start_file(name, options).expect("start entry");
        writer.write_all(&data).expect("write entry");
    }
    writer.finish().expect("finish zip").into_inner()
}

fn mmc_pack(extra_components: &[&str]) -> Vec<u8> {
    let mut components =
        vec![r#"{"uid":"net.minecraft","version":"1.20.1","important":true}"#.to_owned()];
    components.extend(
        extra_components
            .iter()
            .map(|component| (*component).to_owned()),
    );
    format!(
        r#"{{"formatVersion":1,"components":[{}]}}"#,
        components.join(",")
    )
    .into_bytes()
}

fn fixture(components: &[&str], game_dir: &str, files: &[(&str, &[u8])]) -> Vec<(String, Vec<u8>)> {
    let mut entries = vec![
        entry(
            "instance.cfg",
            b"InstanceType=OneSix\nname=Test Pack\n".to_vec(),
        ),
        entry("mmc-pack.json", mmc_pack(components)),
    ];
    for (path, data) in files {
        entries.push(entry(&format!("{game_dir}/{path}"), (*data).to_vec()));
    }
    entries
}

async fn import_with_options(
    entries: Vec<(String, Vec<u8>)>,
    options: PrismImportOptions,
) -> Result<(TempDir, PrismImport), pack_format_api::FormatError> {
    let staging = tempfile::tempdir().expect("staging");
    let input = ImportInput::bytes("fixture.zip", zip_of(entries)).with_staging_dir(staging.path());
    let imported = PrismImporter::with_options(options)
        .import_with_report(&input)
        .await?;
    Ok((staging, imported))
}

async fn import_bytes(
    bytes: Vec<u8>,
) -> Result<(TempDir, NormalizedPack), pack_format_api::FormatError> {
    let staging = tempfile::tempdir().expect("staging");
    let input = ImportInput::bytes("fixture.zip", bytes).with_staging_dir(staging.path());
    let pack = PrismImporter::new().import(&input).await?;
    Ok((staging, pack))
}

fn artifact_targets(pack: &NormalizedPack) -> Vec<String> {
    pack.lock
        .artifacts
        .iter()
        .map(|artifact| artifact.target.clone())
        .collect()
}

fn override_paths(pack: &NormalizedPack) -> Vec<String> {
    pack.lock
        .overrides
        .common
        .iter()
        .map(|entry| entry.path.clone())
        .collect()
}

fn zip_entries(bytes: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut archive = ZipArchive::new(Cursor::new(bytes)).expect("zip");
    let mut entries = Vec::new();
    for index in 0..archive.len() {
        let mut file = archive.by_index(index).expect("entry");
        let name = file.name().expect("name").into_owned();
        let mut data = Vec::new();
        file.read_to_end(&mut data).expect("read");
        entries.push((name, data));
    }
    entries
}

#[tokio::test]
async fn detects_archives_and_directories() {
    let importer = PrismImporter::new();
    let bytes = zip_of(fixture(&[], "minecraft", &[("mods/a.jar", b"jar")]));
    let result = importer
        .detect(&ImportInput::bytes("instance.zip", bytes))
        .await
        .expect("detect bytes");
    assert_eq!(result.format, FormatKind::Prism);
    assert!(result.is_confident());
    assert!(result.evidence("mmc_pack.parses").is_some());
    assert!(result.evidence("marker.game_dir").is_some());

    let temp = tempfile::tempdir().expect("tmp");
    fs::create_dir_all(temp.path().join("minecraft/mods")).expect("dirs");
    fs::write(temp.path().join("mmc-pack.json"), mmc_pack(&[])).expect("pack");
    fs::write(temp.path().join("instance.cfg"), "name=Dir Pack\n").expect("cfg");
    fs::write(temp.path().join("minecraft/mods/a.jar"), b"jar").expect("mod");
    let result = importer
        .detect(&ImportInput::directory(temp.path()))
        .await
        .expect("detect dir");
    assert_eq!(result.format, FormatKind::Prism);
    assert!(result.is_confident());
}

#[tokio::test]
async fn detection_ignores_nested_decoys() {
    let bytes = zip_of(vec![
        entry("wrapped/instance.cfg", b"name=Nested\n".to_vec()),
        entry("wrapped/mmc-pack.json", mmc_pack(&[])),
        entry("wrapped/minecraft/mods/a.jar", b"jar".to_vec()),
    ]);
    let result = PrismImporter::new()
        .detect(&ImportInput::bytes("decoy.zip", bytes.clone()))
        .await
        .expect("detect");
    assert_eq!(result.format, FormatKind::Unknown);
    assert!(result.evidence("marker.nested").is_some());

    let error = import_bytes(bytes).await.expect_err("nested import");
    assert_eq!(error.code(), "not_recognized");
}

#[tokio::test]
async fn maps_vanilla_and_every_supported_loader() {
    let cases: &[(&str, Option<(LoaderType, &str)>)] = &[
        ("", None),
        (
            r#"{"uid":"net.fabricmc.fabric-loader","version":"0.15.0"}"#,
            Some((LoaderType::Fabric, "0.15.0")),
        ),
        (
            r#"{"uid":"org.quiltmc.quilt-loader","version":"0.23.0"}"#,
            Some((LoaderType::Quilt, "0.23.0")),
        ),
        (
            r#"{"uid":"net.minecraftforge","version":"47.2.0"}"#,
            Some((LoaderType::Forge, "47.2.0")),
        ),
        (
            r#"{"uid":"net.neoforged","version":"21.1.80"}"#,
            Some((LoaderType::NeoForge, "21.1.80")),
        ),
    ];

    for (component, expected) in cases {
        let components: &[&str] = if component.is_empty() {
            &[]
        } else {
            std::slice::from_ref(component)
        };
        let (_staging, pack) = import_bytes(zip_of(fixture(
            components,
            "minecraft",
            &[("mods/a.jar", b"jar")],
        )))
        .await
        .expect("import");

        assert_eq!(pack.manifest.game.version, "1.20.1");
        match expected {
            None => {
                assert!(pack.manifest.loader.is_none());
                assert!(pack.lock.runtime.loader.is_none());
            }
            Some((kind, version)) => {
                let manifest_loader = pack.manifest.loader.as_ref().expect("manifest loader");
                assert_eq!(manifest_loader.loader_type, *kind);
                assert_eq!(manifest_loader.version, *version);
                let lock_loader = pack.lock.runtime.loader.as_ref().expect("lock loader");
                assert_eq!(lock_loader.loader_type, *kind);
                assert_eq!(lock_loader.version, *version);
            }
        }
    }
}

#[tokio::test]
async fn unknown_components_are_preserved_in_the_report() {
    let (_staging, imported) = import_with_options(
        fixture(
            &[
                r#"{"uid":"org.lwjgl3","version":"3.3.1","dependencyOnly":true}"#,
                r#"{"uid":"net.adoptium.java","version":"17.0.8","cachedName":"Java 17"}"#,
            ],
            "minecraft",
            &[("mods/a.jar", b"jar")],
        ),
        PrismImportOptions::new(),
    )
    .await
    .expect("import");

    let unknown: BTreeSet<_> = imported
        .diagnostics
        .unknown_components
        .iter()
        .map(|component| component.uid.as_str())
        .collect();
    assert_eq!(unknown, BTreeSet::from(["net.adoptium.java", "org.lwjgl3"]));
    assert_eq!(imported.diagnostics.components.len(), 3);
    assert!(
        imported
            .pack
            .warnings
            .iter()
            .any(|warning| warning.contains("org.lwjgl3"))
    );
    assert_eq!(imported.pack.lock.artifacts.len(), 1);

    let cached = imported
        .diagnostics
        .unknown_components
        .iter()
        .find(|component| component.uid == "net.adoptium.java")
        .expect("adoptium");
    assert_eq!(cached.cached_name.as_deref(), Some("Java 17"));
    assert_eq!(cached.role, ComponentRole::Unknown);
}

#[tokio::test]
async fn user_data_is_excluded_by_default_and_optional() {
    let files: &[(&str, &[u8])] = &[
        ("mods/a.jar", b"jar"),
        ("config/a.json", b"{}\n"),
        ("saves/world/level.dat", b"level"),
        ("screenshots/shot.png", b"png"),
        ("logs/latest.log", b"log"),
        ("crash-reports/crash.txt", b"boom"),
        ("options.txt", b"fov:90\n"),
        ("servers.dat", b"servers"),
        ("usercache.json", b"[]"),
        ("launcher_accounts.json", b"{}"),
    ];

    let (_staging, imported) =
        import_with_options(fixture(&[], "minecraft", files), PrismImportOptions::new())
            .await
            .expect("default import");
    assert_eq!(artifact_targets(&imported.pack), ["mods/a.jar"]);
    assert_eq!(override_paths(&imported.pack), ["config/a.json"]);

    let ignored: BTreeSet<_> = imported
        .diagnostics
        .ignored
        .iter()
        .map(|entry| entry.path.as_str())
        .collect();
    for name in [
        "saves",
        "screenshots",
        "logs",
        "crash-reports",
        "options.txt",
        "servers.dat",
        "usercache.json",
        "launcher_accounts.json",
    ] {
        assert!(ignored.contains(name), "{name} should be reported");
    }
    assert!(
        imported
            .diagnostics
            .non_portable_paths
            .contains(&"saves".to_owned())
    );
    assert!(
        imported
            .pack
            .warnings
            .iter()
            .any(|warning| warning.contains("local user data"))
    );

    let (_staging, imported) = import_with_options(
        fixture(&[], "minecraft", files),
        PrismImportOptions::new().with_user_data(),
    )
    .await
    .expect("user data import");
    let targets: BTreeSet<_> = artifact_targets(&imported.pack).into_iter().collect();
    for expected in [
        "mods/a.jar",
        "saves/world/level.dat",
        "screenshots/shot.png",
        "logs/latest.log",
        "crash-reports/crash.txt",
        "options.txt",
        "servers.dat",
        "usercache.json",
        "launcher_accounts.json",
    ] {
        assert!(targets.contains(expected), "{expected} should be imported");
    }
    assert_eq!(override_paths(&imported.pack), ["config/a.json"]);
}

#[tokio::test]
async fn path_traversal_is_rejected_by_the_archive_gate() {
    let mut entries = fixture(&[], "minecraft", &[("mods/a.jar", b"jar")]);
    entries.push(entry("../evil.txt", b"evil".to_vec()));
    let staging = tempfile::tempdir().expect("staging");
    let error = PrismImporter::new()
        .import(
            &ImportInput::bytes("hostile.zip", zip_of(entries)).with_staging_dir(staging.path()),
        )
        .await
        .expect_err("traversal");
    assert_eq!(error.code(), "security");
}

#[tokio::test]
async fn malformed_documents_are_typed_errors() {
    let mut bad_cfg = fixture(&[], "minecraft", &[("mods/a.jar", b"jar")]);
    bad_cfg.retain(|(name, _)| name != "instance.cfg");
    bad_cfg.push(entry(
        "instance.cfg",
        b"InstanceType=OneSix\nbroken\n".to_vec(),
    ));
    let error = import_bytes(zip_of(bad_cfg)).await.expect_err("cfg");
    assert_eq!(error.code(), "invalid_input");
    assert!(error.to_string().contains("key=value"));

    let mut bad_json = fixture(&[], "minecraft", &[("mods/a.jar", b"jar")]);
    bad_json.retain(|(name, _)| name != "mmc-pack.json");
    bad_json.push(entry("mmc-pack.json", b"{\"formatVersion\":1,".to_vec()));
    let error = import_bytes(zip_of(bad_json)).await.expect_err("json");
    assert_eq!(error.code(), "json");

    let mut future = fixture(&[], "minecraft", &[("mods/a.jar", b"jar")]);
    future.retain(|(name, _)| name != "mmc-pack.json");
    future.push(entry(
        "mmc-pack.json",
        b"{\"formatVersion\":2,\"components\":[]}".to_vec(),
    ));
    let error = import_bytes(zip_of(future)).await.expect_err("future");
    assert_eq!(error.code(), "unsupported");
}

#[tokio::test]
async fn export_is_deterministic_and_physical() {
    let (_staging, pack) = import_bytes(zip_of(fixture(
        &[r#"{"uid":"net.fabricmc.fabric-loader","version":"0.15.0"}"#],
        "minecraft",
        &[("mods/a.jar", b"jar"), ("config/a.json", b"{}\n")],
    )))
    .await
    .expect("import");

    let exporter = PrismExporter::new();
    let first = exporter
        .export(&pack.resolved(), ExportOptions::default())
        .await
        .expect("export one");
    let second = exporter
        .export(&pack.resolved(), ExportOptions::default())
        .await
        .expect("export two");
    let first_bytes = first.location.as_bytes().expect("bytes");
    let second_bytes = second.location.as_bytes().expect("bytes");
    assert_eq!(first_bytes, second_bytes);
    assert!(
        first.loss_report.is_empty(),
        "{}",
        first.loss_report.summary()
    );

    let names: BTreeSet<_> = zip_entries(first_bytes)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert!(names.contains("instance.cfg"));
    assert!(names.contains("mmc-pack.json"));
    assert!(names.contains("minecraft/mods/a.jar"));
    assert!(names.contains("minecraft/config/a.json"));
    assert!(!names.contains("minecraft/options.txt"));

    let cfg = zip_entries(first_bytes)
        .into_iter()
        .find(|(name, _)| name == "instance.cfg")
        .expect("cfg")
        .1;
    let cfg = String::from_utf8(cfg).expect("utf8");
    assert!(cfg.contains("InstanceType=OneSix"));
    assert!(cfg.contains("name=Test Pack"));

    let wire = zip_entries(first_bytes)
        .into_iter()
        .find(|(name, _)| name == "mmc-pack.json")
        .expect("pack")
        .1;
    let wire: serde_json::Value = serde_json::from_slice(&wire).expect("json");
    assert_eq!(wire["formatVersion"], 1);
    assert_eq!(wire["components"][0]["uid"], "net.minecraft");
    assert_eq!(wire["components"][1]["uid"], "net.fabricmc.fabric-loader");
    assert_eq!(wire["components"][1]["version"], "0.15.0");
}

#[tokio::test]
async fn roundtrip_is_semantically_identical() {
    let (_staging, pack) = import_bytes(zip_of(fixture(
        &[r#"{"uid":"net.minecraftforge","version":"47.2.0"}"#],
        "minecraft",
        &[
            ("mods/a.jar", b"jar"),
            ("resourcepacks/p.zip", b"pack"),
            ("config/a.json", b"{}\n"),
            ("saves/world/level.dat", b"level"),
        ],
    )))
    .await
    .expect("import");

    let exported = PrismExporter::new()
        .export(&pack.resolved(), ExportOptions::default())
        .await
        .expect("export");
    let bytes = exported.location.as_bytes().expect("bytes").to_vec();

    let staging = tempfile::tempdir().expect("staging");
    let reimported = PrismImporter::new()
        .import(&ImportInput::bytes("roundtrip.zip", bytes).with_staging_dir(staging.path()))
        .await
        .expect("reimport");

    assert_eq!(reimported.lock, pack.lock);
    assert_eq!(reimported.manifest.game, pack.manifest.game);
    assert_eq!(reimported.manifest.loader, pack.manifest.loader);
    assert_eq!(
        reimported.overrides.common.files,
        pack.overrides.common.files
    );
}

#[tokio::test]
async fn directory_import_reads_in_place() {
    let temp = tempfile::tempdir().expect("tmp");
    fs::create_dir_all(temp.path().join("minecraft/mods")).expect("dirs");
    fs::write(temp.path().join("mmc-pack.json"), mmc_pack(&[])).expect("pack");
    fs::write(temp.path().join("instance.cfg"), "name=Dir Pack\n").expect("cfg");
    fs::write(temp.path().join("minecraft/mods/a.jar"), b"jar").expect("mod");

    let pack = PrismImporter::new()
        .import(&ImportInput::directory(temp.path()))
        .await
        .expect("import dir");
    assert_eq!(
        pack.content_root,
        fs::canonicalize(temp.path()).expect("canonical")
    );
    assert_eq!(artifact_targets(&pack), ["mods/a.jar"]);
    assert_eq!(
        pack.lock.artifacts[0].source,
        ArtifactSource::Embedded {
            path: "minecraft/mods/a.jar".to_owned()
        }
    );
}

#[tokio::test]
async fn dot_minecraft_layout_is_imported() {
    let (_staging, imported) = import_with_options(
        fixture(&[], ".minecraft", &[("mods/a.jar", b"jar")]),
        PrismImportOptions::new(),
    )
    .await
    .expect("import");
    assert_eq!(
        imported.diagnostics.game_dir,
        Some(GameDirectory::DotMinecraft)
    );
    assert_eq!(artifact_targets(&imported.pack), ["mods/a.jar"]);
    assert_eq!(
        imported.pack.lock.artifacts[0].source,
        ArtifactSource::Embedded {
            path: ".minecraft/mods/a.jar".to_owned()
        }
    );
}

#[tokio::test]
async fn both_game_directories_use_minecraft_and_report_the_other() {
    let mut entries = fixture(&[], "minecraft", &[("mods/a.jar", b"jar")]);
    entries.push(entry(".minecraft/mods/b.jar", b"other".to_vec()));
    let (_staging, imported) = import_with_options(entries, PrismImportOptions::new())
        .await
        .expect("import");
    assert_eq!(
        imported.diagnostics.game_dir,
        Some(GameDirectory::Minecraft)
    );
    assert_eq!(artifact_targets(&imported.pack), ["mods/a.jar"]);
    assert!(
        imported
            .diagnostics
            .ignored
            .iter()
            .any(|entry| entry.path == ".minecraft")
    );
    assert!(
        imported
            .pack
            .warnings
            .iter()
            .any(|warning| warning.contains("both"))
    );
}

#[tokio::test]
async fn unknown_top_level_and_patches_are_reported() {
    let mut entries = fixture(&[], "minecraft", &[("mods/a.jar", b"jar")]);
    entries.push(entry("minecraft/kubejs/server.js", b"script".to_vec()));
    entries.push(entry("patches/custom.json", b"{}".to_vec()));

    let (_staging, imported) = import_with_options(entries, PrismImportOptions::new())
        .await
        .expect("import");
    assert_eq!(artifact_targets(&imported.pack), ["mods/a.jar"]);
    assert!(
        imported
            .diagnostics
            .ignored
            .iter()
            .any(|entry| entry.path == "kubejs")
    );
    assert_eq!(imported.diagnostics.patches, ["custom.json"]);
    assert!(
        imported
            .pack
            .warnings
            .iter()
            .any(|warning| warning.contains("kubejs"))
    );
    assert!(
        imported
            .pack
            .warnings
            .iter()
            .any(|warning| warning.contains("patches"))
    );
}

#[tokio::test]
async fn remote_artifacts_cannot_be_exported_physically() {
    let (_staging, pack) =
        import_bytes(zip_of(fixture(&[], "minecraft", &[("mods/a.jar", b"jar")])))
            .await
            .expect("import");
    let mut resolved = pack.resolved();
    resolved.lock.artifacts[0].source = ArtifactSource::Direct {
        url: "https://example.org/a.jar".to_owned(),
    };

    let error = PrismExporter::new()
        .export(&resolved, ExportOptions::default())
        .await
        .expect_err("remote artifact");
    assert_eq!(error.code(), "loss_exceeded");
}

#[tokio::test]
async fn embedded_export_can_be_disabled() {
    let (_staging, pack) =
        import_bytes(zip_of(fixture(&[], "minecraft", &[("mods/a.jar", b"jar")])))
            .await
            .expect("import");
    let options = ExportOptions {
        include_embedded: false,
        ..ExportOptions::default()
    };
    let error = PrismExporter::new()
        .export(&pack.resolved(), options)
        .await
        .expect_err("blocked");
    assert_eq!(error.code(), "loss_exceeded");
}

#[tokio::test]
async fn empty_portable_files_are_reported_and_skipped() {
    let (_staging, imported) = import_with_options(
        fixture(
            &[],
            "minecraft",
            &[("mods/empty.jar", b""), ("mods/a.jar", b"jar")],
        ),
        PrismImportOptions::new(),
    )
    .await
    .expect("import");
    assert_eq!(artifact_targets(&imported.pack), ["mods/a.jar"]);
    assert!(
        imported
            .pack
            .warnings
            .iter()
            .any(|warning| warning.contains("mods/empty.jar"))
    );
}

#[tokio::test]
async fn export_can_target_the_multimc_layout() {
    let (_staging, pack) =
        import_bytes(zip_of(fixture(&[], "minecraft", &[("mods/a.jar", b"jar")])))
            .await
            .expect("import");
    let exporter = PrismExporter::with_options(PrismExportOptions::new().with_dot_minecraft());
    let exported = exporter
        .export(&pack.resolved(), ExportOptions::default())
        .await
        .expect("export");
    let names: BTreeSet<_> = zip_entries(exported.location.as_bytes().expect("bytes"))
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert!(names.contains(".minecraft/mods/a.jar"));
    assert!(!names.contains("minecraft/mods/a.jar"));
}

#[tokio::test]
async fn export_into_a_directory_writes_the_same_tree() {
    let (_staging, pack) =
        import_bytes(zip_of(fixture(&[], "minecraft", &[("mods/a.jar", b"jar")])))
            .await
            .expect("import");
    let destination = tempfile::tempdir().expect("destination");
    let options = ExportOptions::default().into_directory(destination.path());
    let exported = PrismExporter::new()
        .export(&pack.resolved(), options)
        .await
        .expect("export dir");
    match exported.location {
        pack_format_api::ExportLocation::Directory(path) => {
            assert_eq!(path, destination.path());
        }
        pack_format_api::ExportLocation::Bytes(_) => panic!("expected a directory"),
    }
    assert!(destination.path().join("instance.cfg").is_file());
    assert!(destination.path().join("mmc-pack.json").is_file());
    assert!(destination.path().join("minecraft/mods/a.jar").is_file());
}
