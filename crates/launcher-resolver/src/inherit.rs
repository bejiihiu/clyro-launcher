//! Version inheritance and loader overlays.
//!
//! A launchable version is a chain: the requested document, its `inheritsFrom` parent, that
//! parent's parent, and an optional loader/installer overlay on top. The merge rules are:
//!
//! - scalar fields (main class, assets, java version, logging, client download) come from the
//!   first layer that has them, so a child overrides its parent and inherits what it omits;
//! - arguments are emitted parent-first, child-last, because a loader appends its JVM/game
//!   arguments after the vanilla ones;
//! - libraries are concatenated child-first, so the loader's pinned jars sit ahead of the
//!   vanilla ones on the classpath (see the duplicate policy);
//! - a chain that revisits an id is a typed cycle error, and a missing parent is a typed,
//!   recoverable error so the caller can fetch it and retry.
//!
//! Loader profiles (Fabric/Quilt) and installer launch profiles (Forge/NeoForge `version.json`)
//! are applied in this same step. They are layers, not special cases: the overlay replaces the
//! main class, prepends libraries and appends arguments.

use std::collections::BTreeSet;

use launcher_metadata::{
    Arguments, AssetIndexRef, Downloads, InstallerVersionJson, JavaVersion, Library, LoaderProfile,
    Logging, ProfileLibrary, Rule, VersionId, VersionJson, VersionType,
};

use crate::error::{ResolverError, Result};

/// One library entry in a merged version, keeping where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LibrarySource {
    /// Mojang/vanilla launch library with rules, downloads and optional natives.
    Mojang(Library),
    /// Fabric/Quilt profile library: a Maven coordinate, a repository base and optional hashes.
    Loader(ProfileLibrary),
    /// Forge/NeoForge installer `version.json` library; may be embedded in the installer.
    Installer(Library),
}

impl LibrarySource {
    /// Coordinate string as metadata spells it.
    pub fn name(&self) -> &str {
        match self {
            Self::Mojang(library) | Self::Installer(library) => &library.name,
            Self::Loader(library) => &library.name,
        }
    }

    /// Rules attached to the entry; loader profile libraries have none.
    pub fn rules(&self) -> &[Rule] {
        match self {
            Self::Mojang(library) | Self::Installer(library) => &library.rules,
            Self::Loader(_) => &[],
        }
    }

    /// Whether this came from a loader profile rather than the base version.
    pub fn is_loader(&self) -> bool {
        matches!(self, Self::Loader(_))
    }

    /// Whether this came from a Forge/NeoForge installer launch profile.
    pub fn is_installer(&self) -> bool {
        matches!(self, Self::Installer(_))
    }
}

/// A version after inheritance and overlays have been applied.
#[derive(Debug, Clone, PartialEq)]
pub struct MergedVersion {
    /// Id of the outermost layer (loader/installer id when there is one).
    pub id: VersionId,
    /// Channel.
    pub version_type: VersionType,
    /// Launch main class.
    pub main_class: String,
    /// Asset index name (`assets` field).
    pub assets: Option<String>,
    /// Asset index reference with hash and URL.
    pub asset_index: Option<AssetIndexRef>,
    /// Client/server downloads, first layer that supplies each one.
    pub downloads: Downloads,
    /// Required Java runtime, inherited when the child omits it.
    pub java_version: Option<JavaVersion>,
    /// Logging configuration, inherited when the child omits it.
    pub logging: Option<Logging>,
    /// Modern argument tree, parent-first then child.
    pub arguments: Option<Arguments>,
    /// Legacy argument string (pre-1.13), child overrides parent.
    pub minecraft_arguments: Option<String>,
    /// Libraries in classpath priority order, child first.
    pub libraries: Vec<LibrarySource>,
    /// Client jar override (`jar` field).
    pub jar: Option<String>,
    /// Launcher compliance level.
    pub compliance_level: Option<u32>,
    /// Last modification time of the outermost layer.
    pub time: String,
    /// Release time of the outermost layer.
    pub release_time: String,
}

impl MergedVersion {
    /// Asset index id, preferring the reference over the legacy `assets` name.
    pub fn asset_index_id(&self) -> Option<&str> {
        self.asset_index
            .as_ref()
            .map(|index| index.id.as_str())
            .or(self.assets.as_deref())
    }

