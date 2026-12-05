//! TOML shapes of the three packwiz documents.
//!
//! These are intentionally close to the wire format, with defaults matching the
//! packwiz reference: a missing `pack-format` means `packwiz:1.0.0`, a missing
//! index hash-format means `sha256`, and a missing side means `both`. Unknown
//! keys are ignored so a newer packwiz tool that added a field still parses.

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::PackwizError;

/// `pack.toml`.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
pub(crate) struct PackToml {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(
        rename = "pack-format",
        default = "default_pack_format",
        skip_serializing_if = "String::is_empty"
    )]
    pub pack_format: String,
    pub index: PackIndexRef,
    pub versions: PackVersions,
}

fn default_pack_format() -> String {
    crate::DEFAULT_PACK_FORMAT.to_owned()
}

/// The `[index]` table of `pack.toml`.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
pub(crate) struct PackIndexRef {
    pub file: String,
    #[serde(rename = "hash-format")]
    pub hash_format: String,
    pub hash: String,
}

/// The `[versions]` table of `pack.toml`.
#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
pub(crate) struct PackVersions {
    pub minecraft: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fabric: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forge: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quilt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub neoforge: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub liteloader: Option<String>,
}

/// `index.toml`.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
pub(crate) struct IndexToml {
    #[serde(rename = "hash-format", default = "default_hash_format")]
    pub hash_format: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<IndexFile>,
}

fn default_hash_format() -> String {
    "sha256".to_owned()
}

/// One `[[files]]` entry.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
pub(crate) struct IndexFile {
    pub file: String,
    pub hash: String,
    #[serde(
        rename = "hash-format",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub hash_format: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metafile: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preserve: Option<bool>,
}

impl IndexFile {
    /// True when this entry points at a `*.pw.toml` metadata document.
    pub(crate) fn is_metafile(&self) -> bool {
        self.metafile.unwrap_or(false)
    }
}

/// A `*.pw.toml` document.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
pub(crate) struct ModToml {
    pub name: String,
    pub filename: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin: Option<bool>,
    pub download: ModDownload,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option: Option<ModOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update: Option<ModUpdate>,
}

/// The `[download]` table.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
pub(crate) struct ModDownload {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
    #[serde(rename = "hash-format")]
    pub hash_format: String,
    pub hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Launcher extension: packwiz itself has no size field, but preserving the
    /// real size lets a round trip build a final lock. Packwiz ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

/// The `[option]` table.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
pub(crate) struct ModOption {
    pub optional: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// The `[update]` table.
#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
pub(crate) struct ModUpdate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modrinth: Option<ModrinthUpdate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub curseforge: Option<CurseforgeUpdate>,
}

/// `[update.modrinth]`.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
pub(crate) struct ModrinthUpdate {
    #[serde(rename = "mod-id")]
    pub mod_id: String,
    pub version: String,
}

/// `[update.curseforge]`.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
pub(crate) struct CurseforgeUpdate {
    #[serde(rename = "project-id")]
    pub project_id: u64,
    #[serde(rename = "file-id")]
    pub file_id: u64,
}

pub(crate) fn parse_pack(file: &str, text: &str) -> Result<PackToml, PackwizError> {
    parse_toml(file, text)
}

pub(crate) fn parse_index(file: &str, text: &str) -> Result<IndexToml, PackwizError> {
    parse_toml(file, text)
}

pub(crate) fn parse_metafile(file: &str, text: &str) -> Result<ModToml, PackwizError> {
    parse_toml(file, text)
}

fn parse_toml<T: DeserializeOwned>(file: &str, text: &str) -> Result<T, PackwizError> {
    toml::from_str(text).map_err(|error| PackwizError::InvalidDocument {
        file: file.to_owned(),
        detail: error.to_string(),
    })
}

pub(crate) fn serialize_pack(pack: &PackToml) -> Result<String, PackwizError> {
    serialize_toml(crate::PACK_FILE, pack)
}

pub(crate) fn serialize_index(index: &IndexToml) -> Result<String, PackwizError> {
    serialize_toml(crate::INDEX_FILE, index)
}

pub(crate) fn serialize_metafile(file: &str, metafile: &ModToml) -> Result<String, PackwizError> {
    serialize_toml(file, metafile)
}

fn serialize_toml<T: Serialize>(file: &str, value: &T) -> Result<String, PackwizError> {
    let mut text =
        toml::to_string_pretty(value).map_err(|error| PackwizError::InvalidDocument {
            file: file.to_owned(),
            detail: format!("could not serialize: {error}"),
        })?;
    if !text.ends_with('\n') {
        text.push('\n');
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PACK: &str = r#"
name = "Example"
author = "someone"
version = "1.0.0"
pack-format = "packwiz:1.1.0"

[index]
file = "index.toml"
hash-format = "sha256"
hash = "abc"

[versions]
minecraft = "1.20.1"
fabric = "0.15.0"
"#;

    #[test]
    fn pack_defaults_and_loader_pick() {
        let pack = parse_pack(PACK_FILE_FOR_TEST, PACK).expect("pack");
        assert_eq!(pack.name, "Example");
        assert_eq!(pack.versions.fabric.as_deref(), Some("0.15.0"));

        let minimal = r#"
name = "Old"
[index]
file = "index.toml"
hash-format = "sha1"
hash = "a"

[versions]
minecraft = "1.19"
"#;
        let pack = parse_pack(PACK_FILE_FOR_TEST, minimal).expect("old pack");
        assert_eq!(pack.pack_format, crate::DEFAULT_PACK_FORMAT);
    }

    const PACK_FILE_FOR_TEST: &str = "pack.toml";

    #[test]
    fn real_modrinth_metafile_parses() {
        let text = r#"
name = "Borderless Mining"
filename = "borderless-mining-1.1.5+1.19.jar"
side = "client"

[download]
url = "https://cdn.modrinth.com/data/kYq5qkSL/versions/1.1.5+1.19/borderless-mining-1.1.5%2B1.19.jar"
hash-format = "sha1"
hash = "08f98e28057a0fbdb288c947b7871def4b18b176"

[update]
[update.modrinth]
mod-id = "kYq5qkSL"
version = "gqoXgtxO"
"#;
        let metafile = parse_metafile("mods/borderless.pw.toml", text).expect("metafile");
        assert_eq!(metafile.side.as_deref(), Some("client"));
        let update = metafile.update.expect("update");
        assert_eq!(update.modrinth.expect("modrinth").mod_id, "kYq5qkSL");
    }
}
