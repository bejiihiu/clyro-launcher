//! The per-version JSON model (`client.json`).
//!
//! One tolerant model covers 1.6.4 through the current 26.x scheme. The era differences are
//! exactly the fields that are optional here: `arguments` vs `minecraftArguments`, `javaVersion`,
//! `logging`, `complianceLevel`, and old `natives` maps. Library/rule/asset shapes are shared,
//! so splitting the model per era would only duplicate code.
//!
//! Unknown fields are ignored by serde. Required-by-meaning fields are validated after parsing
//! so callers get a [`crate::error::MetadataError::Schema`] with the document name instead of a panic or a
//! silently empty value.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::error::{Result, parse_json, parse_url, schema};
use crate::id::VersionId;
use crate::mojang::manifest::VersionType;
use crate::mojang::rules::Rule;

/// Document name used in parse/schema errors.
const DOCUMENT: &str = "version json";

/// A downloadable file with Mojang's SHA-1 and size.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadInfo {
    /// SHA-1 digest, when the document carries one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha1: Option<String>,
    /// Size in bytes, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// Download URL. Some Forge-era metadata leaves this empty and resolves it elsewhere.
    #[serde(default)]
    pub url: String,
    /// Maven-style relative path, present on library artifacts but not version downloads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

impl DownloadInfo {
    /// Whether there is a URL to download from.
    pub fn is_empty(&self) -> bool {
        self.url.trim().is_empty()
    }

    /// Parse the URL with a typed error.
    pub fn parsed_url(&self) -> Result<Url> {
        parse_url(&self.url)
    }
}

/// `downloads` block of a version.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Downloads {
    /// Client jar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<DownloadInfo>,
    /// Server jar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<DownloadInfo>,
    /// Client mappings (1.14.4+).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_mappings: Option<DownloadInfo>,
    /// Server mappings (1.14.4+).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_mappings: Option<DownloadInfo>,
    /// Old Windows server bundle (some 1.7.x versions).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub windows_server: Option<DownloadInfo>,
}

/// `assetIndex` reference in a version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssetIndexRef {
    /// Index id, e.g. `26`, `1.8.9`, `legacy`, `pre-1.6`.
    pub id: String,
    /// SHA-1 of the index document.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha1: Option<String>,
    /// Compressed size in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// Uncompressed total size in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_size: Option<u64>,
    /// Index URL.
    pub url: String,
}

impl AssetIndexRef {
    /// Parse the URL with a typed error.
    pub fn parsed_url(&self) -> Result<Url> {
        parse_url(&self.url)
    }
}

/// `javaVersion` block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JavaVersion {
    /// Major version, authoritative for runtime selection.
    pub major_version: u32,
    /// Mojang runtime component name, e.g. `java-runtime-delta`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub component: Option<String>,
    /// Platform string, when the document includes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
}

/// `arguments` block (1.13+).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Arguments {
    /// Game arguments.
    #[serde(default)]
    pub game: Vec<Argument>,
    /// JVM arguments.
    #[serde(default)]
    pub jvm: Vec<Argument>,
    /// Suggested user JVM arguments (`default-user-jvm`, seen in 26.x).
    #[serde(rename = "default-user-jvm", default)]
    pub default_user_jvm: Vec<Argument>,
}

/// One entry of an argument list: a plain string or a rule-gated value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Argument {
    /// Always emitted.
    Plain(String),
    /// Emitted only when every rule matches.
    Conditional {
        /// Rules that gate the value.
        #[serde(default)]
        rules: Vec<Rule>,
        /// One value or a list of values.
        value: ArgumentValue,
    },
}

impl Argument {
    /// Rules attached to this argument (empty for plain strings).
    pub fn rules(&self) -> &[Rule] {
        match self {
            Self::Plain(_) => &[],
            Self::Conditional { rules, .. } => rules,
        }
    }

    /// The values, regardless of whether this is a plain or conditional entry.
    pub fn values(&self) -> Vec<&str> {
        match self {
            Self::Plain(value) => vec![value.as_str()],
            Self::Conditional { value, .. } => value.values(),
        }
    }
}

/// One or many argument values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ArgumentValue {
    /// A single value.
    Single(String),
    /// Multiple values.
    Many(Vec<String>),
}

impl ArgumentValue {
    /// Borrow the values as a slice.
    pub fn values(&self) -> Vec<&str> {
        match self {
            Self::Single(value) => vec![value.as_str()],
            Self::Many(values) => values.iter().map(String::as_str).collect(),
        }
    }
}

/// `extract` block of a native library.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Extract {
    /// Path prefixes that must not be extracted.
    #[serde(default)]
    pub exclude: Vec<String>,
}

/// `downloads` block of a library.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryDownloads {
    /// Main artifact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact: Option<DownloadInfo>,
    /// Native classifiers keyed by `natives-<os>` or similar.
    #[serde(default)]
    pub classifiers: BTreeMap<String, DownloadInfo>,
}