    /// Required Java major version; absent metadata means Java 8.
    pub fn java_major(&self) -> u32 {
        self.java_version
            .as_ref()
            .map_or(8, |java| java.major_version)
    }

    /// Whether this version still uses the pre-1.13 argument string.
    pub fn uses_legacy_arguments(&self) -> bool {
        self.minecraft_arguments.is_some()
    }

    /// Mojang-style library count (including loader libraries).
    pub fn library_count(&self) -> usize {
        self.libraries.len()
    }
}

/// A document that overlays the inherited chain.
#[derive(Debug, Clone, Copy)]
pub enum Overlay<'a> {
    /// Fabric/Quilt launcher profile.
    Loader(&'a LoaderProfile),
    /// Forge/NeoForge installer `version.json`.
    Installer(&'a InstallerVersionJson),
}

impl<'a> Overlay<'a> {
    fn id(&self) -> &'a str {
        match self {
            Self::Loader(profile) => &profile.id,
            Self::Installer(version) => &version.id,
        }
    }

    fn parent(&self) -> Option<&'a str> {
        match self {
            Self::Loader(profile) => Some(profile.inherits_from.as_str()),
            Self::Installer(version) => version.inherits_from.as_deref(),
        }
    }
}

#[derive(Debug, Clone)]
struct Layer {
    id: VersionId,
    version_type: Option<VersionType>,
    main_class: String,
    assets: Option<String>,
    asset_index: Option<AssetIndexRef>,
    downloads: Downloads,
    libraries: Vec<LibrarySource>,
    arguments: Option<Arguments>,
    minecraft_arguments: Option<String>,
    java_version: Option<JavaVersion>,
    logging: Option<Logging>,
    jar: Option<String>,
    compliance_level: Option<u32>,
    time: String,
    release_time: String,
}

impl Layer {
    fn from_version(version: &VersionJson) -> Self {
        Self {
            id: version.id.clone(),
            version_type: Some(version.version_type.clone()),
            main_class: version.main_class.clone(),
            assets: version.assets.clone(),
            asset_index: version.asset_index.clone(),
            downloads: version.downloads.clone(),
            libraries: version
                .libraries
                .iter()
                .cloned()
                .map(LibrarySource::Mojang)
                .collect(),
            arguments: version.arguments.clone(),
            minecraft_arguments: version.minecraft_arguments.clone(),
            java_version: version.java_version.clone(),
            logging: version.logging.clone(),
            jar: version.jar.clone(),
            compliance_level: version.compliance_level,
            time: version.time.clone(),
            release_time: version.release_time.clone(),
        }
    }

    fn from_overlay(overlay: Overlay<'_>) -> Result<Self> {
        match overlay {
            Overlay::Loader(profile) => Ok(Self {
                id: version_id(&profile.id)?,
                version_type: profile.profile_type.clone(),
                main_class: profile.main_class.clone(),
                assets: None,
                asset_index: None,
                downloads: Downloads::default(),
                libraries: profile
                    .libraries
                    .iter()
                    .cloned()
                    .map(LibrarySource::Loader)
                    .collect(),
                arguments: Some(profile.arguments.clone()),
                minecraft_arguments: None,
                java_version: None,
                logging: None,
                jar: None,
                compliance_level: None,
                time: profile.time.clone(),
                release_time: profile.release_time.clone(),
            }),
            Overlay::Installer(version) => Ok(Self {
                id: version_id(&version.id)?,
                version_type: version.version_type.clone(),
                main_class: version.main_class.clone(),
                assets: version.assets.clone(),
                asset_index: None,
                downloads: Downloads::default(),
                libraries: version
                    .libraries
                    .iter()
                    .cloned()
                    .map(LibrarySource::Installer)
                    .collect(),
                arguments: version.arguments.clone(),
                minecraft_arguments: version.minecraft_arguments.clone(),
                java_version: None,
                logging: version.logging.clone(),
                jar: version.jar.clone(),
                compliance_level: None,
                time: version.time.clone(),
                release_time: version.release_time.clone(),
            }),
        }
    }
}

