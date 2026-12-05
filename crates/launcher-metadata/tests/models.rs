//! Model/parser coverage for manifest, version JSON and asset indexes.

use launcher_metadata::mojang::manifest::VersionManifest;
use launcher_metadata::mojang::version::Argument;
use launcher_metadata::{
    Architecture, AssetIndex, AssetLayout, MetadataError, Os, RuleContext, VersionId, VersionJson,
    VersionType, evaluate_rules,
};

const MANIFEST: &str = include_str!("fixtures/version_manifest.json");
const VERSION_26_3: &str = include_str!("fixtures/version_26_3.json");
const VERSION_1_8_9: &str = include_str!("fixtures/version_1_8_9.json");
const VERSION_1_6_4: &str = include_str!("fixtures/version_1_6_4.json");
const ASSETS_26: &str = include_str!("fixtures/asset_index_26.json");
const ASSETS_LEGACY: &str = include_str!("fixtures/asset_index_legacy.json");
const ASSETS_PRE16: &str = include_str!("fixtures/asset_index_pre16.json");

fn id(value: &str) -> VersionId {
    VersionId::new(value).unwrap()
}

#[test]
fn manifest_parses_latest_channels_and_entries() {
    let manifest = VersionManifest::parse(MANIFEST).unwrap();
    assert_eq!(manifest.latest.release, id("26.3"));
    assert_eq!(manifest.latest.snapshot, id("26.4-rc-1"));
    assert_eq!(manifest.latest_release().unwrap().id, id("26.3"));
    assert_eq!(manifest.latest_snapshot().unwrap().id, id("26.4-rc-1"));
    assert_eq!(manifest.releases().count(), 3);
    assert_eq!(manifest.snapshots().count(), 1);
    assert_eq!(manifest.legacy().count(), 3);

    let old_alpha = manifest.find(&id("a1.2.6")).unwrap();
    assert_eq!(old_alpha.version_type, VersionType::OldAlpha);
    assert!(old_alpha.security.is_some());
    assert_eq!(old_alpha.compliance_level, None);

    let release = manifest.find(&id("26.3")).unwrap();
    assert_eq!(release.compliance_level, Some(1));
    assert!(release.release_time_unix().unwrap() > 1_700_000_000);

    assert_eq!(manifest.summaries().len(), 7);
    assert_eq!(manifest.of_type(VersionType::OldBeta).count(), 1);
}

#[test]
fn manifest_ids_are_opaque() {
    let manifest = VersionManifest::parse(MANIFEST).unwrap();
    for raw in ["rd-132211", "a1.2.6", "b1.7.3", "26.4-rc-1", "1.8.9"] {
        assert!(manifest.find(&id(raw)).is_some(), "missing {raw}");
    }
    assert!(manifest.find(&id("1.8")).is_none());
}

#[test]
fn manifest_rejects_malformed_and_empty_documents() {
    let missing = r#"{"latest":{"release":"1.20","snapshot":"1.20"}}"#;
    assert!(matches!(
        VersionManifest::parse(missing),
        Err(MetadataError::Schema { .. })
    ));

    let empty = r#"{"latest":{"release":"1.20","snapshot":"1.20"},"versions":[]}"#;
    assert!(matches!(
        VersionManifest::parse(empty),
        Err(MetadataError::Schema { .. })
    ));

    let bad_url = r#"{"latest":{"release":"1.20","snapshot":"1.20"},"versions":[{"id":"1.20","type":"release","url":"not a url"}]}"#;
    assert!(matches!(
        VersionManifest::parse(bad_url),
        Err(MetadataError::Schema { .. })
    ));

    let bad_id = r#"{"latest":{"release":"1.20","snapshot":"1.20"},"versions":[{"id":"../evil","type":"release","url":"https://example.test/v.json"}]}"#;
    assert!(matches!(
        VersionManifest::parse(bad_id),
        Err(MetadataError::Parse { .. })
    ));
}