/// One `libraries[]` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Library {
    /// Maven coordinate, kept as a string; parsing belongs to the resolver.
    pub name: String,
    /// Artifact and classifier downloads.
    #[serde(default)]
    pub downloads: LibraryDownloads,
    /// Old-style native mapping: `windows`/`linux`/`osx` -> classifier suffix.
    #[serde(default)]
    pub natives: BTreeMap<String, String>,
    /// Rules that decide whether the library applies.
    #[serde(default)]
    pub rules: Vec<Rule>,
    /// Extraction exclusions for native jars.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extract: Option<Extract>,
    /// Maven base URL for metadata that has no per-artifact URL (Fabric/Quilt-style entries).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// `logging.client` block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoggingClient {
    /// Argument template, usually with `${path}`.
    pub argument: String,
    /// Log configuration file.
    pub file: DownloadInfo,
    /// Log type, e.g. `log4j2-xml`.
    #[serde(rename = "type")]
    pub kind: String,
}

/// `logging` block.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Logging {
    /// Client log configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<LoggingClient>,
}

/// A full per-version JSON document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionJson {
    /// Opaque version id.
    pub id: VersionId,
    /// Channel.
    #[serde(rename = "type")]
    pub version_type: VersionType,
    /// Last modification time (RFC 3339).
    #[serde(default)]
    pub time: String,
    /// Release time (RFC 3339).
    #[serde(default)]
    pub release_time: String,
    /// Java main class.
    pub main_class: String,
    /// Asset index name (may differ from `assetIndex.id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assets: Option<String>,
    /// Asset index reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_index: Option<AssetIndexRef>,
    /// Client/server downloads.
    #[serde(default)]
    pub downloads: Downloads,
    /// Libraries.
    #[serde(default)]
    pub libraries: Vec<Library>,
    /// Required Java runtime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub java_version: Option<JavaVersion>,
    /// Modern argument tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Arguments>,
    /// Legacy argument string (pre-1.13).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minecraft_arguments: Option<String>,
    /// Logging configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logging: Option<Logging>,
    /// Launcher compliance level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compliance_level: Option<u32>,
    /// Parent version for derived profiles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherits_from: Option<VersionId>,
    /// Client jar override (Forge `versionInfo` uses it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jar: Option<String>,
}

impl VersionJson {
    /// Parse and validate a version body.
    pub fn parse(body: &str) -> Result<Self> {
        let version: Self = parse_json(DOCUMENT, body)?;
        version.validate()?;
        Ok(version)
    }

    /// The client jar, or a schema error explaining why it is missing.
    pub fn download_client(&self) -> Result<&DownloadInfo> {
        match &self.downloads.client {
            Some(client) if !client.is_empty() => Ok(client),
            Some(_) => Err(schema(DOCUMENT, "downloads.client has an empty url")),
            None => Err(schema(DOCUMENT, "downloads.client is missing")),
        }
    }

    /// Required Java major version. Old documents without `javaVersion` mean Java 8.
    pub fn java_major(&self) -> u32 {
        self.java_version
            .as_ref()
            .map_or(8, |java| java.major_version)
    }

    /// Asset index id, preferring the reference over the legacy `assets` name.
    pub fn asset_index_id(&self) -> Option<&str> {
        self.asset_index
            .as_ref()
            .map(|index| index.id.as_str())
            .or(self.assets.as_deref())
    }

    /// Whether this document uses the pre-1.13 `minecraftArguments` string.
    pub fn uses_legacy_arguments(&self) -> bool {
        self.minecraft_arguments.is_some()
    }

    fn validate(&self) -> Result<()> {
        if self.main_class.trim().is_empty() {
            return Err(schema(DOCUMENT, "mainClass is empty"));
        }
        match (&self.arguments, &self.minecraft_arguments) {
            (Some(_), Some(_)) => {
                return Err(schema(
                    DOCUMENT,
                    "both arguments and minecraftArguments are present",
                ));
            }
            (None, None) => {
                return Err(schema(
                    DOCUMENT,
                    "neither arguments nor minecraftArguments is present",
                ));
            }
            _ => {}
        }
        if let Some(index) = &self.asset_index {
            if index.id.trim().is_empty() {
                return Err(schema(DOCUMENT, "assetIndex.id is empty"));
            }
            if index.url.trim().is_empty() {
                return Err(schema(DOCUMENT, "assetIndex.url is empty"));
            }
            parse_url(&index.url)?;
        }
        for (position, library) in self.libraries.iter().enumerate() {
            if library.name.trim().is_empty() {
                return Err(schema(
                    DOCUMENT,
                    format!("libraries[{position}] has an empty name"),
                ));
            }
        }
        Ok(())
    }
}
