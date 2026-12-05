//! Pure model tests for Fabric/Quilt loader metadata.
//!
//! Fixtures are real response bodies (or real slices of them) captured from
//! `meta.fabricmc.net/v2` and `meta.quiltmc.org/v3`, so the shapes here are what the providers
//! actually send, including opaque 26.x game ids and hashless libraries.

use launcher_metadata::mojang::version::Argument;
use launcher_metadata::{
    LoaderChannel, LoaderGameVersion, LoaderInstaller, LoaderProfile, LoaderVersion, MetadataError,
    ProfileLibrary, VersionId, VersionJson,
};
use launcher_utils::HashAlgorithm;

const FABRIC_GAME: &str = include_str!("fixtures/fabric_game_versions.json");
const FABRIC_LOADER: &str = include_str!("fixtures/fabric_loader_versions.json");
const FABRIC_INSTALLER: &str = include_str!("fixtures/fabric_installer_versions.json");
const FABRIC_PROFILE: &str = include_str!("fixtures/fabric_profile_26_3.json");
const QUILT_GAME: &str = include_str!("fixtures/quilt_game_versions.json");
const QUILT_LOADER: &str = include_str!("fixtures/quilt_loader_versions.json");
const QUILT_INSTALLER: &str = include_str!("fixtures/quilt_installer_versions.json");
const QUILT_PROFILE: &str = include_str!("fixtures/quilt_profile_26_3.json");
const QUILT_PROFILE_1_21_1: &str = include_str!("fixtures/quilt_profile_1_21_1.json");
const VERSION_26_3: &str = include_str!("fixtures/version_26_3.json");

fn fabric_profile() -> LoaderProfile {
    LoaderProfile::parse(FABRIC_PROFILE).expect("fabric profile parses")
}

fn quilt_profile() -> LoaderProfile {
    LoaderProfile::parse(QUILT_PROFILE).expect("quilt profile parses")
}

fn parent() -> VersionJson {
    VersionJson::parse(VERSION_26_3).expect("vanilla 26.3 parses")
}

#[test]
fn fabric_game_list_keeps_opaque_ids_and_stability() {
    let versions = LoaderGameVersion::parse_list(FABRIC_GAME).unwrap();
    assert_eq!(versions[0].version, "26.4-rc-1");
    assert!(!versions[0].stable);
    assert!(
        versions
            .iter()
            .any(|version| version.version == "26.3" && version.stable)
    );
}

#[test]
fn quilt_game_list_has_stability() {
    let versions = LoaderGameVersion::parse_list(QUILT_GAME).unwrap();
    assert!(
        versions
            .iter()
            .any(|version| version.version == "26.3" && version.stable)
    );
}

#[test]
fn fabric_loader_list_maps_stable_flags() {
    let versions = LoaderVersion::parse_list(FABRIC_LOADER).unwrap();
    assert_eq!(versions[0].version, "0.20.1");
    assert_eq!(versions[0].channel, LoaderChannel::Stable);
    assert!(versions[0].channel.is_stable());
    assert_eq!(versions[1].channel, LoaderChannel::Unstable);
    assert_eq!(versions[0].maven, "net.fabricmc:fabric-loader:0.20.1");
    assert_eq!(versions[0].build, Some(1));
    // Fabric publishes no size/digests for loader entries
    assert_eq!(versions[0].file_size, None);
    assert!(versions[0].hashes.is_empty());
}

#[test]
fn quilt_loader_list_has_no_stable_flag() {
    let versions = LoaderVersion::parse_list(QUILT_LOADER).unwrap();
    assert_eq!(versions[0].version, "0.31.0-beta.6");
    for version in &versions {
        assert_eq!(
            version.channel,
            LoaderChannel::Unknown,
            "quilt v3 must not be read as stable or unstable"
        );
        assert!(!version.channel.is_stable());
    }
    // Quilt does publish size and three digests on loader entries
    assert_eq!(versions[0].file_size, Some(3_221_767));
    assert_eq!(
        versions[0].hashes.sha256.as_deref(),
        Some("f14bf8d5ec41be892f161526d2bc509ef3f7eea4184ce02d071b818fe56ab5ee")
    );
}