#[test]
fn modern_version_parses_every_section() {
    let version = VersionJson::parse(VERSION_26_3).unwrap();
    assert_eq!(version.id, id("26.3"));
    assert_eq!(version.version_type, VersionType::Release);
    assert_eq!(version.main_class, "net.minecraft.client.main.Main");
    assert_eq!(version.assets.as_deref(), Some("26"));
    assert_eq!(version.java_major(), 25);
    assert_eq!(version.compliance_level, Some(1));
    assert!(version.inherits_from.is_none());

    let index = version.asset_index.as_ref().unwrap();
    assert_eq!(index.id, "26");
    assert_eq!(index.total_size, Some(839_201_144));
    assert!(index.parsed_url().is_ok());

    assert!(
        version
            .download_client()
            .unwrap()
            .url
            .ends_with("client.jar")
    );
    assert!(version.downloads.server.is_some());
    assert!(version.downloads.client_mappings.is_some());

    assert_eq!(version.libraries.len(), 4);
    let lwjgl = version
        .libraries
        .iter()
        .find(|library| library.name == "org.lwjgl:lwjgl:3.3.3")
        .unwrap();
    assert_eq!(
        lwjgl.natives.get("windows").map(String::as_str),
        Some("natives-windows")
    );
    assert_eq!(lwjgl.downloads.classifiers.len(), 3);
    assert_eq!(
        lwjgl.extract.as_ref().unwrap().exclude,
        vec!["META-INF/".to_owned()]
    );

    let arguments = version.arguments.as_ref().unwrap();
    assert_eq!(arguments.default_user_jvm.len(), 2);
    assert!(arguments.game.iter().any(|argument| {
        argument.rules().iter().any(|rule| {
            rule.features
                .as_ref()
                .is_some_and(|f| f.is_demo_user == Some(true))
        })
    }));
    let resolution = arguments
        .game
        .iter()
        .find(|argument| {
            argument.rules().iter().any(|rule| {
                rule.features
                    .as_ref()
                    .is_some_and(|f| f.has_custom_resolution == Some(true))
            })
        })
        .unwrap();
    assert_eq!(resolution.values().len(), 4);
    assert!(matches!(
        arguments.jvm.first(),
        Some(Argument::Conditional { .. })
    ));

    let logging = version.logging.as_ref().unwrap().client.as_ref().unwrap();
    assert_eq!(logging.kind, "log4j2-xml");
    assert!(logging.argument.contains("${path}"));
}

#[test]
fn legacy_189_uses_minecraft_arguments_and_old_natives() {
    let version = VersionJson::parse(VERSION_1_8_9).unwrap();
    assert_eq!(version.id, id("1.8.9"));
    assert!(version.uses_legacy_arguments());
    assert!(version.arguments.is_none());
    assert!(version.java_version.is_none());
    assert_eq!(version.java_major(), 8);
    assert_eq!(version.compliance_level, Some(0));
    let legacy = version.minecraft_arguments.as_deref().unwrap();
    assert!(legacy.contains("--userProperties ${user_properties}"));
    assert!(!legacy.contains("${auth_session}"));

    let natives_library = version
        .libraries
        .iter()
        .find(|library| library.name.starts_with("org.lwjgl.lwjgl:lwjgl"))
        .unwrap();
    assert_eq!(natives_library.natives.len(), 3);
    assert!(
        natives_library
            .downloads
            .classifiers
            .contains_key("natives-osx")
    );
    assert!(natives_library.downloads.artifact.is_some());
}

#[test]
fn legacy_164_keeps_pre_16_placeholders_and_flags() {
    let version = VersionJson::parse(VERSION_1_6_4).unwrap();
    assert_eq!(version.id, id("1.6.4"));
    assert!(version.uses_legacy_arguments());
    assert!(version.logging.is_none());
    assert!(version.compliance_level.is_none());
    assert!(version.java_version.is_none());
    assert_eq!(version.java_major(), 8);
    let arguments = version.minecraft_arguments.as_deref().unwrap();
    assert!(arguments.contains("${auth_session}"));
    assert!(arguments.contains("${game_assets}"));
    assert_eq!(version.asset_index.as_ref().unwrap().id, "legacy");
}

