//! Translation between the mrpack wire model and `pack-core`.
//!
//! Most of this is one-to-one. The interesting decisions are collected here so
//! the importer and exporter stay readable:
//!
//! - `.mrpack` has no pack id, so one is derived from the name;
//! - `versionId` is a free string, but `PackManifest.version` is semver;
//! - `env` maps onto `CheckEnvironmentMatrix`/`Side`, including the optional
//!   support levels the internal model already knows about;
//! - `dependencies` keys map to a loader, and an unknown key is an error rather
//!   than a silent skip.

use std::collections::{BTreeMap, BTreeSet};

use pack_core::model::ids::MAX_ENTRY_ID_LEN;
use pack_core::{
    ArtifactKind, DependencyKind, EnvironmentMatrix, EnvironmentSupport, GameRef, LoaderRef,
    LoaderType, LockedRuntime, PackError, PackId, Side,
};
use semver::Version;

use crate::index::MrpackEnv;

/// Builds a pack id from the human-readable mrpack name.
///
/// The format does not store an id, so a reverse-DNS-ish `modrinth.<slug>` is the
/// most honest stable value. The name itself is kept in the manifest.
pub(crate) fn pack_id_from_name(name: &str) -> Result<PackId, PackError> {
    let base = slugify(name).unwrap_or_else(|| "imported-pack".to_owned());
    let mut id = format!("modrinth.{base}");
    if id.len() > pack_core::model::ids::MAX_PACK_ID_LEN {
        id.truncate(pack_core::model::ids::MAX_PACK_ID_LEN);
        trim_separators(&mut id);
    }
    PackId::new(id)
}

/// Turns the free-form `versionId` into a semver pack version.
///
/// Returns the version plus a warning when the original had to be approximated.
pub(crate) fn pack_version(raw: Option<&str>) -> (Version, Option<String>) {
    let Some(raw) = raw else {
        return (
            Version::new(0, 0, 0),
            Some("mrpack has no versionId; using 0.0.0".to_owned()),
        );
    };
    if let Ok(version) = Version::parse(raw) {
        return (version, None);
    }
    if let Some(version) = numeric_version(raw) {
        return (
            version.clone(),
            Some(format!("versionId `{raw}` is not semver; using {version}")),
        );
    }
    (
        Version::new(0, 0, 0),
        Some(format!("versionId `{raw}` is not semver; using 0.0.0")),
    )
}

fn numeric_version(raw: &str) -> Option<Version> {
    let core = raw.split(['-', '+']).next()?.trim();
    let core = core.trim_start_matches(['v', 'V']);
    let mut numbers = [0u64; 3];
    for (index, part) in core.split('.').take(3).enumerate() {
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        numbers[index] = part.parse().ok()?;
    }
    Version::parse(&format!("{}.{}.{}", numbers[0], numbers[1], numbers[2])).ok()
}

/// Maps the optional `env` object onto [`Side`].
///
/// A missing `env` means the file is required on both sides, which is the format's
/// default. A matrix that disables both sides is rejected: the file could never be
/// installed, so it is almost certainly a mistake.
pub(crate) fn side_from_env(env: Option<MrpackEnv>, item: &str) -> Result<Side, PackError> {
    let matrix = env.unwrap_or_default().to_matrix();
    if matrix.is_empty() {
        return Err(PackError::SideInconsistent {
            item: item.to_owned(),
            detail: "env marks both client and server as unsupported".to_owned(),
        });
    }
    if matrix == EnvironmentMatrix::both() {
        Ok(Side::Both)
    } else if matrix == EnvironmentMatrix::client_only() {
        Ok(Side::Client)
    } else if matrix == EnvironmentMatrix::server_only() {
        Ok(Side::Server)
    } else {
        Ok(Side::Optional(matrix))
    }
}

/// Maps [`Side`] back to the mrpack `env` object.
pub(crate) fn env_from_side(side: Side) -> MrpackEnv {
    MrpackEnv::from_matrix(side.matrix())
}

/// Guesses an artifact kind from its destination path.
///
/// The format has no kind field, so this is the only honest signal. It is used for
/// the manifest dependency kinds and for review labels, not for install decisions.
pub(crate) fn artifact_kind_for_path(path: &str) -> ArtifactKind {
    let lower = path.to_ascii_lowercase();
    let extension = lower.rsplit('.').next().unwrap_or_default();
    if lower.starts_with("mods/") && extension == "jar" {
        ArtifactKind::Mod
    } else if lower.starts_with("resourcepacks/") {
        ArtifactKind::ResourcePack
    } else if lower.starts_with("shaderpacks/") {
        ArtifactKind::ShaderPack
    } else if lower.starts_with("datapacks/") || lower.contains("/datapacks/") {
        ArtifactKind::Datapack
    } else if lower.starts_with("config/") || lower.starts_with("defaultconfigs/") {
        ArtifactKind::Config
    } else if matches!(extension, "sh" | "bat" | "cmd" | "ps1" | "zsh") {
        ArtifactKind::Script
    } else {
        ArtifactKind::File
    }
}

