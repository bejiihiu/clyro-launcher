//! Translation between Prism's wire names and `pack-core`.
//!
//! Prism has no pack id, no pack version and no side model. Everything else is a
//! direct component/path mapping. The docs on each helper say what is approximated
//! and what stays verbatim.

use std::collections::BTreeSet;

use pack_core::{ArtifactId, ArtifactKind, LoaderType, PackError, PackId};
use semver::Version;

/// Component file at the instance root.
pub const MMC_PACK_FILE: &str = "mmc-pack.json";
/// Instance settings file at the instance root.
pub const INSTANCE_CFG_FILE: &str = "instance.cfg";
/// Prism's game directory name.
pub const GAME_DIR_PRISM: &str = "minecraft";
/// MultiMC's older game directory name.
pub const GAME_DIR_MULTIMC: &str = ".minecraft";
/// Only `mmc-pack.json` version this build reads and writes.
pub const PRISM_FORMAT_VERSION: u32 = 1;

/// Component uid of the vanilla game itself.
pub(crate) const UID_MINECRAFT: &str = "net.minecraft";

/// Uid Prism uses for one loader family.
pub(crate) const fn loader_uid(loader: LoaderType) -> Option<&'static str> {
    match loader {
        LoaderType::Vanilla => None,
        LoaderType::Fabric => Some("net.fabricmc.fabric-loader"),
        LoaderType::Quilt => Some("org.quiltmc.quilt-loader"),
        LoaderType::Forge => Some("net.minecraftforge"),
        LoaderType::NeoForge => Some("net.neoforged"),
    }
}

/// Loader family a component uid belongs to.
pub(crate) fn loader_from_uid(uid: &str) -> Option<LoaderType> {
    match uid {
        "net.fabricmc.fabric-loader" => Some(LoaderType::Fabric),
        "org.quiltmc.quilt-loader" => Some(LoaderType::Quilt),
        "net.minecraftforge" => Some(LoaderType::Forge),
        "net.neoforged" => Some(LoaderType::NeoForge),
        _ => None,
    }
}

/// Builds a pack id from the instance name.
///
/// Prism instances have no stable id, so a `prism.<slug>` id is the most honest
/// value. The display name itself stays in the manifest.
pub(crate) fn pack_id_from_name(name: &str) -> Result<PackId, PackError> {
    let base = slugify(name).unwrap_or_else(|| "instance".to_owned());
    let mut id = format!("prism.{base}");
    if id.len() > pack_core::model::ids::MAX_PACK_ID_LEN {
        id.truncate(pack_core::model::ids::MAX_PACK_ID_LEN);
        while id.ends_with(['.', '-', '_']) {
            id.pop();
        }
    }
    PackId::new(id)
}

/// Prism archives do not record a pack version.
pub(crate) fn imported_pack_version() -> Version {
    Version::new(0, 0, 0)
}

/// Deterministic artifact id derived from the instance-relative path.
///
/// Paths are slugged instead of hashed so a human can read a lock diff. Collisions
/// (two files that slug to the same text) get a numeric suffix.
pub(crate) fn artifact_id_for_path(
    path: &str,
    used: &mut BTreeSet<String>,
) -> Result<ArtifactId, PackError> {
    let base = slugify_path(path);
    let mut candidate = base.clone();
    let mut counter = 1u32;
    while used.contains(&candidate) {
        counter += 1;
        candidate = format!("{base}-{counter}");
    }
    used.insert(candidate.clone());
    ArtifactId::new(candidate)
}

