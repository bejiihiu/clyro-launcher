//! Derived version documents for loaders.
//!
//! A loader profile is an overlay, not a full version: it names the vanilla parent in
//! `inheritsFrom`, replaces the main class and carries only the loader's own libraries
//! and arguments. Writing that document (instead of a flattened copy) keeps the launch
//! merge honest: parent arguments are appended once, loader libraries stay first on the
//! classpath and the installed profile still points at the exact vanilla id.
//!
//! Forge and NeoForge installers publish the same shape in their `version.json`; the
//! only difference is that it is read from a validated installer archive instead of a
//! meta endpoint.

use launcher_metadata::{Library, LibraryDownloads, VersionId, VersionJson};

use crate::adapter::ResolvedLoader;
use crate::error::InstallError;
use crate::plan::{PlannedProfile, ProfileKind};
use crate::request::InstallRequest;

/// Turn a resolved loader profile into the derived version document.
pub(crate) fn overlay_profile(
    loader: &str,
    request: &InstallRequest,
    game: &VersionJson,
    resolved: &ResolvedLoader,
) -> Result<PlannedProfile, InstallError> {
    let profile = resolved.profile().ok_or_else(|| {
        InstallError::request(format!(
            "loader `{loader}` resolved without a Fabric/Quilt profile"
        ))
    })?;
    if request.game.version != game.id.as_str() {
        return Err(InstallError::request(format!(
            "metadata returned `{}` for requested `{}`",
            game.id, request.game.version
        )));
    }
    if profile.inherits_from != game.id.as_str() {
        return Err(InstallError::request(format!(
            "loader profile `{}` inherits from `{}` but the game is `{}`",
            profile.id, profile.inherits_from, game.id
        )));
    }

    let id = VersionId::new(profile.id.clone())
        .map_err(|error| InstallError::request(format!("invalid loader profile id: {error}")))?;
    let libraries: Vec<Library> = profile
        .libraries
        .iter()
        .map(|library| Library {
            name: library.name.clone(),
            downloads: LibraryDownloads::default(),
            natives: Default::default(),
            rules: Vec::new(),
            extract: None,
            url: (!library.url.trim().is_empty()).then(|| library.url.clone()),
        })
        .collect();

    let document = VersionJson {
        id,
        version_type: profile
            .profile_type
            .clone()
            .unwrap_or_else(|| game.version_type.clone()),
        time: if profile.time.trim().is_empty() {
            game.time.clone()
        } else {
            profile.time.clone()
        },
        release_time: if profile.release_time.trim().is_empty() {
            game.release_time.clone()
        } else {
            profile.release_time.clone()
        },
        main_class: profile.main_class.clone(),
        assets: None,
        asset_index: None,
        downloads: launcher_metadata::Downloads::default(),
        libraries,
        java_version: None,
        arguments: Some(profile.arguments.clone()),
        minecraft_arguments: None,
        logging: None,
        compliance_level: None,
        inherits_from: Some(game.id.clone()),
        jar: None,
    };

    let raw_json = serde_json::to_string(&document)
        .map_err(|error| InstallError::request(format!("profile serialization failed: {error}")))?;
    Ok(PlannedProfile {
        id: profile.id.clone(),
        kind: ProfileKind::Derived,
        loader: Some(loader.to_owned()),
        source: loader.to_owned(),
        raw_json,
    })
}

/// Turn a Forge/NeoForge installer `version.json` into the derived version document.
pub(crate) fn installer_profile(
    loader: &str,
    request: &InstallRequest,
    game: &VersionJson,
    resolved: &ResolvedLoader,
) -> Result<PlannedProfile, InstallError> {
    let version = resolved.installer_version().ok_or_else(|| {
        InstallError::request(format!(
            "loader `{loader}` resolved without an installer version document"
        ))
    })?;
    if request.game.version != game.id.as_str() {
        return Err(InstallError::request(format!(
            "metadata returned `{}` for requested `{}`",
            game.id, request.game.version
        )));
    }
    if version.inherits_from.as_deref() != Some(game.id.as_str()) {
        return Err(InstallError::request(format!(
            "installer profile `{}` inherits from `{}` but the game is `{}`",
            version.id,
            version.inherits_from.as_deref().unwrap_or("<missing>"),
            game.id
        )));
    }
    if version.arguments.is_none() && version.minecraft_arguments.is_none() {
        return Err(InstallError::request(format!(
            "installer profile `{}` carries neither arguments nor minecraftArguments",
            version.id
        )));
    }

    let id = VersionId::new(version.id.clone())
        .map_err(|error| InstallError::request(format!("invalid installer profile id: {error}")))?;
    let document = VersionJson {
        id,
        version_type: version
            .version_type
            .clone()
            .unwrap_or_else(|| game.version_type.clone()),
        time: if version.time.trim().is_empty() {
            game.time.clone()
        } else {
            version.time.clone()
        },
        release_time: if version.release_time.trim().is_empty() {
            game.release_time.clone()
        } else {
            version.release_time.clone()
        },
        main_class: version.main_class.clone(),
        assets: version.assets.clone(),
        asset_index: None,
        downloads: launcher_metadata::Downloads::default(),
        libraries: version.libraries.clone(),
        java_version: None,
        arguments: version.arguments.clone(),
        minecraft_arguments: version.minecraft_arguments.clone(),
        logging: version
            .logging
            .clone()
            .filter(|logging| logging.client.is_some()),
        compliance_level: None,
        inherits_from: Some(game.id.clone()),
        jar: version.jar.clone(),
    };
    let raw_json = serde_json::to_string(&document)
        .map_err(|error| InstallError::request(format!("profile serialization failed: {error}")))?;
    Ok(PlannedProfile {
        id: version.id.clone(),
        kind: ProfileKind::Derived,
        loader: Some(loader.to_owned()),
        source: loader.to_owned(),
        raw_json,
    })
}