/// Resolve an inheritance chain and optional overlay into one [`MergedVersion`].
///
/// `parent` is called for every `inheritsFrom` id; return `None` when the document is not
/// available (that becomes [`ResolverError::MissingParent`]). The closure is also where a
/// caller can enforce offline mode or a metadata cache lookup.
pub fn resolve_version<F>(
    root: &VersionJson,
    overlay: Option<Overlay<'_>>,
    mut parent: F,
) -> Result<MergedVersion>
where
    F: FnMut(&str) -> Option<VersionJson>,
{
    if let Some(overlay) = overlay {
        let expected = root.id.as_str();
        match overlay.parent() {
            Some(actual) if actual == expected => {}
            actual => {
                return Err(ResolverError::OverlayParentMismatch {
                    overlay: overlay.id().to_owned(),
                    actual: actual.unwrap_or("<missing inheritsFrom>").to_owned(),
                    expected: expected.to_owned(),
                });
            }
        }
    }

    let mut layers = Vec::new();
    if let Some(overlay) = overlay {
        layers.push(Layer::from_overlay(overlay)?);
    }
    layers.push(Layer::from_version(root));

    let mut seen: BTreeSet<String> = BTreeSet::new();
    seen.insert(root.id.as_str().to_owned());
    if let Some(overlay) = overlay {
        seen.insert(overlay.id().to_owned());
    }

    let mut chain = vec![root.id.as_str().to_owned()];
    let mut current = root.inherits_from.clone();
    while let Some(parent_id) = current {
        let id = parent_id.as_str().to_owned();
        chain.push(id.clone());
        if !seen.insert(id.clone()) {
            return Err(ResolverError::Cycle {
                chain: chain.join(" -> "),
            });
        }
        let requested_by = || {
            layers
                .last()
                .map_or_else(|| root.id.to_string(), |layer| layer.id.to_string())
        };
        let mut document = parent(&id).ok_or_else(|| ResolverError::MissingParent {
            id: id.clone(),
            requested_by: requested_by(),
        })?;
        if document.id != parent_id {
            return Err(ResolverError::InvalidStructure {
                message: format!(
                    "metadata provider returned version `{}` for requested `{id}`",
                    document.id
                ),
            });
        }
        current = document.inherits_from.take();
        layers.push(Layer::from_version(&document));
    }

    merge(layers)
}

fn merge(layers: Vec<Layer>) -> Result<MergedVersion> {
    let first = layers
        .first()
        .ok_or_else(|| ResolverError::InvalidStructure {
            message: "empty version chain".to_owned(),
        })?;

    let main_class = layers
        .iter()
        .map(|layer| layer.main_class.as_str())
        .find(|value| !value.trim().is_empty())
        .ok_or_else(|| ResolverError::InvalidStructure {
            message: "merged version has no main class".to_owned(),
        })?
        .to_owned();

    let minecraft_arguments = layers
        .iter()
        .find_map(|layer| {
            layer
                .minecraft_arguments
                .as_deref()
                .filter(|value| !value.is_empty())
        })
        .map(str::to_owned);

    // scalar fields are cheap clones; read them while the layers are still
    // borrowed, then move the big vectors out instead of cloning them a second
    // time (the parent callback already handed us owned documents).
    let id = first.id.clone();
    let version_type = first
        .version_type
        .clone()
        .unwrap_or_else(|| VersionType::Other("unknown".to_owned()));
    let assets = first_some(&layers, |layer| layer.assets.as_ref());
    let asset_index = first_some(&layers, |layer| layer.asset_index.as_ref());
    let downloads = merge_downloads(&layers);
    let java_version = first_some(&layers, |layer| layer.java_version.as_ref());
    let logging = first_some(&layers, |layer| layer.logging.as_ref());
    let jar = first_some(&layers, |layer| layer.jar.as_ref());
    let compliance_level = first_some(&layers, |layer| layer.compliance_level.as_ref());
    let time = first_non_empty(&layers, |layer| layer.time.as_str());
    let release_time = first_non_empty(&layers, |layer| layer.release_time.as_str());

    let library_capacity = layers.iter().map(|layer| layer.libraries.len()).sum();
    let mut libraries = Vec::with_capacity(library_capacity);
    let mut argument_layers: Vec<Arguments> = Vec::new();
    for layer in layers {
        libraries.extend(layer.libraries);
        if let Some(layer_arguments) = layer.arguments {
            argument_layers.push(layer_arguments);
        }
    }

    let mut arguments: Option<Arguments> = None;
    for mut layer_arguments in argument_layers.into_iter().rev() {
        let merged = arguments.get_or_insert_with(Arguments::default);
        merged.game.append(&mut layer_arguments.game);
        merged.jvm.append(&mut layer_arguments.jvm);
        merged
            .default_user_jvm
            .append(&mut layer_arguments.default_user_jvm);
    }

    if arguments.is_some() && minecraft_arguments.is_some() {
        return Err(ResolverError::InvalidStructure {
            message: "merged version has both `arguments` and `minecraftArguments`; \
                      a loader overlay cannot mix the two argument formats"
                .to_owned(),
        });
    }

    Ok(MergedVersion {
        id,
        version_type,
        main_class,
        assets,
        asset_index,
        downloads,
        java_version,
        logging,
        arguments,
        minecraft_arguments,
        libraries,
        jar,
        compliance_level,
        time,
        release_time,
    })
}

