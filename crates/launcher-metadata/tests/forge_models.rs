//! Forge/NeoForge installer model tests over real installer documents.
//!
//! The fixtures are the real `install_profile.json` / `version.json` bytes extracted from the
//! published installer jars, so the tests exercise actual processor lists and data maps rather
//! than a reduced toy schema.

mod support;

use launcher_metadata::{
    DataValue, InstallProfile, InstallProfileKind, InstallerArchive, InstallerLimits,
    InstallerVersionJson, MavenArtifact, MavenMetadata, ProcessorSide, ProcessorVariable,
    Promotions, Template, TemplateContext,
};
use support::zip::{zip_bytes, zip_with_symlink};

const FORGE_1_8_9_PROFILE: &str = include_str!("fixtures/forge_install_profile_1_8_9.json");
const FORGE_1_12_2_PROFILE: &str = include_str!("fixtures/forge_install_profile_1_12_2.json");
const FORGE_1_12_2_VERSION: &str = include_str!("fixtures/forge_version_1_12_2.json");
const FORGE_1_16_5_PROFILE: &str = include_str!("fixtures/forge_install_profile_1_16_5.json");
const FORGE_1_20_1_PROFILE: &str = include_str!("fixtures/forge_install_profile_1_20_1.json");
const FORGE_1_20_1_VERSION: &str = include_str!("fixtures/forge_version_1_20_1.json");
const NEOFORGE_1_20_1_PROFILE: &str = include_str!("fixtures/neoforge_install_profile_1_20_1.json");
const NEOFORGE_21_PROFILE: &str = include_str!("fixtures/neoforge_install_profile_21_1_268.json");
const NEOFORGE_21_VERSION: &str = include_str!("fixtures/neoforge_version_21_1_268.json");
const PROMOTIONS: &str = include_str!("fixtures/forge_promotions_slim.json");
const FORGE_MAVEN: &str = include_str!("fixtures/forge_maven_metadata.xml");

fn installer_bytes(profile: &str, version: &str) -> Vec<u8> {
    zip_bytes(&[
        ("install_profile.json", profile.as_bytes()),
        ("version.json", version.as_bytes()),
    ])
}

#[test]
fn spec_zero_without_processors_parses() {
    let profile = InstallProfile::parse(FORGE_1_12_2_PROFILE).expect("1.12.2 profile");
    assert_eq!(profile.kind(), InstallProfileKind::Spec0);
    assert!(profile.processors.is_empty());
    assert!(profile.data.is_empty());
    assert_eq!(profile.libraries.len(), 2);
    assert_eq!(profile.minecraft_version(), Some("1.12.2"));
    assert!(profile.extra.contains_key("_comment_"));
    // 1.12.2's forge jar exists only inside the installer, so the artifact url is empty
    let forge = profile
        .libraries
        .iter()
        .find(|library| library.name.starts_with("net.minecraftforge:forge"))
        .expect("forge library");
    let artifact = forge.downloads.artifact.as_ref().expect("artifact");
    assert!(artifact.url.is_empty());

    let version = InstallerVersionJson::parse(FORGE_1_12_2_VERSION).expect("1.12.2 version");
    assert_eq!(version.parent().expect("parent"), "1.12.2");
    assert_eq!(version.main_class, "net.minecraft.launchwrapper.Launch");
    assert!(version.minecraft_arguments.is_some());
}

