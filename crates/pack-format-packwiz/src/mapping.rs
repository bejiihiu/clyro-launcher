//! Translation between packwiz concepts and the normalized model.
//!
//! The interesting choices live here:
//!
//! - packwiz has no pack id, so one is derived from the name;
//! - `version` is a free string while `PackManifest.version` is semver;
//! - `versions` can name at most one loader, and `liteloader` has no loader type
//!   in the model;
//! - update metadata has no model field of its own, so it is encoded in
//!   `ArtifactMetadata.provider_version` and decoded on export;
//! - provider sources carry no URL, so the original download URL is kept in
//!   `ArtifactMetadata.project_url` when one exists. It is still a URL a human can
//!   open, just the file rather than the project page.

use std::collections::BTreeSet;

use pack_core::model::ids::MAX_ENTRY_ID_LEN;
use pack_core::{
    ArtifactKind, Environment, EnvironmentSupport, GameRef, LoaderRef, LoaderType, PackError,
    PackId, Side,
};
use semver::Version;
use url::Url;

use crate::METAFILE_EXTENSION;
use crate::PackwizError;
use crate::wire::PackVersions;

/// A provider update source preserved across the normalized model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UpdateInfo {
    /// `[update.modrinth]`.
    Modrinth { mod_id: String, version: String },
    /// `[update.curseforge]`.
    Curseforge { project_id: u64, file_id: u64 },
}

impl UpdateInfo {
    /// Encodes the source into `ArtifactMetadata.provider_version`.
    pub(crate) fn encode(&self) -> String {
        match self {
            Self::Modrinth { mod_id, version } => {
                format!("packwiz:modrinth:{mod_id}@{version}")
            }
            Self::Curseforge {
                project_id,
                file_id,
            } => format!("packwiz:curseforge:{project_id}@{file_id}"),
        }
    }

    /// Decodes a value written by [`UpdateInfo::encode`].
    pub(crate) fn decode(value: &str) -> Option<Self> {
        let rest = value.strip_prefix("packwiz:")?;
        let (kind, payload) = rest.split_once(':')?;
        let (left, right) = payload.split_once('@')?;
        match kind {
            "modrinth" if !left.is_empty() && !right.is_empty() => Some(Self::Modrinth {
                mod_id: left.to_owned(),
                version: right.to_owned(),
            }),
            "curseforge" => Some(Self::Curseforge {
                project_id: left.parse().ok()?,
                file_id: right.parse().ok()?,
            }),
            _ => None,
        }
    }
}

/// Builds a pack id from the human-readable pack name.
pub(crate) fn pack_id_from_name(name: &str) -> Result<PackId, PackwizError> {
    let base = slugify(name).unwrap_or_else(|| "imported-pack".to_owned());
    let mut id = format!("packwiz.{base}");
    if id.len() > pack_core::model::ids::MAX_PACK_ID_LEN {
        id.truncate(pack_core::model::ids::MAX_PACK_ID_LEN);
        trim_separators(&mut id);
    }
    PackId::new(id).map_err(PackwizError::Pack)
}