#[test]
fn installer_lists_parse_for_both_providers() {
    let fabric = LoaderInstaller::parse_list(FABRIC_INSTALLER).unwrap();
    assert_eq!(fabric[0].version, "1.1.2");
    assert_eq!(fabric[0].channel, LoaderChannel::Stable);
    assert!(fabric[0].hashes.is_empty());

    let quilt = LoaderInstaller::parse_list(QUILT_INSTALLER).unwrap();
    assert_eq!(quilt[0].version, "0.15.1");
    assert_eq!(quilt[0].channel, LoaderChannel::Unknown);
    assert_eq!(quilt[0].file_size, Some(8_734_533));
    assert_eq!(
        quilt[0].hashes.sha1.as_deref(),
        Some("e4c4e80c91c94d999ffe3468ec2043792b841051")
    );
}

#[test]
fn fabric_profile_parses_and_keeps_complete_digests() {
    let profile = fabric_profile();
    profile
        .validate_for("fabric-loader-", "26.3", "0.20.1")
        .unwrap();
    assert_eq!(profile.id, "fabric-loader-0.20.1-26.3");
    assert_eq!(profile.inherits_from, "26.3");
    assert_eq!(
        profile.main_class,
        "net.fabricmc.loader.impl.launch.knot.KnotClient"
    );
    assert_eq!(profile.libraries.len(), 7);

    let asm = &profile.libraries[0];
    assert!(asm.has_inline_digests());
    assert!(!asm.needs_sidecar_verification());
    assert_eq!(asm.size, Some(126_151));
    assert_eq!(
        asm.sha256.as_deref(),
        Some("ed825d10ab1399c8c0cb669e688cf0c8c82629b4c8399b58352b68e92ca10fcb")
    );

    // Fabric's own loader jar is hashless even though the rest of the list is complete
    let loader = profile
        .libraries
        .iter()
        .find(|library| library.name == "net.fabricmc:fabric-loader:0.20.1")
        .unwrap();
    assert!(!loader.has_inline_digests());
    assert!(loader.needs_sidecar_verification());
    assert_eq!(
        profile
            .libraries_needing_sidecar_verification()
            .map(|library| library.name.as_str())
            .collect::<Vec<_>>(),
        vec!["net.fabricmc:fabric-loader:0.20.1"]
    );
}

#[test]
fn quilt_profile_marks_every_library_hashless() {
    let profile = quilt_profile();
    profile
        .validate_for("quilt-loader-", "26.3", "0.31.0-beta.6")
        .unwrap();
    assert_eq!(profile.libraries.len(), 9);
    for library in &profile.libraries {
        assert!(
            library.needs_sidecar_verification(),
            "{} must need a sidecar",
            library.name
        );
        assert_eq!(library.size, None);
        assert!(!library.has_inline_digests());
    }
    assert_eq!(
        profile.libraries_needing_sidecar_verification().count(),
        profile.libraries.len()
    );
}

#[test]
fn quilt_1_21_1_profile_pulls_hashed_and_intermediary() {
    let profile = LoaderProfile::parse(QUILT_PROFILE_1_21_1).unwrap();
    profile
        .validate_for("quilt-loader-", "1.21.1", "0.31.0-beta.6")
        .unwrap();
    let names = profile
        .libraries
        .iter()
        .map(|library| library.name.as_str())
        .collect::<Vec<_>>();
    assert!(names.contains(&"org.quiltmc:hashed:1.21.1"));
    assert!(names.contains(&"net.fabricmc:intermediary:1.21.1"));
    assert!(
        profile
            .libraries
            .iter()
            .all(|library| library.size.is_none())
    );
}