#[test]
fn spec_zero_with_processors_and_data_forms() {
    let profile = InstallProfile::parse(FORGE_1_16_5_PROFILE).expect("1.16.5 profile");
    assert_eq!(profile.kind(), InstallProfileKind::Spec0);
    assert_eq!(profile.processors.len(), 4);
    assert_eq!(profile.data.len(), 10);

    let data = profile.data_for(ProcessorSide::Client).expect("data");
    match data.get("MAPPINGS").expect("MAPPINGS") {
        DataValue::Library(coordinate) => {
            assert_eq!(coordinate.group, "de.oceanlabs.mcp");
            assert_eq!(coordinate.classifier.as_deref(), Some("mappings"));
            assert_eq!(coordinate.extension, "txt");
        }
        other => panic!("MAPPINGS should be a library, got {other:?}"),
    }
    assert_eq!(
        data.get("BINPATCH"),
        Some(&DataValue::InstallerPath("data/client.lzma".to_owned()))
    );
    assert_eq!(
        data.get("MC_SLIM_SHA"),
        Some(&DataValue::Literal(
            "045d6edac8fe1b004e159c49704b5b729f551079".to_owned()
        ))
    );

    let specs = profile
        .processor_specs(ProcessorSide::Client)
        .expect("processor specs");
    assert_eq!(specs.len(), 4);
    let first = &specs[0];
    assert_eq!(first.jar.group, "net.minecraftforge");
    assert!(first.args.iter().any(|arg| {
        arg.variables()
            .any(|variable| matches!(variable, ProcessorVariable::Data(key) if key == "MAPPINGS"))
    }));

    let context = TemplateContext {
        side: ProcessorSide::Client,
        root: "C:/instance".to_owned(),
        installer: "C:/cache/installer.jar".to_owned(),
        minecraft_jar: "C:/instance/client.jar".to_owned(),
        minecraft_version: "1.16.5".to_owned(),
        library_dir: "C:/instance/libraries".to_owned(),
        installer_data_dir: "C:/tmp/installer-data".to_owned(),
        data: profile.data_for(ProcessorSide::Client).expect("data"),
    };
    let resolved = first.resolve(&context).expect("resolved");
    assert_eq!(
        resolved.args[3],
        "C:/instance/libraries/de/oceanlabs/mcp/mcp_config/1.16.5-20210115.111550/\
         mcp_config-1.16.5-20210115.111550.zip"
    );
    assert_eq!(
        resolved.args[5],
        "C:/instance/libraries/de/oceanlabs/mcp/mcp_config/1.16.5-20210115.111550/\
         mcp_config-1.16.5-20210115.111550-mappings.txt"
    );

    let patcher = specs
        .iter()
        .find(|spec| spec.jar.artifact == "binarypatcher")
        .expect("binarypatcher");
    let resolved = patcher.resolve(&context).expect("patcher resolved");
    assert!(resolved.outputs.iter().any(|output| {
        output.path.ends_with("forge-1.16.5-36.2.39-client.jar")
            && output.sha1 == "07678ff3edd6990a75bf0707ad2dbb2315b8000f"
    }));
}

#[test]
fn spec_one_profile_has_server_jar_template_and_side_filter() {
    let profile = InstallProfile::parse(FORGE_1_20_1_PROFILE).expect("1.20.1 profile");
    assert_eq!(profile.kind(), InstallProfileKind::Spec1);
    assert_eq!(profile.processors.len(), 10);
    assert!(profile.path.as_deref().unwrap_or_default().is_empty());

    let server_only = profile
        .processor_specs(ProcessorSide::Server)
        .expect("server specs");
    let client_only = profile
        .processor_specs(ProcessorSide::Client)
        .expect("client specs");
    assert!(server_only.len() < profile.processors.len());
    assert!(client_only.len() < profile.processors.len());
    assert!(client_only.len() < server_only.len());

    let template = profile
        .server_jar_template()
        .expect("server jar template")
        .expect("some template");
    let context = TemplateContext {
        side: ProcessorSide::Server,
        root: "C:/server".to_owned(),
        library_dir: "C:/server/libraries".to_owned(),
        minecraft_version: "1.20.1".to_owned(),
        ..TemplateContext::default()
    };
    assert_eq!(
        template.render(&context).expect("render"),
        "C:/server/libraries/net/minecraft/server/1.20.1/server-1.20.1.jar"
    );

    let version = InstallerVersionJson::parse(FORGE_1_20_1_VERSION).expect("version");
    assert_eq!(version.id, "1.20.1-forge-47.4.10");
    assert_eq!(version.parent().expect("parent"), "1.20.1");
    assert_eq!(
        version.main_class,
        "cpw.mods.bootstraplauncher.BootstrapLauncher"
    );
}