/// Turns the free-form `version` into a semver pack version.
pub(crate) fn pack_version(raw: Option<&str>) -> (Version, Option<String>) {
    let Some(raw) = raw else {
        return (
            Version::new(0, 0, 0),
            Some("pack.toml has no version; using 0.0.0".to_owned()),
        );
    };
    if let Ok(version) = Version::parse(raw) {
        return (version, None);
    }
    if let Some(version) = numeric_version(raw) {
        return (
            version.clone(),
            Some(format!("version `{raw}` is not semver; using {version}")),
        );
    }
    (
        Version::new(0, 0, 0),
        Some(format!("version `{raw}` is not semver; using 0.0.0")),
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

/// Reads the Minecraft and loader versions from `[versions]`.
pub(crate) fn loader_from_versions(
    versions: &PackVersions,
) -> Result<(GameRef, Option<LoaderRef>), PackwizError> {
    if versions.minecraft.trim().is_empty() {
        return Err(PackwizError::MissingField {
            file: crate::PACK_FILE.to_owned(),
            field: "versions.minecraft".to_owned(),
        });
    }

    let mut found: Vec<(&'static str, &str)> = Vec::new();
    if let Some(value) = versions.fabric.as_deref() {
        found.push(("fabric", value));
    }
    if let Some(value) = versions.forge.as_deref() {
        found.push(("forge", value));
    }
    if let Some(value) = versions.quilt.as_deref() {
        found.push(("quilt", value));
    }
    if let Some(value) = versions.neoforge.as_deref() {
        found.push(("neoforge", value));
    }
    if let Some(value) = versions.liteloader.as_deref() {
        found.push(("liteloader", value));
    }

    if found.len() > 1 {
        let names: Vec<_> = found.iter().map(|(name, _)| *name).collect();
        return Err(PackwizError::Conflict {
            detail: format!(
                "pack.toml declares more than one loader: {}",
                names.join(", ")
            ),
        });
    }

    let loader = match found.first().copied() {
        None => None,
        Some(("fabric", value)) => Some(LoaderRef::new(LoaderType::Fabric, value)),
        Some(("forge", value)) => Some(LoaderRef::new(LoaderType::Forge, value)),
        Some(("quilt", value)) => Some(LoaderRef::new(LoaderType::Quilt, value)),
        Some(("neoforge", value)) => Some(LoaderRef::new(LoaderType::NeoForge, value)),
        Some((other, _)) => {
            return Err(PackwizError::Pack(PackError::UnknownRequiredFeature {
                feature: format!("loader.type={other}"),
            }));
        }
    };

    Ok((GameRef::minecraft(versions.minecraft.clone()), loader))
}

/// Maps a packwiz `side` value onto [`Side`].
pub(crate) fn side_from_str(value: Option<&str>, item: &str) -> Result<Side, PackwizError> {
    match value.unwrap_or("both").trim().to_ascii_lowercase().as_str() {
        "" | "both" => Ok(Side::Both),
        "client" => Ok(Side::Client),
        "server" => Ok(Side::Server),
        other => Err(PackwizError::InvalidDocument {
            file: item.to_owned(),
            detail: format!("unknown side `{other}`"),
        }),
    }
}

/// Picks the packwiz side token for a normalized side.
///
/// `Optional` can only be approximated: packwiz has no per-environment matrix,
/// so the exporter reports the approximation and writes the broadest usable side.
pub(crate) fn side_to_str(side: Side) -> &'static str {
    let client = side.support_for(Environment::Client).is_usable();
    let server = side.support_for(Environment::Server).is_usable();
    match (client, server) {
        (true, true) => "both",
        (true, false) => "client",
        (false, true) => "server",
        (false, false) => "both",
    }
}

/// True when the side is exact in packwiz terms.
pub(crate) fn side_is_exact(side: Side) -> bool {
    match side {
        Side::Both | Side::Client | Side::Server => true,
        Side::Optional(matrix) => {
            matrix.client == EnvironmentSupport::Required
                && matrix.server == EnvironmentSupport::Required
                || matrix.client == EnvironmentSupport::Required
                    && matrix.server == EnvironmentSupport::Unsupported
                || matrix.client == EnvironmentSupport::Unsupported
                    && matrix.server == EnvironmentSupport::Required
        }
    }
}

/// Guesses an artifact kind from a destination path.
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

/// Builds a stable artifact id from a target path, avoiding collisions.
pub(crate) fn artifact_id_for_target(
    target: &str,
    used: &mut BTreeSet<String>,
) -> Result<pack_core::ArtifactId, PackwizError> {
    let base = slugify(target).unwrap_or_else(|| "file".to_owned());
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
    pack_core::ArtifactId::new(candidate).map_err(PackwizError::Pack)
}

/// Resolves the destination of a metafile: `filename` is relative to the
/// metafile itself, so `mods/foo.pw.toml` plus `bar.jar` is `mods/bar.jar`.
pub(crate) fn target_from_metafile(metafile: &str, filename: &str) -> Result<String, PackwizError> {
    let directory = metafile.rsplit_once('/').map(|(directory, _)| directory);
    let target = match directory {
        Some(directory) if !directory.is_empty() => format!("{directory}/{filename}"),
        _ => filename.to_owned(),
    };
    pack_core::validation::paths::validate_relative_path(&target)?;
    Ok(target)
}

/// The `filename` field for a metafile living in the target's parent directory.
pub(crate) fn metafile_filename(target: &str) -> String {
    target
        .rsplit_once('/')
        .map(|(_, name)| name)
        .unwrap_or(target)
        .to_owned()
}

/// Deterministic, collision-free metafile path for one target.
pub(crate) fn metafile_path_for_target(target: &str, used: &mut BTreeSet<String>) -> String {
    let (directory, name) = match target.rsplit_once('/') {
        Some((directory, name)) => (Some(directory), name),
        None => (None, target),
    };
    let stem = name
        .rsplit_once('.')
        .map(|(stem, _)| stem)
        .filter(|stem| !stem.is_empty())
        .unwrap_or(name);
    let base = slugify(stem).unwrap_or_else(|| "file".to_owned());

    let mut counter = 1u32;
    loop {
        let candidate_name = if counter == 1 {
            format!("{base}{METAFILE_EXTENSION}")
        } else {
            format!("{base}-{counter}{METAFILE_EXTENSION}")
        };
        let candidate = match directory {
            Some(directory) if !directory.is_empty() => format!("{directory}/{candidate_name}"),
            _ => candidate_name,
        };
        if !used.contains(&candidate) {
            used.insert(candidate.clone());
            return candidate;
        }
        counter += 1;
    }
}

/// Validates a download URL and returns it unchanged.
pub(crate) fn validate_download_url(field: &str, value: &str) -> Result<(), PackwizError> {
    let parsed = Url::parse(value).map_err(|_| PackwizError::InvalidUrl {
        field: field.to_owned(),
        detail: "not a valid URL".to_owned(),
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(PackwizError::InvalidUrl {
            field: field.to_owned(),
            detail: "only http and https are supported".to_owned(),
        });
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(PackwizError::InvalidUrl {
            field: field.to_owned(),
            detail: "URL has no host".to_owned(),
        });
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(PackwizError::InvalidUrl {
            field: field.to_owned(),
            detail: "URL contains credentials".to_owned(),
        });
    }
    Ok(())
}

/// Canonical Modrinth CDN URL for a project/version file.
pub(crate) fn modrinth_cdn_url(
    project_id: &str,
    version_id: &str,
    filename: &str,
) -> Result<String, PackwizError> {
    let mut url =
        Url::parse("https://cdn.modrinth.com/").map_err(|_| PackwizError::InvalidUrl {
            field: "update.modrinth".to_owned(),
            detail: "could not build the CDN URL".to_owned(),
        })?;
    url.path_segments_mut()
        .map_err(|_| PackwizError::InvalidUrl {
            field: "update.modrinth".to_owned(),
            detail: "could not build the CDN URL".to_owned(),
        })?
        .extend(["data", project_id, "versions", version_id, filename]);
    Ok(url.to_string())
}

/// ASCII slug used for ids and metafile names.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_info_roundtrips() {
        for info in [
            UpdateInfo::Modrinth {
                mod_id: "kYq5qkSL".into(),
                version: "gqoXgtxO".into(),
            },
            UpdateInfo::Curseforge {
                project_id: 327154,
                file_id: 3643025,
            },
        ] {
            let encoded = info.encode();
            assert_eq!(UpdateInfo::decode(&encoded), Some(info));
        }
        assert!(UpdateInfo::decode("nonsense").is_none());
    }

    #[test]
    fn sides_map_both_ways() {
        assert_eq!(side_from_str(None, "x").expect("both"), Side::Both);
        assert_eq!(
            side_from_str(Some("client"), "x").expect("client"),
            Side::Client
        );
        assert!(side_from_str(Some("proxy"), "x").is_err());
        for side in [Side::Both, Side::Client, Side::Server] {
            let text = side_to_str(side);
            assert_eq!(side_from_str(Some(text), "x").expect("back"), side);
            assert!(side_is_exact(side));
        }
    }

    #[test]
    fn metafile_target_is_relative_to_the_metafile() {
        assert_eq!(
            target_from_metafile("mods/foo.pw.toml", "bar.jar").expect("target"),
            "mods/bar.jar"
        );
        assert_eq!(
            target_from_metafile("pack.pw.toml", "bar.jar").expect("root"),
            "bar.jar"
        );
        assert!(target_from_metafile("mods/foo.pw.toml", "../escape.jar").is_err());
    }

    #[test]
    fn metafile_names_are_deterministic_and_unique() {
        let mut used = BTreeSet::new();
        let first = metafile_path_for_target("mods/sodium.jar", &mut used);
        let second = metafile_path_for_target("mods/sodium.jar", &mut used);
        assert_eq!(first, "mods/sodium.pw.toml");
        assert_eq!(second, "mods/sodium-2.pw.toml");
        assert_eq!(metafile_filename("mods/sodium.jar"), "sodium.jar");
    }

    #[test]
    fn version_normalization_handles_real_strings() {
        assert_eq!(pack_version(Some("1.21.4")).0, Version::new(1, 21, 4));
        assert_eq!(pack_version(Some("v2")).0, Version::new(2, 0, 0));
        assert_eq!(pack_version(Some("release")).0, Version::new(0, 0, 0));
        assert!(pack_version(None).1.is_some());
    }

    #[test]
    fn loaders_are_exclusive_and_unknown_is_typed() {
        let versions = PackVersions {
            minecraft: "1.20.1".into(),
            fabric: Some("0.15.0".into()),
            ..PackVersions::default()
        };
        let (game, loader) = loader_from_versions(&versions).expect("runtime");
        assert_eq!(game.version, "1.20.1");
        assert_eq!(loader.expect("loader").loader_type, LoaderType::Fabric);

        let both = PackVersions {
            minecraft: "1.20.1".into(),
            fabric: Some("0.15.0".into()),
            forge: Some("47.2.0".into()),
            ..PackVersions::default()
        };
        assert!(loader_from_versions(&both).is_err());

        let liteloader = PackVersions {
            minecraft: "1.12.2".into(),
            liteloader: Some("1.12.2".into()),
            ..PackVersions::default()
        };
        assert!(loader_from_versions(&liteloader).is_err());
    }

    #[test]
    fn modrinth_cdn_url_encodes_the_file_name() {
        let url = modrinth_cdn_url("kYq5qkSL", "gqoXgtxO", "borderless mining.jar").expect("url");
        assert!(url.starts_with("https://cdn.modrinth.com/data/kYq5qkSL/versions/gqoXgtxO/"));
        assert!(url.contains("borderless%20mining.jar"));
    }
}