#[test]
fn version_requires_main_class_and_exactly_one_argument_shape() {
    let missing_main = r#"{"id":"1.20","type":"release","arguments":{"game":[],"jvm":[]}}"#;
    assert!(matches!(
        VersionJson::parse(missing_main),
        Err(MetadataError::Parse { .. })
    ));

    let empty_main =
        r#"{"id":"1.20","type":"release","mainClass":" ","arguments":{"game":[],"jvm":[]}}"#;
    assert!(matches!(
        VersionJson::parse(empty_main),
        Err(MetadataError::Schema { .. })
    ));

    let both = r#"{"id":"1.20","type":"release","mainClass":"Main","arguments":{"game":[],"jvm":[]},"minecraftArguments":"--x"}"#;
    assert!(matches!(
        VersionJson::parse(both),
        Err(MetadataError::Schema { .. })
    ));

    let neither = r#"{"id":"1.20","type":"release","mainClass":"Main"}"#;
    assert!(matches!(
        VersionJson::parse(neither),
        Err(MetadataError::Schema { .. })
    ));
}

#[test]
fn modern_index_resolves_sharded_objects() {
    let index = AssetIndex::parse(ASSETS_26).unwrap();
    assert_eq!(index.layout(), AssetLayout::Objects);
    assert_eq!(index.objects.len(), 4);

    let asset = index.resolve("26", "minecraft/lang/en_us.json").unwrap();
    assert_eq!(asset.hash, "0123456789abcdef0123456789abcdef01234567");
    assert_eq!(asset.size, 212_345);
    assert_eq!(asset.layout, AssetLayout::Objects);
    assert_eq!(
        asset.path,
        std::path::Path::new("objects")
            .join("01")
            .join("0123456789abcdef0123456789abcdef01234567")
    );

    assert!(matches!(
        index.resolve("26", "../evil"),
        Err(MetadataError::AssetPath { .. })
    ));
    assert!(matches!(
        index.resolve("26", "minecraft/missing.png"),
        Err(MetadataError::UnknownAsset { .. })
    ));
    assert!(matches!(
        index.resolve("", "minecraft/lang/en_us.json"),
        Err(MetadataError::InvalidIndexId { .. })
    ));
}

#[test]
fn legacy_and_pre_16_indexes_use_their_own_layouts() {
    let legacy = AssetIndex::parse(ASSETS_LEGACY).unwrap();
    assert!(legacy.is_virtual);
    assert!(!legacy.map_to_resources);
    assert_eq!(legacy.layout(), AssetLayout::Virtual);
    let asset = legacy
        .resolve("legacy", "minecraft/lang/en_US.lang")
        .unwrap();
    assert_eq!(
        asset.path,
        std::path::Path::new("virtual")
            .join("legacy")
            .join("minecraft/lang/en_US.lang")
    );

    let pre16 = AssetIndex::parse(ASSETS_PRE16).unwrap();
    assert!(pre16.map_to_resources);
    assert_eq!(pre16.layout(), AssetLayout::Resources);
    let asset = pre16.resolve("pre-1.6", "sound/step/grass1.ogg").unwrap();
    assert_eq!(
        asset.path,
        std::path::Path::new("resources").join("sound/step/grass1.ogg")
    );
}

#[test]
fn asset_index_rejects_bad_hashes_and_paths() {
    let bad_hash = r#"{"objects":{"a":{"hash":"nothex","size":1}}}"#;
    assert!(matches!(
        AssetIndex::parse(bad_hash),
        Err(MetadataError::InvalidAssetHash { .. })
    ));

    let traversal =
        r#"{"objects":{"../escape":{"hash":"0123456789abcdef0123456789abcdef01234567","size":1}}}"#;
    assert!(matches!(
        AssetIndex::parse(traversal),
        Err(MetadataError::AssetPath { .. })
    ));
}

#[test]
fn mac_only_rule_is_resolved_by_os() {
    let version = VersionJson::parse(VERSION_26_3).unwrap();
    let library = version
        .libraries
        .iter()
        .find(|library| library.name.contains("mac-only"))
        .unwrap();

    let windows = RuleContext::for_os(Os::Windows).with_arch(Architecture::X86_64);
    let macos = RuleContext::for_os(Os::MacOs).with_arch(Architecture::Arm64);
    assert!(!evaluate_rules(&library.rules, &windows));
    assert!(evaluate_rules(&library.rules, &macos));
}