#[test]
fn neoforge_spec_one_deltas_parse() {
    let legacy = InstallProfile::parse(NEOFORGE_1_20_1_PROFILE).expect("1.20.1 fork");
    assert_eq!(legacy.kind(), InstallProfileKind::Spec1);
    assert_eq!(legacy.profile.as_deref(), Some("forge"));
    assert_eq!(legacy.version.as_deref(), Some("1.20.1-forge-47.1.106"));

    let modern = InstallProfile::parse(NEOFORGE_21_PROFILE).expect("21.1.268");
    assert_eq!(modern.profile.as_deref(), Some("NeoForge"));
    assert_eq!(modern.processors.len(), 10);
    // NeoForge 21.x processors carry no outputs at all; that is legal
    assert!(
        modern
            .processors
            .iter()
            .all(|processor| processor.outputs.is_empty())
    );

    let version = InstallerVersionJson::parse(NEOFORGE_21_VERSION).expect("version");
    assert_eq!(version.id, "neoforge-21.1.268");
    assert_eq!(version.parent().expect("parent"), "1.21.1");
    assert_eq!(
        version.main_class,
        "cpw.mods.bootstraplauncher.BootstrapLauncher"
    );
}

#[test]
fn legacy_installer_without_version_json_uses_version_info() {
    let bytes = zip_bytes(&[("install_profile.json", FORGE_1_8_9_PROFILE.as_bytes())]);
    let archive = InstallerArchive::open(&bytes).expect("legacy archive");
    assert_eq!(archive.install_profile().kind(), InstallProfileKind::Legacy);
    assert_eq!(
        archive.version_json().id,
        "1.8.9-forge1.8.9-11.15.1.2318-1.8.9"
    );
    assert_eq!(archive.version_json().parent().expect("parent"), "1.8.9");
}

#[test]
fn archive_reads_a_real_installer_pair() {
    let bytes = installer_bytes(FORGE_1_20_1_PROFILE, FORGE_1_20_1_VERSION);
    let archive = InstallerArchive::open(&bytes).expect("archive");
    assert_eq!(archive.entry_count(), 2);
    assert!(archive.total_uncompressed() > 0);
    assert_eq!(archive.install_profile().processors.len(), 10);
    assert_eq!(archive.version_json().id, "1.20.1-forge-47.4.10");
}

#[test]
fn archive_rejects_traversal_symlink_drive_and_duplicates() {
    let traversal = zip_bytes(&[
        ("install_profile.json", FORGE_1_12_2_PROFILE.as_bytes()),
        ("../evil.txt", b"boom"),
    ]);
    assert!(InstallerArchive::open(&traversal).is_err());

    let drive = zip_bytes(&[("C:evil.txt", b"boom")]);
    assert!(InstallerArchive::open(&drive).is_err());

    let symlink = zip_with_symlink("maven/link.jar", "../../outside");
    assert!(InstallerArchive::open(&symlink).is_err());

    let duplicate = zip_bytes(&[
        ("install_profile.json", b"{}"),
        ("INSTALL_PROFILE.JSON", b"{}"),
    ]);
    assert!(InstallerArchive::open(&duplicate).is_err());
}

#[test]
fn archive_limits_and_missing_documents_are_typed() {
    let bytes = installer_bytes(FORGE_1_12_2_PROFILE, FORGE_1_12_2_VERSION);
    let limits = InstallerLimits {
        max_entries: 1,
        ..InstallerLimits::default()
    };
    assert!(
        InstallerArchive::from_reader_with_limits(std::io::Cursor::new(&bytes), limits).is_err()
    );

    let missing = zip_bytes(&[("install_profile.json", FORGE_1_12_2_PROFILE.as_bytes())]);
    assert!(InstallerArchive::open(&missing).is_err());
}