/// Maps artifact kind to the dependency kind that produces it.
///
/// Scripts and plain assets have no matching `DependencyKind`; callers skip them
/// instead of pretending they are a generic file, because `validate_pair` compares
/// the artifact kind with the dependency kind and would reject the lie.
pub(crate) fn dependency_kind_for_artifact(kind: ArtifactKind) -> Option<DependencyKind> {
    match kind {
        ArtifactKind::Mod => Some(DependencyKind::Mod),
        ArtifactKind::File => Some(DependencyKind::File),
        ArtifactKind::ResourcePack => Some(DependencyKind::ResourcePack),
        ArtifactKind::ShaderPack => Some(DependencyKind::ShaderPack),
        ArtifactKind::Datapack => Some(DependencyKind::Datapack),
        ArtifactKind::Config => Some(DependencyKind::Config),
        ArtifactKind::Other => Some(DependencyKind::Other),
        ArtifactKind::Script | ArtifactKind::Asset => None,
    }
}

/// Reads Minecraft and loader versions out of the `dependencies` object.
pub(crate) fn loader_from_dependencies(
    dependencies: &BTreeMap<String, String>,
) -> Result<(GameRef, Option<LoaderRef>), PackError> {
    let Some(minecraft) = dependencies.get("minecraft") else {
        return Err(PackError::InvalidManifest {
            detail: "modrinth.index.json dependencies are missing `minecraft`".to_owned(),
        });
    };

    let mut loader: Option<LoaderRef> = None;
    let mut seen = Vec::new();
    for (key, version) in dependencies {
        let loader_type = match key.as_str() {
            "minecraft" => continue,
            "fabric-loader" => LoaderType::Fabric,
            "quilt-loader" => LoaderType::Quilt,
            "forge" => LoaderType::Forge,
            "neoforge" => LoaderType::NeoForge,
            other => {
                return Err(PackError::UnknownRequiredFeature {
                    feature: format!("mrpack.dependency={other}"),
                });
            }
        };
        seen.push(loader_type);
        loader = Some(LoaderRef::new(loader_type, version.clone()));
    }

    if seen.len() > 1 {
        let names: Vec<_> = seen.iter().map(|loader| loader.as_str()).collect();
        return Err(PackError::InvalidManifest {
            detail: format!(
                "modrinth.index.json declares more than one loader: {}",
                names.join(", ")
            ),
        });
    }

    Ok((GameRef::minecraft(minecraft.clone()), loader))
}

/// Writes the runtime block back into the `dependencies` object.
pub(crate) fn dependencies_from_runtime(runtime: &LockedRuntime) -> BTreeMap<String, String> {
    let mut dependencies = BTreeMap::new();
    dependencies.insert("minecraft".to_owned(), runtime.game.version.clone());
    if let Some(loader) = &runtime.loader {
        let key = match loader.loader_type {
            LoaderType::Vanilla => None,
            LoaderType::Fabric => Some("fabric-loader"),
            LoaderType::Quilt => Some("quilt-loader"),
            LoaderType::Forge => Some("forge"),
            LoaderType::NeoForge => Some("neoforge"),
        };
        if let Some(key) = key {
            dependencies.insert(key.to_owned(), loader.version.clone());
        }
    }
    dependencies
}

/// Builds a stable artifact id from a target path, avoiding collisions.
///
/// Ids are slugs, but paths are not, so two different paths can normalize to the
/// same slug. The caller passes a set of already-used ids and the first free
/// `-2`, `-3`, ... suffix is chosen. Input files must be processed in a stable
/// order for this to be deterministic.
pub(crate) fn artifact_id_for_path(
    path: &str,
    used: &mut BTreeSet<String>,
) -> Result<pack_core::ArtifactId, PackError> {
    let base = slugify(path).unwrap_or_else(|| "file".to_owned());
    let mut candidate = base.clone();
    let mut counter = 2u32;
    while used.contains(&candidate) {
        let suffix = format!("-{counter}");
        let max_base = MAX_ENTRY_ID_LEN.saturating_sub(suffix.len());
        let mut trimmed = base[..base.len().min(max_base)].to_owned();
        trim_separators(&mut trimmed);
        if trimmed.is_empty() {
            trimmed.push_str("file");
        }
        candidate = format!("{trimmed}{suffix}");
        counter += 1;
    }
    used.insert(candidate.clone());
    pack_core::ArtifactId::new(candidate)
}

/// ASCII slug used for ids. Returns `None` when nothing usable is left.
fn slugify(value: &str) -> Option<String> {
    let mut out = String::new();
    let mut separator = false;
    for ch in value.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            out.push(lower);
            separator = false;
        } else if !out.is_empty() && !separator {
            out.push('-');
            separator = true;
        }
    }
    trim_separators(&mut out);
    if out.is_empty() { None } else { Some(out) }
}

fn trim_separators(value: &mut String) {
    while value.ends_with(['-', '.', '_']) {
        value.pop();
    }
}