fn slugify_path(path: &str) -> String {
    let mut slug = String::with_capacity(path.len());
    for character in path.chars() {
        if character.is_ascii_alphanumeric() {
            slug.push(character.to_ascii_lowercase());
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.len() > 56 {
        slug.truncate(56);
        while slug.ends_with('-') {
            slug.pop();
        }
    }
    if slug.is_empty() {
        "file".to_owned()
    } else {
        slug
    }
}

fn slugify(input: &str) -> Option<String> {
    let mut slug = String::with_capacity(input.len());
    for character in input.chars() {
        if character.is_ascii_alphanumeric() {
            slug.push(character.to_ascii_lowercase());
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() { None } else { Some(slug) }
}

/// Portable game directories a Prism archive can carry as pack content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PortableArea {
    /// Jar mods.
    Mods,
    /// Configuration files, carried as overrides rather than artifacts.
    Config,
    /// Resource packs.
    ResourcePacks,
    /// Shader packs.
    ShaderPacks,
    /// Data packs.
    Datapacks,
    /// Game scripts.
    Scripts,
}

impl PortableArea {
    /// Directory name inside the game directory.
    pub(crate) const fn dir_name(self) -> &'static str {
        match self {
            Self::Mods => "mods",
            Self::Config => "config",
            Self::ResourcePacks => "resourcepacks",
            Self::ShaderPacks => "shaderpacks",
            Self::Datapacks => "datapacks",
            Self::Scripts => "scripts",
        }
    }

    /// Artifact kind for files under this area.
    pub(crate) const fn kind(self) -> ArtifactKind {
        match self {
            Self::Mods => ArtifactKind::Mod,
            Self::Config => ArtifactKind::Config,
            Self::ResourcePacks => ArtifactKind::ResourcePack,
            Self::ShaderPacks => ArtifactKind::ShaderPack,
            Self::Datapacks => ArtifactKind::Datapack,
            Self::Scripts => ArtifactKind::Script,
        }
    }
}

/// Areas imported as lock artifacts, in deterministic processing order.
pub(crate) const ARTIFACT_AREAS: &[PortableArea] = &[
    PortableArea::Mods,
    PortableArea::ResourcePacks,
    PortableArea::ShaderPacks,
    PortableArea::Datapacks,
    PortableArea::Scripts,
];

/// What a top-level entry of the game directory is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TopLevel {
    /// Portable pack content.
    Content(PortableArea),
    /// Local user data, excluded unless the caller opts in.
    UserData,
    /// Anything else: we do not guess what it is, we report it.
    Unknown,
}

/// Local directories that belong to the player, never to the pack.
pub(crate) const USER_DATA_DIRS: &[&str] = &["saves", "screenshots", "logs", "crash-reports"];

/// Local files that belong to the player, never to the pack.
pub(crate) const USER_DATA_FILES: &[&str] = &[
    "options.txt",
    "servers.dat",
    "usercache.json",
    "launcher_accounts.json",
];

/// Instance-level directories Prism maintains itself.
pub(crate) const LAUNCHER_STATE_DIRS: &[&str] = &["patches", "libraries", "jarmods"];

/// Classifies one top-level name of the game directory.
pub(crate) fn classify_top_level(name: &str) -> TopLevel {
    if USER_DATA_DIRS.contains(&name) || USER_DATA_FILES.contains(&name) {
        return TopLevel::UserData;
    }
    let area = match name {
        "mods" => PortableArea::Mods,
        "config" => PortableArea::Config,
        "resourcepacks" => PortableArea::ResourcePacks,
        "shaderpacks" => PortableArea::ShaderPacks,
        "datapacks" => PortableArea::Datapacks,
        "scripts" => PortableArea::Scripts,
        _ => return TopLevel::Unknown,
    };
    TopLevel::Content(area)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_supported_loader_has_a_uid_and_roundtrips() {
        for loader in [
            LoaderType::Fabric,
            LoaderType::Quilt,
            LoaderType::Forge,
            LoaderType::NeoForge,
        ] {
            let uid = loader_uid(loader).expect("loader uid");
            assert_eq!(loader_from_uid(uid), Some(loader));
        }
        assert!(loader_uid(LoaderType::Vanilla).is_none());
        assert!(loader_from_uid(UID_MINECRAFT).is_none());
        assert!(loader_from_uid("com.mumfrey.liteloader").is_none());
    }

    #[test]
    fn pack_ids_are_stable_slugs() {
        assert_eq!(
            pack_id_from_name("My Pack 2.0").expect("id").as_str(),
            "prism.my-pack-2-0"
        );
        assert_eq!(
            pack_id_from_name("!!!").expect("id").as_str(),
            "prism.instance"
        );
    }

    #[test]
    fn artifact_ids_are_unique_and_valid() {
        let mut used = BTreeSet::new();
        let first = artifact_id_for_path("mods/Sodium.jar", &mut used).expect("id");
        let second = artifact_id_for_path("resourcepacks/mods/sodium.jar", &mut used).expect("id");
        assert_eq!(first.as_str(), "mods-sodium-jar");
        assert_eq!(second.as_str(), "resourcepacks-mods-sodium-jar");
        assert_ne!(first, second);

        let mut used = BTreeSet::new();
        let one = artifact_id_for_path("mods/a-b.jar", &mut used).expect("id");
        let two = artifact_id_for_path("mods/a/b.jar", &mut used).expect("id");
        assert_eq!(one.as_str(), "mods-a-b-jar");
        assert_eq!(two.as_str(), "mods-a-b-jar-2");
    }

    #[test]
    fn top_level_classification_covers_all_documented_areas() {
        assert_eq!(
            classify_top_level("mods"),
            TopLevel::Content(PortableArea::Mods)
        );
        assert_eq!(
            classify_top_level("config"),
            TopLevel::Content(PortableArea::Config)
        );
        assert_eq!(classify_top_level("saves"), TopLevel::UserData);
        assert_eq!(classify_top_level("options.txt"), TopLevel::UserData);
        assert_eq!(classify_top_level("libraries"), TopLevel::Unknown);
    }
}