#[test]
fn sidecar_url_is_derived_from_the_maven_coordinate() {
    let profile = fabric_profile();
    let asm = &profile.libraries[0];
    assert_eq!(
        asm.artifact_url().unwrap().as_str(),
        "https://maven.fabricmc.net/org/ow2/asm/asm/9.10.1/asm-9.10.1.jar"
    );
    assert_eq!(
        asm.sidecar_url(HashAlgorithm::Sha1).unwrap().as_str(),
        "https://maven.fabricmc.net/org/ow2/asm/asm/9.10.1/asm-9.10.1.jar.sha1"
    );
    assert_eq!(
        asm.sidecar_url(HashAlgorithm::Sha256).unwrap().as_str(),
        "https://maven.fabricmc.net/org/ow2/asm/asm/9.10.1/asm-9.10.1.jar.sha256"
    );

    let quilt = quilt_profile();
    let json5 = quilt
        .libraries
        .iter()
        .find(|library| library.name.starts_with("org.quiltmc:quilt-json5:"))
        .unwrap();
    assert_eq!(
        json5.sidecar_url(HashAlgorithm::Sha1).unwrap().as_str(),
        "https://maven.quiltmc.org/repository/release/org/quiltmc/quilt-json5/1.0.4+final/\
         quilt-json5-1.0.4+final.jar.sha1"
    );
}

#[test]
fn maven_base_without_trailing_slash_still_joins() {
    let library = ProfileLibrary {
        name: "net.fabricmc:intermediary:1.21.1".to_owned(),
        url: "https://maven.fabricmc.net".to_owned(),
        md5: None,
        sha1: None,
        sha256: None,
        sha512: None,
        size: None,
    };
    assert_eq!(
        library.artifact_url().unwrap().as_str(),
        "https://maven.fabricmc.net/net/fabricmc/intermediary/1.21.1/\
         intermediary-1.21.1.jar"
    );
    assert!(library.needs_sidecar_verification());
}

#[test]
fn overlay_appends_arguments_and_keeps_parent_rules() {
    let parent = parent();
    let profile = fabric_profile();
    let overlay = profile.overlay_for(&parent).unwrap();

    assert_eq!(overlay.parent, VersionId::new("26.3").unwrap());
    assert_eq!(
        overlay.main_class,
        "net.fabricmc.loader.impl.launch.knot.KnotClient"
    );

    // parent jvm args first (the conditional osx rule survives), loader args after them
    let loader_jvm = &profile.arguments.jvm;
    assert_eq!(
        overlay.arguments.jvm.len(),
        parent.arguments.as_ref().unwrap().jvm.len() + loader_jvm.len()
    );
    assert!(matches!(
        overlay.arguments.jvm[0],
        Argument::Conditional { .. }
    ));
    let merged_tail = &overlay.arguments.jvm[overlay.arguments.jvm.len() - loader_jvm.len()..];
    assert_eq!(
        merged_tail
            .iter()
            .flat_map(Argument::values)
            .collect::<Vec<_>>(),
        loader_jvm
            .iter()
            .flat_map(Argument::values)
            .collect::<Vec<_>>()
    );

    // loader game args are empty here, so the parent's game list is unchanged in length
    assert_eq!(
        overlay.arguments.game.len(),
        parent.arguments.as_ref().unwrap().game.len()
    );
    assert_eq!(overlay.arguments.default_user_jvm.len(), 2);
    assert_eq!(overlay.libraries, profile.libraries);
    assert_eq!(overlay.libraries.len(), 7);

    // vanilla parent is untouched
    assert_eq!(parent.main_class, "net.minecraft.client.main.Main");
    assert_eq!(parent.libraries.len(), 4);
}