/// Required on at least one side, for the `Artifact.required` flag.
pub(crate) fn is_required(side: Side) -> bool {
    [
        pack_core::Environment::Client,
        pack_core::Environment::Server,
    ]
    .into_iter()
    .any(|environment| side.support_for(environment) == EnvironmentSupport::Required)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_env_combination_maps_to_the_expected_side() {
        use crate::index::MrpackSide;
        let side = |client, server| MrpackEnv { client, server };
        let required = MrpackSide::Required;
        let optional = MrpackSide::Optional;
        let unsupported = MrpackSide::Unsupported;

        assert_eq!(side_from_env(None, "x").expect("default"), Side::Both);
        assert_eq!(
            side_from_env(Some(side(required, unsupported)), "x").expect("client"),
            Side::Client
        );
        assert_eq!(
            side_from_env(Some(side(unsupported, required)), "x").expect("server"),
            Side::Server
        );
        assert_eq!(
            side_from_env(Some(side(optional, optional)), "x").expect("optional"),
            Side::Optional(EnvironmentMatrix::new(optional.into(), optional.into()))
        );
        assert_eq!(
            side_from_env(Some(side(required, optional)), "x").expect("mixed"),
            Side::Optional(EnvironmentMatrix::new(required.into(), optional.into()))
        );
        assert_eq!(
            side_from_env(Some(side(optional, unsupported)), "x").expect("optional client"),
            Side::Optional(EnvironmentMatrix::new(optional.into(), unsupported.into()))
        );
        assert!(
            side_from_env(Some(side(unsupported, unsupported)), "x").is_err(),
            "both sides unsupported is not installable"
        );
    }

    #[test]
    fn env_roundtrips_through_side() {
        for side in [
            Side::Both,
            Side::Client,
            Side::Server,
            Side::Optional(EnvironmentMatrix::new(
                EnvironmentSupport::Optional,
                EnvironmentSupport::Required,
            )),
        ] {
            let env = env_from_side(side);
            assert_eq!(side_from_env(Some(env), "x").expect("side"), side);
        }
    }

    #[test]
    fn version_normalization_handles_real_author_strings() {
        assert_eq!(pack_version(Some("1.21.4")).0, Version::new(1, 21, 4));
        assert_eq!(pack_version(Some("1.2")).0, Version::new(1, 2, 0));
        assert_eq!(pack_version(Some("v2")).0, Version::new(2, 0, 0));
        assert_eq!(
            pack_version(Some("1.0.0-beta.1")).0,
            Version::parse("1.0.0-beta.1").expect("prerelease")
        );
        assert_eq!(pack_version(Some("release")).0, Version::new(0, 0, 0));
        assert!(pack_version(Some("1.2")).1.is_some());
        assert!(pack_version(None).1.is_some());
    }

    #[test]
    fn pack_id_is_a_safe_slug() {
        let id = pack_id_from_name("My Cool Pack!").expect("id");
        assert_eq!(id.as_str(), "modrinth.my-cool-pack");
        let long = "a".repeat(300);
        let id = pack_id_from_name(&long).expect("id");
        assert!(id.as_str().len() <= pack_core::model::ids::MAX_PACK_ID_LEN);
        assert!(!id.as_str().ends_with('-'));
    }

    #[test]
    fn artifact_ids_do_not_collide() {
        let mut used = BTreeSet::new();
        let first = artifact_id_for_path("mods/a-b.jar", &mut used).expect("id");
        let second = artifact_id_for_path("mods/a_b.jar", &mut used).expect("id");
        assert_ne!(first, second);
        assert!(second.as_str().ends_with("-2"));
    }

    #[test]
    fn known_dependencies_map_to_a_loader_and_unknown_is_typed() {
        let dependencies = BTreeMap::from([
            ("minecraft".to_owned(), "1.21.1".to_owned()),
            ("fabric-loader".to_owned(), "0.16.9".to_owned()),
        ]);
        let (game, loader) = loader_from_dependencies(&dependencies).expect("runtime");
        assert_eq!(game.version, "1.21.1");
        assert_eq!(loader.expect("loader").loader_type, LoaderType::Fabric);

        let unknown = BTreeMap::from([
            ("minecraft".to_owned(), "1.21.1".to_owned()),
            ("rift".to_owned(), "1.0".to_owned()),
        ]);
        assert_eq!(
            loader_from_dependencies(&unknown)
                .expect_err("unknown")
                .code(),
            "unknown_required_feature"
        );
    }

    #[test]
    fn runtime_dependencies_roundtrip() {
        let runtime = LockedRuntime {
            game: GameRef::minecraft("1.21.1"),
            loader: Some(LoaderRef::new(LoaderType::NeoForge, "21.1.1")),
            java: None,
        };
        let dependencies = dependencies_from_runtime(&runtime);
        assert_eq!(
            dependencies.get("minecraft").map(String::as_str),
            Some("1.21.1")
        );
        assert_eq!(
            dependencies.get("neoforge").map(String::as_str),
            Some("21.1.1")
        );
    }
}