fn merge_downloads(layers: &[Layer]) -> Downloads {
    Downloads {
        client: first_some(layers, |layer| layer.downloads.client.as_ref()),
        server: first_some(layers, |layer| layer.downloads.server.as_ref()),
        client_mappings: first_some(layers, |layer| layer.downloads.client_mappings.as_ref()),
        server_mappings: first_some(layers, |layer| layer.downloads.server_mappings.as_ref()),
        windows_server: first_some(layers, |layer| layer.downloads.windows_server.as_ref()),
    }
}

fn first_some<T: Clone>(layers: &[Layer], get: impl Fn(&Layer) -> Option<&T>) -> Option<T> {
    layers.iter().find_map(|layer| get(layer).cloned())
}

fn first_non_empty(layers: &[Layer], get: impl Fn(&Layer) -> &str) -> String {
    layers
        .iter()
        .map(get)
        .find(|value| !value.trim().is_empty())
        .unwrap_or_default()
        .to_owned()
}

fn version_id(value: &str) -> Result<VersionId> {
    VersionId::new(value).map_err(|error| ResolverError::InvalidStructure {
        message: format!("invalid overlay id: {error}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use launcher_metadata::Argument;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn version(body: &str) -> VersionJson {
        VersionJson::parse(body).expect("fixture parses")
    }

    fn parent_v1() -> VersionJson {
        version(&format!(
            r#"{{
              "id":"1.20.1","type":"release","time":"2023-06-01T00:00:00+00:00",
              "releaseTime":"2023-06-01T00:00:00+00:00",
              "mainClass":"net.minecraft.client.main.Main",
              "assets":"5","assetIndex":{{"id":"5","sha1":"{SHA}","size":1,"totalSize":2,
                 "url":"https://piston-meta.mojang.com/v1/packages/x/5.json"}},
              "downloads":{{"client":{{"sha1":"{SHA}","size":1,
                 "url":"https://piston-data.mojang.com/v1/objects/x/client.jar"}}}},
              "javaVersion":{{"component":"java-runtime-gamma","majorVersion":17}},
              "logging":{{"client":{{"argument":"-Dlog4j.configurationFile=${{path}}",
                 "file":{{"id":"client-1.12.xml","sha1":"{SHA}","size":1,
                    "url":"https://piston-data.mojang.com/v1/objects/x/client-1.12.xml"}},
                 "type":"log4j2-xml"}}}},
              "arguments":{{"game":["--username","${{auth_player_name}}","--demo"],
                 "jvm":["-cp","${{classpath}}"]}},
              "libraries":[
                {{"name":"com.mojang:brigadier:1.0.18",
                  "downloads":{{"artifact":{{"path":"com/mojang/brigadier/1.0.18/brigadier-1.0.18.jar",
                    "sha1":"{SHA}","size":1,"url":"https://libraries.minecraft.net/x.jar"}}}}}},
                {{"name":"org.ow2.asm:asm:9.3",
                  "downloads":{{"artifact":{{"path":"org/ow2/asm/asm/9.3/asm-9.3.jar",
                    "sha1":"{SHA}","size":1,"url":"https://libraries.minecraft.net/asm-9.3.jar"}}}}}}
              ]
            }}"#
        ))
    }

    fn child(parent: &str) -> VersionJson {
        version(&format!(
            r#"{{
              "id":"child","type":"snapshot","mainClass":"child.Main",
              "assets":"child-assets",
              "arguments":{{"game":["--child"],"jvm":["-Dchild=true"]}},
              "libraries":[{{"name":"child:lib:1",
                "downloads":{{"artifact":{{"path":"child/lib/1/lib-1.jar","sha1":"{SHA}","size":1,
                  "url":"https://example.invalid/lib-1.jar"}}}}}}],
              "inheritsFrom":"{parent}"
            }}"#
        ))
    }

    #[test]
    fn child_overrides_scalars_and_inherits_the_rest() {
        let root = child("1.20.1");
        let merged = resolve_version(&root, None, |id| {
            assert_eq!(id, "1.20.1");
            Some(parent_v1())
        })
        .unwrap();

        assert_eq!(merged.id.as_str(), "child");
        assert_eq!(merged.main_class, "child.Main");
        assert_eq!(merged.assets.as_deref(), Some("child-assets"));
        assert_eq!(merged.java_major(), 17);
        assert!(merged.logging.is_some());
        assert!(merged.downloads.client.is_some());
        // child arguments are appended after the parent's
        let arguments = merged.arguments.unwrap();
        let game: Vec<&str> = arguments.game.iter().flat_map(Argument::values).collect();
        assert_eq!(
            game,
            ["--username", "${auth_player_name}", "--demo", "--child"]
        );
        assert_eq!(arguments.jvm.len(), 3);
        // libraries are child-first
        assert_eq!(
            merged
                .libraries
                .iter()
                .map(LibrarySource::name)
                .collect::<Vec<_>>(),
            [
                "child:lib:1",
                "com.mojang:brigadier:1.0.18",
                "org.ow2.asm:asm:9.3"
            ]
        );
    }

    #[test]
    fn missing_parent_is_typed_and_recoverable() {
        let root = child("1.20.1");
        let error = resolve_version(&root, None, |_| None).unwrap_err();
        assert!(matches!(
            error,
            ResolverError::MissingParent { ref id, .. } if id == "1.20.1"
        ));
        assert!(error.is_recoverable());
    }

    #[test]
    fn cycle_is_detected_with_the_chain() {
        let a = version(
            r#"{"id":"a","type":"release","mainClass":"A","arguments":{"game":[],"jvm":[]},
                "inheritsFrom":"b"}"#,
        );
        let b = version(
            r#"{"id":"b","type":"release","mainClass":"B","arguments":{"game":[],"jvm":[]},
                "inheritsFrom":"a"}"#,
        );
        let error = resolve_version(
            &a,
            None,
            |id| {
                if id == "b" { Some(b.clone()) } else { None }
            },
        )
        .unwrap_err();
        match error {
            ResolverError::Cycle { chain } => {
                assert!(chain.contains("a -> b -> a"), "{chain}");
            }
            other => panic!("expected cycle, got {other:?}"),
        }
    }

    #[test]
    fn loader_overlay_wins_main_class_and_prepends_libraries() {
        let profile = LoaderProfile::parse(&format!(
            r#"{{
              "id":"fabric-loader-0.20.1-1.20.1","inheritsFrom":"1.20.1",
              "mainClass":"net.fabricmc.loader.impl.launch.knot.KnotClient",
              "arguments":{{"game":[],"jvm":["-DFabricMcEmu= net.minecraft.client.main.Main "]}},
              "libraries":[
                {{"name":"net.fabricmc:fabric-loader:0.20.1","url":"https://maven.fabricmc.net/"}},
                {{"name":"org.ow2.asm:asm:9.10.1","url":"https://maven.fabricmc.net/",
                  "md5":"0123456789abcdef0123456789abcdef","sha1":"{SHA}",
                  "sha256":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                  "sha512":"{}","size":1}}
              ]
            }}"#,
            "a".repeat(128)
        ))
        .unwrap();

        let merged = resolve_version(&parent_v1(), Some(Overlay::Loader(&profile)), |id| {
            if id == "1.20.1" {
                Some(parent_v1())
            } else {
                None
            }
        })
        .unwrap();

        assert_eq!(merged.id.as_str(), "fabric-loader-0.20.1-1.20.1");
        assert_eq!(
            merged.main_class,
            "net.fabricmc.loader.impl.launch.knot.KnotClient"
        );
        assert_eq!(
            merged
                .libraries
                .iter()
                .map(LibrarySource::name)
                .collect::<Vec<_>>(),
            [
                "net.fabricmc:fabric-loader:0.20.1",
                "org.ow2.asm:asm:9.10.1",
                "com.mojang:brigadier:1.0.18",
                "org.ow2.asm:asm:9.3"
            ]
        );
        let arguments = merged.arguments.unwrap();
        assert_eq!(arguments.jvm.len(), 3);
        assert_eq!(
            arguments
                .jvm
                .last()
                .and_then(|arg| arg.values().first().copied()),
            Some("-DFabricMcEmu= net.minecraft.client.main.Main ")
        );
    }

    #[test]
    fn overlay_must_target_the_parent_it_is_applied_to() {
        let profile = LoaderProfile::parse(
            r#"{"id":"fabric-loader-0.20.1-1.20.1","inheritsFrom":"1.19.4",
                "mainClass":"Fabric","arguments":{"game":[],"jvm":["-Dx=y"]},
                "libraries":[{"name":"net.fabricmc:fabric-loader:0.20.1",
                "url":"https://maven.fabricmc.net/"}]}"#,
        )
        .unwrap();
        let error =
            resolve_version(&parent_v1(), Some(Overlay::Loader(&profile)), |_| None).unwrap_err();
        assert!(matches!(
            error,
            ResolverError::OverlayParentMismatch {
                ref actual,
                ref expected,
                ..
            } if actual == "1.19.4" && expected == "1.20.1"
        ));
    }

    #[test]
    fn legacy_arguments_survive_inheritance() {
        let root = version(&format!(
            r#"{{"id":"1.8.9","type":"release","mainClass":"net.minecraft.client.main.Main",
                "minecraftArguments":"--username ${{auth_player_name}} --gameDir ${{game_directory}}",
                "libraries":[{{"name":"org.lwjgl.lwjgl:lwjgl:2.9.4",
                  "downloads":{{"artifact":{{"path":"org/lwjgl/lwjgl/lwjgl/2.9.4/lwjgl-2.9.4.jar",
                    "sha1":"{SHA}","size":1,"url":"https://libraries.minecraft.net/x.jar"}}}}}}]}}"#
        ));
        let merged = resolve_version(&root, None, |_| None).unwrap();
        assert!(merged.uses_legacy_arguments());
        assert!(merged.arguments.is_none());
        assert_eq!(merged.java_major(), 8);
    }

    #[test]
    fn installer_overlay_keeps_its_download_and_logging() {
        let installer = InstallerVersionJson::parse(&format!(
            r#"{{"id":"1.20.1-forge-47.4.10","inheritsFrom":"1.20.1",
                "mainClass":"cpw.mods.bootstraplauncher.BootstrapLauncher",
                "arguments":{{"game":[],"jvm":["-Dforge=true"]}},
                "libraries":[{{"name":"net.minecraftforge:forge:1.20.1-47.4.10:universal",
                  "downloads":{{"artifact":{{"path":"net/minecraftforge/forge/1.20.1-47.4.10/forge-1.20.1-47.4.10-universal.jar",
                    "sha1":"{SHA}","size":1,"url":"https://maven.minecraftforge.net/forge.jar"}}}}}}]}}"#
        ))
        .unwrap();
        let merged = resolve_version(&parent_v1(), Some(Overlay::Installer(&installer)), |id| {
            if id == "1.20.1" {
                Some(parent_v1())
            } else {
                None
            }
        })
        .unwrap();
        assert_eq!(merged.id.as_str(), "1.20.1-forge-47.4.10");
        assert_eq!(
            merged.main_class,
            "cpw.mods.bootstraplauncher.BootstrapLauncher"
        );
        assert!(merged.logging.is_some());
        assert!(merged.downloads.client.is_some());
        assert_eq!(
            merged.libraries.first().map(LibrarySource::name),
            Some("net.minecraftforge:forge:1.20.1-47.4.10:universal")
        );
    }
}
