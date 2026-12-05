//! Translation between the CurseForge wire model and `pack-core`.
//!
//! The format has no pack id, stores one author string and uses a flat loader id.
//! Those are the only non-mechanical mappings; the docs on each function explain
//! what is approximated and what is kept verbatim.

use pack_core::{ArtifactId, LoaderRef, LoaderType, PackError, PackId};
use pack_format_api::FormatError;
use semver::Version;

/// Builds a pack id from the human-readable pack name.
///
/// The manifest has no id, so a reverse-DNS-ish `curseforge.<slug>` is the most
/// honest stable value. The original name stays in the normalized manifest.
pub(crate) fn pack_id_from_name(name: &str) -> Result<PackId, PackError> {
    let base = slugify(name).unwrap_or_else(|| "imported-pack".to_owned());
    let mut id = format!("curseforge.{base}");
    if id.len() > pack_core::model::ids::MAX_PACK_ID_LEN {
        id.truncate(pack_core::model::ids::MAX_PACK_ID_LEN);
        trim_separators(&mut id);
    }
    PackId::new(id)
}

/// Turns the free-form pack version into semver, warning when it had to be coerced.
pub(crate) fn pack_version(raw: &str) -> (Version, Option<String>) {
    let raw = raw.trim();
    if raw.is_empty() {
        return (
            Version::new(0, 0, 0),
            Some("manifest.json has an empty `version`; using 0.0.0".to_owned()),
        );
    }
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

/// Parses a CurseForge loader id such as `forge-47.2.0`.
///
/// The prefix is matched exactly; an unknown loader is a typed capability error,
/// not a silent vanilla fallback. Everything after the first `-` is the loader
/// build, kept verbatim because Forge version strings are not semver.
pub(crate) fn parse_loader_id(id: &str) -> Result<LoaderRef, FormatError> {
    let id = id.trim();
    let Some((prefix, version)) = id.split_once('-') else {
        return Err(FormatError::InvalidInput {
            detail: format!("loader id `{id}` has no `<loader>-<version>` shape"),
        });
    };
    let version = version.trim();
    if version.is_empty() {
        return Err(FormatError::InvalidInput {
            detail: format!("loader id `{id}` has an empty version"),
        });
    }
    let loader_type = match prefix {
        "forge" => LoaderType::Forge,
        "neoforge" => LoaderType::NeoForge,
        "fabric" => LoaderType::Fabric,
        "quilt" => LoaderType::Quilt,
        other => {
            return Err(FormatError::Pack(PackError::UnknownRequiredFeature {
                feature: format!("loader.type={other}"),
            }));
        }
    };
    Ok(LoaderRef::new(loader_type, version))
}

/// Formats a loader back into the CurseForge id shape.
pub(crate) fn loader_wire_id(loader: &LoaderRef) -> String {
    format!("{}-{}", loader.loader_type.as_str(), loader.version)
}

/// Builds the stable artifact id for a provider file.
pub(crate) fn artifact_id(project_id: u64, file_id: u64) -> Result<ArtifactId, PackError> {
    ArtifactId::new(format!("cf-{project_id}-{file_id}"))
}

/// Deterministic placeholder destination used until the provider reports a file name.
///
/// CurseForge's manifest carries no file name. `mods/<projectID>-<fileID>.jar` is a
/// valid, unique relative path, so the draft lock stays well-formed. Provider
/// resolution replaces it with the real `fileName` before finalization.
pub(crate) fn placeholder_target(project_id: u64, file_id: u64) -> String {
    format!("mods/{project_id}-{file_id}.jar")
}

fn slugify(input: &str) -> Option<String> {
    let mut slug = String::with_capacity(input.len());
    let mut previous_separator = false;
    for character in input.chars() {
        if character.is_ascii_alphanumeric() {
            slug.push(character.to_ascii_lowercase());
            previous_separator = false;
        } else if !previous_separator && !slug.is_empty() {
            slug.push('-');
            previous_separator = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() { None } else { Some(slug) }
}

fn trim_separators(value: &mut String) {
    while value.ends_with(['.', '-', '_']) {
        value.pop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_documented_loader_prefix_maps_to_a_type() {
        let cases = [
            ("forge-47.2.0", LoaderType::Forge, "47.2.0"),
            ("neoforge-21.1.80", LoaderType::NeoForge, "21.1.80"),
            ("fabric-0.15.0", LoaderType::Fabric, "0.15.0"),
            ("quilt-0.23.0", LoaderType::Quilt, "0.23.0"),
        ];
        for (wire, expected_type, expected_version) in cases {
            let loader = parse_loader_id(wire).expect("loader");
            assert_eq!(loader.loader_type, expected_type);
            assert_eq!(loader.version, expected_version);
            assert_eq!(loader_wire_id(&loader), wire);
        }
    }

    #[test]
    fn unknown_and_malformed_loader_ids_are_typed() {
        let error = parse_loader_id("rift-1.0").expect_err("unknown");
        assert_eq!(error.code(), "unknown_required_feature");
        let error = parse_loader_id("forge").expect_err("no version");
        assert_eq!(error.code(), "invalid_input");
        let error = parse_loader_id("forge-").expect_err("empty version");
        assert_eq!(error.code(), "invalid_input");
    }

    #[test]
    fn pack_version_coerces_numeric_strings() {
        assert_eq!(pack_version("1.2.3").0, Version::new(1, 2, 3));
        let (version, warning) = pack_version("v1.2");
        assert_eq!(version, Version::new(1, 2, 0));
        assert!(warning.expect("warning").contains("not semver"));
        assert_eq!(pack_version("nightly").0, Version::new(0, 0, 0));
    }

    #[test]
    fn pack_ids_are_stable_slugs() {
        assert_eq!(
            pack_id_from_name("Example Pack 2.0").expect("id").as_str(),
            "curseforge.example-pack-2-0"
        );
        assert_eq!(
            pack_id_from_name("!!!").expect("id").as_str(),
            "curseforge.imported-pack"
        );
    }

    #[test]
    fn artifact_ids_and_placeholders_are_unique_and_valid() {
        let id = artifact_id(123, 456).expect("id");
        assert_eq!(id.as_str(), "cf-123-456");
        assert_eq!(placeholder_target(123, 456), "mods/123-456.jar");
        assert!(
            pack_core::validation::paths::validate_relative_path(&placeholder_target(1, 2)).is_ok()
        );
    }
}