#[test]
fn malformed_profiles_are_rejected() {
    assert!(InstallProfile::parse("{\"spec\":").is_err());
    assert!(InstallProfile::parse("{\"spec\":1}").is_err());
    assert!(
        InstallProfile::parse(
            r#"{"spec":0,"profile":"forge","version":"x","minecraft":"1.12.2",
                "json":"/version.json","path":"not a coordinate","libraries":[]}"#
        )
        .is_err()
    );
    let bad_hash =
        FORGE_1_12_2_PROFILE.replace("72e1b936f56e0dd394c64caf9c86af01f64dc979", "not-a-sha1");
    assert!(InstallProfile::parse(&bad_hash).is_err());
    let zero_size = FORGE_1_12_2_PROFILE.replace("\"size\": 421086", "\"size\": 0");
    assert!(InstallProfile::parse(&zero_size).is_err());
}

#[test]
fn promotion_document_parses_and_prefers_recommended() {
    let promotions = Promotions::parse(PROMOTIONS).expect("promotions");
    assert_eq!(promotions.recommended("1.20.1"), Some("47.4.28"));
    assert_eq!(promotions.latest("1.20.1"), Some("47.4.29"));
    assert_eq!(
        promotions.maven_version("1.20.1", launcher_metadata::PromotionChannel::Recommended),
        Some("1.20.1-47.4.28".to_owned())
    );
    assert!(promotions.recommended("1.21.1").is_none());
    let games = promotions.game_versions();
    assert!(games.contains(&"1.20.1"));
    assert!(games.contains(&"1.20"));

    assert!(Promotions::parse(r#"{"promos":{}}"#).is_err());
    assert!(Promotions::parse(r#"{"promos":{"1.20.1-latest":"a/b"}}"#).is_err());
}

#[test]
fn maven_metadata_parses_listing_and_rejects_garbage() {
    let metadata = MavenMetadata::parse(FORGE_MAVEN).expect("maven metadata");
    assert_eq!(metadata.group_id, "net.minecraftforge");
    assert_eq!(metadata.artifact_id, "forge");
    assert_eq!(metadata.release.as_deref(), Some("26.3-66.1.9"));
    assert!(
        metadata
            .versions
            .iter()
            .any(|version| version == "1.20.1-47.4.29")
    );
    assert!(
        metadata
            .versions
            .iter()
            .any(|version| version == "1.8.9-11.15.1.2318-1.8.9")
    );

    assert!(MavenMetadata::parse("<metadata><versioning>").is_err());
    assert!(MavenMetadata::parse("<metadata></metadata>").is_err());
    assert!(
        MavenMetadata::parse(
            "<metadata><groupId>g</groupId><artifactId>a</artifactId>\
             <versioning><versions></versions></versioning></metadata>"
        )
        .is_err()
    );
}

#[test]
fn maven_artifact_and_template_helpers_stay_typed() {
    let artifact =
        MavenArtifact::parse("net.minecraftforge:installertools:1.4.1").expect("coordinate");
    assert_eq!(
        artifact.path(),
        "net/minecraftforge/installertools/1.4.1/installertools-1.4.1.jar"
    );
    let sidecar = artifact
        .sidecar_url(
            &url::Url::parse("https://maven.minecraftforge.net/").expect("base"),
            launcher_utils::HashAlgorithm::Sha1,
        )
        .expect("sidecar");
    assert!(sidecar.as_str().ends_with("installertools-1.4.1.jar.sha1"));

    let template = Template::parse("[net.minecraftforge:installertools:1.4.1]")
        .expect("inline library template");
    let context = TemplateContext {
        library_dir: "libraries".to_owned(),
        ..TemplateContext::default()
    };
    assert_eq!(
        template.render(&context).expect("render"),
        "libraries/net/minecraftforge/installertools/1.4.1/installertools-1.4.1.jar"
    );
}