#[test]
fn overlay_rejects_a_different_parent() {
    let profile = LoaderProfile::parse(QUILT_PROFILE_1_21_1).unwrap();
    let parent = parent();
    let error = profile.overlay_for(&parent).unwrap_err();
    assert!(matches!(error, MetadataError::Schema { .. }));
}

#[test]
fn validate_for_rejects_wrong_game_loader_and_prefix() {
    let profile = fabric_profile();
    assert!(matches!(
        profile
            .validate_for("fabric-loader-", "1.20.1", "0.20.1")
            .unwrap_err(),
        MetadataError::Schema { .. }
    ));
    assert!(matches!(
        profile
            .validate_for("fabric-loader-", "26.3", "0.20.0")
            .unwrap_err(),
        MetadataError::Schema { .. }
    ));
    assert!(matches!(
        profile
            .validate_for("quilt-loader-", "26.3", "0.20.1")
            .unwrap_err(),
        MetadataError::Schema { .. }
    ));
}

#[test]
fn partial_hash_set_is_a_schema_error() {
    let body = r#"{
        "id": "fabric-loader-0.20.1-26.3",
        "inheritsFrom": "26.3",
        "type": "release",
        "mainClass": "net.fabricmc.loader.impl.launch.knot.KnotClient",
        "arguments": {"game": [], "jvm": ["-DFabricMcEmu= net.minecraft.client.main.Main "]},
        "libraries": [{
            "name": "org.ow2.asm:asm:9.10.1",
            "url": "https://maven.fabricmc.net/",
            "sha1": "ada2141c0cc52ee8f5c48cd5fa4ce0e794f22236",
            "size": 126151
        }]
    }"#;
    assert!(matches!(
        LoaderProfile::parse(body).unwrap_err(),
        MetadataError::Schema { .. }
    ));
}

#[test]
fn bad_digest_length_is_a_schema_error() {
    let mut profile = fabric_profile();
    profile.libraries[0].sha256 = Some("deadbeef".to_owned());
    // validate_for checks identity only; re-parsing catches the malformed digest.
    let body = serde_json::to_string(&profile).unwrap();
    assert!(matches!(
        LoaderProfile::parse(&body).unwrap_err(),
        MetadataError::Schema { .. }
    ));
}

#[test]
fn malformed_documents_are_typed_errors() {
    assert!(matches!(
        LoaderProfile::parse("{ not json").unwrap_err(),
        MetadataError::Parse { .. }
    ));
    assert!(matches!(
        LoaderProfile::parse("{}").unwrap_err(),
        MetadataError::Parse { .. }
    ));
    assert!(matches!(
        LoaderGameVersion::parse_list(r#"{"game":[]}"#).unwrap_err(),
        MetadataError::Parse { .. }
    ));
    assert!(matches!(
        LoaderVersion::parse_list(r#"[{"version":"0.1","maven":"not-a-coordinate"}]"#).unwrap_err(),
        MetadataError::Schema { .. }
    ));
    assert!(matches!(
        LoaderInstaller::parse_list(
            r#"[{"version":"1.0","maven":"net.fabricmc:fabric-installer:1.0","url":"file:///tmp/x.jar"}]"#
        )
        .unwrap_err(),
        MetadataError::Schema { .. }
    ));
}

#[test]
fn profile_with_rule_gated_arguments_is_rejected() {
    let body = r#"{
        "id": "fabric-loader-0.20.1-26.3",
        "inheritsFrom": "26.3",
        "type": "release",
        "mainClass": "net.fabricmc.loader.impl.launch.knot.KnotClient",
        "arguments": {
            "game": [],
            "jvm": [{"rules": [{"action": "allow"}], "value": "-Xmx1G"}]
        },
        "libraries": [{
            "name": "net.fabricmc:fabric-loader:0.20.1",
            "url": "https://maven.fabricmc.net/"
        }]
    }"#;
    assert!(matches!(
        LoaderProfile::parse(body).unwrap_err(),
        MetadataError::Schema { .. }
    ));
}
