//! Forge metadata: maven layout, promotions, installer archive and processors.
//!
//! Forge is not a "download one JSON" loader. The maven repository publishes the installer jar,
//! and the installer carries `install_profile.json` + `version.json` plus a `maven/` tree that is
//! itself a first-class artifact source. This module models all of that as data: it never runs the
//! installer and never writes anything. The install engine takes a [`InstallerArchive`] plus a
//! [`TemplateContext`] and turns it into concrete processor invocations through its own
//! policy-controlled engine.
//!
//! The wire shape is shared across every generation we care about:
//!
//! - legacy (≤1.8.9): `{install, versionInfo}`
//! - `spec:0` (1.12.2 – 1.16.5): profile fields plus `data`, `processors`, `libraries`
//! - `spec:1` (1.20.1+, NeoForge): same fields, `serverJarPath`, no `path`
//!
//! One tolerant [`InstallProfile`] covers all three because the difference is which optional
//! fields exist, not a different document. Unknown fields are kept in the `extra` map instead of
//! being silently dropped, so a future installer version does not lose data on a round trip.
//!
//! `spec` does **not** mean "has processors": 1.12.2 is `spec:0` with an empty processor list, and
//! 1.16.5 is `spec:0` with four processors. Always run [`InstallProfile::processors`] when it is
//! non-empty.
//!
//! # Security
//!
//! Every value in an installer is hostile until validated. Maven coordinates go through
//! `rv-maven-types` component rules; archive entries go through `enclosed_name`, the shared
//! relative-path gate and symlink/duplicate checks; processor arguments are kept as typed
//! templates and resolved against an explicit context, never shell-concatenated.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::io::{Read, Seek};
use std::path::Path;
use std::time::Duration;

use launcher_db::Database;
use launcher_utils::HashAlgorithm;
use quick_xml::events::Event;
use quick_xml::reader::Reader;
use rv_maven_types::{CoordinateField, layout, validate_coordinate_component};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::error::{MetadataError, Result, parse_json, parse_url, schema};
use crate::fetch::{DocumentFetcher, api_base};
use crate::http::HttpConfig;
use crate::mojang::manifest::VersionType;
use crate::mojang::version::{Arguments, Library, LibraryDownloads, Logging};

/// Cache source family for Forge metadata.
pub const SOURCE_NAME: &str = "forge";

/// Default Forge maven repository.
pub const DEFAULT_MAVEN_URL: &str = "https://maven.minecraftforge.net/";

/// Default promotions document.
pub const DEFAULT_PROMOTIONS_URL: &str =
    "https://files.minecraftforge.net/net/minecraftforge/forge/promotions_slim.json";

/// Path of the launch profile inside an installer jar.
pub const VERSION_JSON_ENTRY: &str = "version.json";

/// Path of the installer profile inside an installer jar.
pub const INSTALL_PROFILE_ENTRY: &str = "install_profile.json";

/// Group id of every Forge artifact.
pub const FORGE_GROUP: &str = "net.minecraftforge";

/// Artifact id of every Forge artifact.
pub const FORGE_ARTIFACT: &str = "forge";

/// Relative path of the maven metadata document.
const MAVEN_METADATA_PATH: &str = "net/minecraftforge/forge/maven-metadata.xml";

const DOCUMENT_CONFIG: &str = "forge config";
const DOCUMENT_PROFILE: &str = "forge install profile";
const DOCUMENT_VERSION: &str = "forge version json";
const DOCUMENT_ARCHIVE: &str = "forge installer archive";
const DOCUMENT_COORDINATE: &str = "maven coordinate";
const DOCUMENT_PROMOTIONS: &str = "forge promotions";
const DOCUMENT_MAVEN_METADATA: &str = "maven metadata";
const DOCUMENT_TEMPLATE: &str = "processor template";
const DOCUMENT_DATA: &str = "installer data mapping";

/// Default freshness for promotions and maven metadata.
const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(3600);

/// A Maven artifact coordinate with the layout rules the installer metadata expects.
///
/// `group:artifact:version[:classifier][@extension]` — exactly the forms Forge uses for processor
/// jars, classpaths, data mappings and library names. The raw version is preserved: normalizing it
/// would change the repository path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MavenArtifact {
    /// Maven group id.
    pub group: String,
    /// Maven artifact id.
    pub artifact: String,
    /// Version exactly as published.
    pub version: String,
    /// Optional classifier (`installer`, `universal`, `client`, ...).
    pub classifier: Option<String>,
    /// File extension, defaulting to `jar`.
    pub extension: String,
}

impl MavenArtifact {
    /// Build a coordinate from validated parts.
    pub fn new(
        group: impl Into<String>,
        artifact: impl Into<String>,
        version: impl Into<String>,
    ) -> Result<Self> {
        let artifact = Self {
            group: group.into(),
            artifact: artifact.into(),
            version: version.into(),
            classifier: None,
            extension: "jar".to_owned(),
        };
        artifact.validate()?;
        Ok(artifact)
    }

    /// Parse `group:artifact:version[:classifier][@extension]`.
    pub fn parse(value: &str) -> Result<Self> {
        let value = value.trim();
        if value.is_empty() {
            return Err(schema(DOCUMENT_COORDINATE, "coordinate is empty"));
        }
        let (coordinate, extension) = match value.split_once('@') {
            Some((coordinate, extension)) => (coordinate, extension),
            None => (value, "jar"),
        };
        let mut parts = coordinate.split(':');
        let group = parts.next().unwrap_or_default();
        let artifact = parts.next().unwrap_or_default();
        let version = parts.next().unwrap_or_default();
        let classifier = parts.next();
        if parts.next().is_some() {
            return Err(schema(
                DOCUMENT_COORDINATE,
                format!("`{value}` has more than four coordinate parts"),
            ));
        }
        let parsed = Self {
            group: group.to_owned(),
            artifact: artifact.to_owned(),
            version: version.to_owned(),
            classifier: classifier.map(str::to_owned),
            extension: extension.to_owned(),
        };
        parsed.validate()?;
        Ok(parsed)
    }

    /// Repository-relative path, e.g. `net/minecraftforge/forge/1.20.1-47.4.10/forge-....jar`.
    pub fn path(&self) -> String {
        layout::artifact_path_from_parts(
            &self.group,
            &self.artifact,
            &self.version,
            &self.version,
            &self.extension,
            self.classifier.as_deref(),
        )
    }

    /// Absolute URL under a repository base.
    pub fn url(&self, base: &Url) -> Result<Url> {
        join_maven(base, &self.path())
    }

    /// URL of a digest sidecar (`.sha1`, `.sha256`, ...).
    pub fn sidecar_url(&self, base: &Url, algorithm: HashAlgorithm) -> Result<Url> {
        join_maven(base, &format!("{}.{}", self.path(), algorithm.as_str()))
    }

    /// Same coordinate with a classifier and extension, used for `-installer.jar` / `-universal.jar`.
    pub fn with_classifier(&self, classifier: &str, extension: &str) -> Self {
        Self {
            classifier: Some(classifier.to_owned()),
            extension: extension.to_owned(),
            ..self.clone()
        }
    }

    fn validate(&self) -> Result<()> {
        for (field, value) in [
            (CoordinateField::Group, self.group.as_str()),
            (CoordinateField::Artifact, self.artifact.as_str()),
            (CoordinateField::Version, self.version.as_str()),
            (CoordinateField::Extension, self.extension.as_str()),
        ] {
            validate_coordinate_component(field, value)
                .map_err(|error| schema(DOCUMENT_COORDINATE, error.to_string()))?;
        }
        if let Some(classifier) = &self.classifier {
            validate_coordinate_component(CoordinateField::Classifier, classifier)
                .map_err(|error| schema(DOCUMENT_COORDINATE, error.to_string()))?;
        }
        Ok(())
    }
}

/// Which side an installer is being prepared for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProcessorSide {
    /// Client installation.
    #[default]
    Client,
    /// Dedicated server installation.
    Server,
}

impl ProcessorSide {
    /// Wire spelling (`client` / `server`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Client => "client",
            Self::Server => "server",
        }
    }
}

impl fmt::Display for ProcessorSide {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One `data` entry: the value for each side.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct DataEntry {
    /// Client-side value.
    pub client: String,
    /// Server-side value.
    pub server: String,
    /// Fields we do not model yet.
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl DataEntry {
    /// Value for the requested side.
    pub fn value(&self, side: ProcessorSide) -> &str {
        match side {
            ProcessorSide::Client => &self.client,
            ProcessorSide::Server => &self.server,
        }
    }
}

/// A `data` value after classifying its three legal forms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DataValue {
    /// `[group:artifact:version[:classifier][@ext]]` — a jar inside the libraries tree.
    Library(MavenArtifact),
    /// `/data/client.lzma` — a file inside the installer, extracted to a temp directory first.
    InstallerPath(String),
    /// `'literal'` — a quoted constant such as a SHA-1 or an MCP version.
    Literal(String),
}

impl DataValue {
    /// Classify and validate one raw `data` value.
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(schema(DOCUMENT_DATA, "data value is empty"));
        }
        if let Some(inner) = trimmed
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            return Ok(Self::Library(MavenArtifact::parse(inner)?));
        }
        if let Some(inner) = trimmed
            .strip_prefix('\'')
            .and_then(|rest| rest.strip_suffix('\''))
            .or_else(|| {
                trimmed
                    .strip_prefix('"')
                    .and_then(|rest| rest.strip_suffix('"'))
            })
        {
            if inner.is_empty() {
                return Err(schema(DOCUMENT_DATA, "quoted literal is empty"));
            }
            return Ok(Self::Literal(inner.to_owned()));
        }
        if let Some(path) = trimmed.strip_prefix('/') {
            validate_archive_path(path)?;
            return Ok(Self::InstallerPath(path.to_owned()));
        }
        if trimmed.starts_with('[') || trimmed.ends_with(']') {
            return Err(schema(
                DOCUMENT_DATA,
                format!("malformed library value `{raw}`"),
            ));
        }
        // unquoted constants show up in old installers; keep them as literals
        if trimmed.chars().any(char::is_control) {
            return Err(schema(
                DOCUMENT_DATA,
                format!("literal `{raw}` contains control characters"),
            ));
        }
        Ok(Self::Literal(trimmed.to_owned()))
    }

    /// Render this value as a path/argument using the install context.
    fn render(&self, context: &TemplateContext) -> String {
        match self {
            Self::Library(coordinate) => join_fs(&context.library_dir, &coordinate.path()),
            Self::InstallerPath(path) => join_fs(&context.installer_data_dir, path),
            Self::Literal(value) => value.clone(),
        }
    }
}

/// One placeholder inside a processor argument, output or `serverJarPath`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessorVariable {
    /// `{SIDE}`.
    Side,
    /// `{MINECRAFT_JAR}`.
    MinecraftJar,
    /// `{MINECRAFT_VERSION}`.
    MinecraftVersion,
    /// `{ROOT}` — the install root.
    Root,
    /// `{INSTALLER}` — the installer jar itself.
    Installer,
    /// `{LIBRARY_DIR}`.
    LibraryDir,
    /// A `data` key, e.g. `{MAPPINGS}` or `{MC_SLIM_SHA}`.
    Data(String),
    /// `{LIBRARY:group:artifact:version[:classifier][@ext]}` — a jar path under the libraries tree.
    Library(MavenArtifact),
}

impl fmt::Display for ProcessorVariable {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Side => formatter.write_str("{SIDE}"),
            Self::MinecraftJar => formatter.write_str("{MINECRAFT_JAR}"),
            Self::MinecraftVersion => formatter.write_str("{MINECRAFT_VERSION}"),
            Self::Root => formatter.write_str("{ROOT}"),
            Self::Installer => formatter.write_str("{INSTALLER}"),
            Self::LibraryDir => formatter.write_str("{LIBRARY_DIR}"),
            Self::Data(name) => write!(formatter, "{{{name}}}"),
            Self::Library(coordinate) => write!(formatter, "{{LIBRARY:{}}}", coordinate.path()),
        }
    }
}

impl ProcessorVariable {
    /// Classify `{NAME}` without resolving it.
    pub fn parse(name: &str) -> Result<Self> {
        if name.is_empty() {
            return Err(schema(DOCUMENT_TEMPLATE, "empty variable"));
        }
        if let Some(coordinate) = name.strip_prefix("LIBRARY:") {
            return Ok(Self::Library(MavenArtifact::parse(coordinate)?));
        }
        Ok(match name {
            "SIDE" => Self::Side,
            "MINECRAFT_JAR" => Self::MinecraftJar,
            "MINECRAFT_VERSION" => Self::MinecraftVersion,
            "ROOT" => Self::Root,
            "INSTALLER" => Self::Installer,
            "LIBRARY_DIR" => Self::LibraryDir,
            other => {
                if other
                    .chars()
                    .any(|ch| !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-')))
                {
                    return Err(schema(
                        DOCUMENT_TEMPLATE,
                        format!("variable name `{other}` is not a plain data key"),
                    ));
                }
                Self::Data(other.to_owned())
            }
        })
    }

    fn render(&self, context: &TemplateContext) -> Result<String> {
        Ok(match self {
            Self::Side => context.side.as_str().to_owned(),
            Self::MinecraftJar => context.minecraft_jar.clone(),
            Self::MinecraftVersion => context.minecraft_version.clone(),
            Self::Root => context.root.clone(),
            Self::Installer => context.installer.clone(),
            Self::LibraryDir => context.library_dir.clone(),
            Self::Library(coordinate) => join_fs(&context.library_dir, &coordinate.path()),
            Self::Data(name) => {
                let value = context.data.get(name).ok_or_else(|| {
                    schema(
                        DOCUMENT_TEMPLATE,
                        format!("processor uses undefined data key `{name}`"),
                    )
                })?;
                value.render(context)
            }
        })
    }
}

/// One piece of a processor template: literal text or a variable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplatePart {
    /// Text emitted verbatim.
    Text(String),
    /// A variable resolved against a [`TemplateContext`].
    Variable(ProcessorVariable),
}

/// A processor argument / output path / hash with `{NAME}` placeholders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Template {
    parts: Vec<TemplatePart>,
}

impl Template {
    /// Parse a template. Stray braces and unterminated variables are schema errors.
    ///
    /// A whole-token `[group:artifact:version...]` is Forge's inline library reference and is
    /// classified as [`ProcessorVariable::Library`]; `{LIBRARY:...}` is the explicit equivalent.
    pub fn parse(value: &str) -> Result<Self> {
        let trimmed = value.trim();
        if let Some(inner) = trimmed
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
            && let Ok(coordinate) = MavenArtifact::parse(inner)
        {
            return Ok(Self {
                parts: vec![TemplatePart::Variable(ProcessorVariable::Library(
                    coordinate,
                ))],
            });
        }
        let mut parts = Vec::new();
        let mut rest = value;
        while let Some(start) = rest.find('{') {
            if start > 0 {
                parts.push(TemplatePart::Text(rest[..start].to_owned()));
            }
            let after = &rest[start + 1..];
            let end = after.find('}').ok_or_else(|| {
                schema(
                    DOCUMENT_TEMPLATE,
                    format!("unterminated variable in `{value}`"),
                )
            })?;
            let name = &after[..end];
            if name.contains('{') {
                return Err(schema(
                    DOCUMENT_TEMPLATE,
                    format!("nested variable in `{value}`"),
                ));
            }
            parts.push(TemplatePart::Variable(ProcessorVariable::parse(name)?));
            rest = &after[end + 1..];
        }
        if rest.contains('}') {
            return Err(schema(
                DOCUMENT_TEMPLATE,
                format!("stray closing brace in `{value}`"),
            ));
        }
        if !rest.is_empty() {
            parts.push(TemplatePart::Text(rest.to_owned()));
        }
        if parts.is_empty() {
            return Err(schema(DOCUMENT_TEMPLATE, "template is empty"));
        }
        Ok(Self { parts })
    }

    /// Render against a context, failing on an undefined data key.
    pub fn render(&self, context: &TemplateContext) -> Result<String> {
        let mut rendered = String::new();
        for part in &self.parts {
            match part {
                TemplatePart::Text(text) => rendered.push_str(text),
                TemplatePart::Variable(variable) => rendered.push_str(&variable.render(context)?),
            }
        }
        Ok(rendered)
    }

    /// Every variable referenced by this template, in order.
    pub fn variables(&self) -> impl Iterator<Item = &ProcessorVariable> {
        self.parts.iter().filter_map(|part| match part {
            TemplatePart::Text(_) => None,
            TemplatePart::Variable(variable) => Some(variable),
        })
    }
}

/// Everything the install engine knows when it renders processor templates.
///
/// Paths are caller-supplied strings, not `PathBuf`s, because metadata must stay
/// filesystem-agnostic and testable. The install engine owns staging and the actual writes.
#[derive(Debug, Clone, Default)]
pub struct TemplateContext {
    /// Client or server.
    pub side: ProcessorSide,
    /// Install root (the game directory / server root).
    pub root: String,
    /// Path to the installer jar.
    pub installer: String,
    /// Path to the downloaded Minecraft jar.
    pub minecraft_jar: String,
    /// Minecraft version id.
    pub minecraft_version: String,
    /// Directory that holds the `libraries/` tree.
    pub library_dir: String,
    /// Directory where installer `data/` files were extracted.
    pub installer_data_dir: String,
    /// Installer data values for the current side.
    pub data: BTreeMap<String, DataValue>,
}

/// One `libraries[]` entry of an install profile.
///
/// Modern entries carry a piston-style `downloads.artifact`; some old / NeoForge entries carry
/// only a Maven base `url`. An empty artifact `url` is legal: 1.12.2's forge jar exists only in
/// the installer's embedded `maven/` tree.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct InstallProfileLibrary {
    /// Maven coordinate.
    pub name: String,
    /// Artifact download/classifier block.
    #[serde(default)]
    pub downloads: LibraryDownloads,
    /// Optional Maven base URL for name+url entries.
    #[serde(default)]
    pub url: Option<String>,
    /// Legacy client requirement flag.
    #[serde(default)]
    pub clientreq: Option<bool>,
    /// Legacy server requirement flag.
    #[serde(default)]
    pub serverreq: Option<bool>,
    /// Fields we do not model yet.
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// One installer processor definition.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct Processor {
    /// Sides this processor applies to; empty means both.
    #[serde(default)]
    pub sides: Vec<ProcessorSide>,
    /// Main processor jar coordinate.
    #[serde(default)]
    pub jar: String,
    /// Extra classpath coordinates.
    #[serde(default)]
    pub classpath: Vec<String>,
    /// Arguments with `{NAME}` placeholders.
    #[serde(default)]
    pub args: Vec<String>,
    /// Output path template -> SHA-1 template.
    #[serde(default)]
    pub outputs: BTreeMap<String, String>,
    /// Processor-local data overrides (rare, but part of the format).
    #[serde(default)]
    pub data: BTreeMap<String, String>,
    /// Fields we do not model yet.
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// A processor with coordinates parsed and templates classified.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessorSpec {
    /// Position in the installer's processor array, stable for logs/state.
    pub index: usize,
    /// Main class/jar.
    pub jar: MavenArtifact,
    /// Classpath entries, in document order.
    pub classpath: Vec<MavenArtifact>,
    /// Arguments as typed templates.
    pub args: Vec<Template>,
    /// Declared outputs: path template plus expected SHA-1 template.
    pub outputs: Vec<ProcessorOutput>,
    /// Sides this processor applies to; empty means both.
    pub sides: Vec<ProcessorSide>,
    /// Processor-local raw data values.
    pub data: BTreeMap<String, String>,
}

/// One declared processor output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessorOutput {
    /// Output path template (usually a data key like `{MC_SLIM}`).
    pub path: Template,
    /// Expected SHA-1 template (usually `{MC_SLIM_SHA}`).
    pub sha1: Template,
}

/// A processor ready for the install engine: concrete paths, args and outputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedProcessor {
    /// Source index in the installer.
    pub index: usize,
    /// Absolute path to the processor jar.
    pub jar: String,
    /// Absolute classpath entries.
    pub classpath: Vec<String>,
    /// Concrete arguments.
    pub args: Vec<String>,
    /// Concrete outputs and their expected SHA-1.
    pub outputs: Vec<ResolvedOutput>,
    /// Sides this processor applies to; empty means both.
    pub sides: Vec<ProcessorSide>,
}

/// One resolved processor output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedOutput {
    /// Absolute output path.
    pub path: String,
    /// Expected SHA-1, lowercase hex.
    pub sha1: String,
}

impl ProcessorSpec {
    /// Render this processor against the install context.
    ///
    /// Processor-local `data` is parsed and layered over the context's data, then every
    /// argument/output template is resolved. Nothing is executed.
    pub fn resolve(&self, context: &TemplateContext) -> Result<ResolvedProcessor> {
        let mut effective = context.clone();
        for (key, raw) in &self.data {
            effective.data.insert(key.clone(), DataValue::parse(raw)?);
        }
        let jar = join_fs(&effective.library_dir, &self.jar.path());
        let classpath = self
            .classpath
            .iter()
            .map(|artifact| join_fs(&effective.library_dir, &artifact.path()))
            .collect();
        let args = self
            .args
            .iter()
            .map(|arg| arg.render(&effective))
            .collect::<Result<Vec<_>>>()?;
        let outputs = self
            .outputs
            .iter()
            .map(|output| {
                let path = output.path.render(&effective)?;
                let sha1 = output.sha1.render(&effective)?;
                validate_digest(
                    DOCUMENT_TEMPLATE,
                    "processor output",
                    HashAlgorithm::Sha1,
                    &sha1,
                )?;
                Ok(ResolvedOutput { path, sha1 })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(ResolvedProcessor {
            index: self.index,
            jar,
            classpath,
            args,
            outputs,
            sides: self.sides.clone(),
        })
    }
}

/// The legacy `install` block (≤1.8.9).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyInstall {
    /// Profile name shown by the old installer.
    #[serde(default)]
    pub profile_name: String,
    /// Version id the profile targets.
    #[serde(default)]
    pub target: String,
    /// Version-folder coordinate.
    #[serde(default)]
    pub path: String,
    /// Display version.
    #[serde(default)]
    pub version: String,
    /// Universal jar inside the installer.
    #[serde(default)]
    pub file_path: String,
    /// Welcome text.
    #[serde(default)]
    pub welcome: Option<String>,
    /// Minecraft version.
    #[serde(default)]
    pub minecraft: String,
    /// Mirror list URL.
    #[serde(default)]
    pub mirror_list: Option<String>,
    /// Logo path inside the installer.
    #[serde(default)]
    pub logo: Option<String>,
    /// Fields we do not model yet.
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// Which installer-generation shape a profile has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallProfileKind {
    /// `{install, versionInfo}` (≤1.8.9).
    Legacy,
    /// Modern `spec:0` (1.12.2 – 1.16.5).
    Spec0,
    /// Modern `spec:1` (1.20.1+, NeoForge).
    Spec1,
}

/// An `install_profile.json` document.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallProfile {
    /// Format marker (`0` or `1`); absent in legacy profiles.
    #[serde(default)]
    pub spec: Option<u32>,
    /// Profile name (`forge`, `NeoForge`).
    #[serde(default)]
    pub profile: Option<String>,
    /// Version-folder name (`1.20.1-forge-47.4.10`).
    #[serde(default)]
    pub version: Option<String>,
    /// Version-folder coordinate (`net.minecraftforge:forge:...`); empty on spec 1.
    #[serde(default)]
    pub path: Option<String>,
    /// Minecraft version.
    #[serde(default)]
    pub minecraft: Option<String>,
    /// Installer-relative path of the launch profile (`/version.json`).
    #[serde(default)]
    pub json: Option<String>,
    /// Server jar path template (`spec:1`).
    #[serde(default)]
    pub server_jar_path: Option<String>,
    /// Data mappings, keyed by variable name.
    #[serde(default)]
    pub data: BTreeMap<String, DataEntry>,
    /// Processors, in execution order.
    #[serde(default)]
    pub processors: Vec<Processor>,
    /// Installer libraries.
    #[serde(default)]
    pub libraries: Vec<InstallProfileLibrary>,
    /// Legacy install block.
    #[serde(default)]
    pub install: Option<LegacyInstall>,
    /// Legacy embedded version JSON.
    #[serde(default)]
    pub version_info: Option<InstallerVersionJson>,
    /// Fields we do not model yet.
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl InstallProfile {
    /// Parse and validate an install profile body.
    pub fn parse(body: &str) -> Result<Self> {
        let profile: Self = parse_json(DOCUMENT_PROFILE, body)?;
        profile.validate()?;
        Ok(profile)
    }

    /// Which generation produced this document.
    pub fn kind(&self) -> InstallProfileKind {
        match self.spec {
            Some(1) => InstallProfileKind::Spec1,
            Some(_) => InstallProfileKind::Spec0,
            None => InstallProfileKind::Legacy,
        }
    }

    /// Minecraft version the installer targets.
    pub fn minecraft_version(&self) -> Option<&str> {
        self.minecraft.as_deref().or_else(|| {
            self.install
                .as_ref()
                .map(|install| install.minecraft.as_str())
        })
    }

    /// Data values for one side, classified and validated.
    pub fn data_for(&self, side: ProcessorSide) -> Result<BTreeMap<String, DataValue>> {
        let mut values = BTreeMap::new();
        for (key, entry) in &self.data {
            values.insert(key.clone(), DataValue::parse(entry.value(side))?);
        }
        Ok(values)
    }

    /// Processor specs that apply to one side, with coordinates and templates parsed.
    pub fn processor_specs(&self, side: ProcessorSide) -> Result<Vec<ProcessorSpec>> {
        let mut specs = Vec::new();
        for (index, processor) in self.processors.iter().enumerate() {
            if !processor.sides.is_empty() && !processor.sides.contains(&side) {
                continue;
            }
            let jar = MavenArtifact::parse(&processor.jar)?;
            let classpath = processor
                .classpath
                .iter()
                .map(|entry| MavenArtifact::parse(entry))
                .collect::<Result<Vec<_>>>()?;
            let args = processor
                .args
                .iter()
                .map(|arg| Template::parse(arg))
                .collect::<Result<Vec<_>>>()?;
            let outputs = processor
                .outputs
                .iter()
                .map(|(path, sha1)| {
                    Ok(ProcessorOutput {
                        path: Template::parse(path)?,
                        sha1: Template::parse(sha1)?,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            specs.push(ProcessorSpec {
                index,
                jar,
                classpath,
                args,
                outputs,
                sides: processor.sides.clone(),
                data: processor.data.clone(),
            });
        }
        Ok(specs)
    }

    /// The `serverJarPath` template, when the profile has one.
    pub fn server_jar_template(&self) -> Result<Option<Template>> {
        self.server_jar_path
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .map(Template::parse)
            .transpose()
    }

    fn validate(&self) -> Result<()> {
        match self.kind() {
            InstallProfileKind::Legacy => self.validate_legacy(),
            InstallProfileKind::Spec0 | InstallProfileKind::Spec1 => self.validate_modern(),
        }?;
        for (key, entry) in &self.data {
            if key.trim().is_empty() {
                return Err(schema(DOCUMENT_PROFILE, "data has an empty key"));
            }
            DataValue::parse(&entry.client)?;
            DataValue::parse(&entry.server)?;
        }
        for (index, processor) in self.processors.iter().enumerate() {
            validate_processor(index, processor)?;
        }
        for (index, library) in self.libraries.iter().enumerate() {
            validate_profile_library(index, library)?;
        }
        Ok(())
    }

    fn validate_legacy(&self) -> Result<()> {
        if self.spec.is_some() {
            return Err(schema(
                DOCUMENT_PROFILE,
                "legacy install block cannot also carry a spec marker",
            ));
        }
        let Some(install) = &self.install else {
            return Err(schema(DOCUMENT_PROFILE, "missing install block"));
        };
        if self.version_info.is_none() {
            return Err(schema(DOCUMENT_PROFILE, "missing versionInfo block"));
        }
        for (field, value) in [
            ("install.profileName", install.profile_name.as_str()),
            ("install.target", install.target.as_str()),
            ("install.minecraft", install.minecraft.as_str()),
            ("install.filePath", install.file_path.as_str()),
        ] {
            if value.trim().is_empty() {
                return Err(schema(DOCUMENT_PROFILE, format!("{field} is empty")));
            }
        }
        if self.version_info.as_ref().is_some_and(|version| {
            version.inherits_from.as_deref() != Some(install.minecraft.as_str())
        }) {
            return Err(schema(
                DOCUMENT_PROFILE,
                "legacy versionInfo inheritsFrom does not match install.minecraft",
            ));
        }
        if self
            .version_info
            .as_ref()
            .is_some_and(|version| version.id != install.target)
        {
            return Err(schema(
                DOCUMENT_PROFILE,
                "legacy versionInfo id does not match install.target",
            ));
        }
        Ok(())
    }

    fn validate_modern(&self) -> Result<()> {
        let spec = self.spec.unwrap_or_default();
        if !matches!(spec, 0 | 1) {
            return Err(schema(
                DOCUMENT_PROFILE,
                format!("unsupported install profile spec {spec}"),
            ));
        }
        if self.install.is_some() || self.version_info.is_some() {
            return Err(schema(
                DOCUMENT_PROFILE,
                "modern profile cannot also carry legacy install/versionInfo blocks",
            ));
        }
        if self
            .minecraft
            .as_deref()
            .unwrap_or_default()
            .trim()
            .is_empty()
        {
            return Err(schema(DOCUMENT_PROFILE, "minecraft is empty"));
        }
        if self
            .profile
            .as_deref()
            .unwrap_or_default()
            .trim()
            .is_empty()
        {
            return Err(schema(DOCUMENT_PROFILE, "profile is empty"));
        }
        if self
            .version
            .as_deref()
            .unwrap_or_default()
            .trim()
            .is_empty()
        {
            return Err(schema(DOCUMENT_PROFILE, "version is empty"));
        }
        let json = self.json.as_deref().unwrap_or_default();
        let json_path = json.strip_prefix('/').ok_or_else(|| {
            schema(
                DOCUMENT_PROFILE,
                format!("json path `{json}` is not installer-relative"),
            )
        })?;
        validate_archive_path(json_path)?;
        if let Some(path) = self.path.as_deref().filter(|path| !path.trim().is_empty()) {
            MavenArtifact::parse(path)?;
        }
        if spec == 1 {
            let server = self.server_jar_path.as_deref().unwrap_or_default();
            if server.trim().is_empty() {
                return Err(schema(
                    DOCUMENT_PROFILE,
                    "spec 1 profile is missing serverJarPath",
                ));
            }
            Template::parse(server)?;
        }
        Ok(())
    }
}

/// A `version.json` launch profile carried by an installer.
///
/// This is deliberately separate from [`crate::mojang::version::VersionJson`]: the installer
/// profile has no downloads/assets block and some eras omit `type`/`time`, so reusing the strict
/// Mojang model would reject valid Forge files.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallerVersionJson {
    /// Version id (also the version-folder name).
    #[serde(default)]
    pub id: String,
    /// Vanilla parent version.
    #[serde(default)]
    pub inherits_from: Option<String>,
    /// Launch main class.
    #[serde(default)]
    pub main_class: String,
    /// Modern argument tree.
    #[serde(default)]
    pub arguments: Option<Arguments>,
    /// Legacy argument string.
    #[serde(default)]
    pub minecraft_arguments: Option<String>,
    /// Launch libraries.
    #[serde(default)]
    pub libraries: Vec<Library>,
    /// Vanilla client jar id override.
    #[serde(default)]
    pub jar: Option<String>,
    /// Asset-index name.
    #[serde(default)]
    pub assets: Option<String>,
    /// Logging configuration.
    #[serde(default)]
    pub logging: Option<Logging>,
    /// Channel as sent (`release`).
    #[serde(rename = "type", default)]
    pub version_type: Option<VersionType>,
    /// Generation time as sent.
    #[serde(default)]
    pub time: String,
    /// Release time as sent.
    #[serde(default)]
    pub release_time: String,
    /// Fields we do not model yet.
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl InstallerVersionJson {
    /// Parse and validate an installer `version.json`.
    pub fn parse(body: &str) -> Result<Self> {
        let version: Self = parse_json(DOCUMENT_VERSION, body)?;
        version.validate()?;
        Ok(version)
    }

    /// Vanilla parent version, required by every installer profile we support.
    pub fn parent(&self) -> Result<&str> {
        self.inherits_from
            .as_deref()
            .ok_or_else(|| schema(DOCUMENT_VERSION, "version.json is missing inheritsFrom"))
    }

    fn validate(&self) -> Result<()> {
        if self.id.trim().is_empty() {
            return Err(schema(DOCUMENT_VERSION, "id is empty"));
        }
        if self.main_class.trim().is_empty() {
            return Err(schema(DOCUMENT_VERSION, "mainClass is empty"));
        }
        if self
            .inherits_from
            .as_deref()
            .unwrap_or_default()
            .trim()
            .is_empty()
        {
            return Err(schema(DOCUMENT_VERSION, "inheritsFrom is empty"));
        }
        match (&self.arguments, &self.minecraft_arguments) {
            (Some(_), Some(_)) => {
                return Err(schema(
                    DOCUMENT_VERSION,
                    "both arguments and minecraftArguments are present",
                ));
            }
            (None, None) => {
                return Err(schema(
                    DOCUMENT_VERSION,
                    "neither arguments nor minecraftArguments is present",
                ));
            }
            _ => {}
        }
        for (index, library) in self.libraries.iter().enumerate() {
            if library.name.trim().is_empty() {
                return Err(schema(
                    DOCUMENT_VERSION,
                    format!("libraries[{index}] has an empty name"),
                ));
            }
            MavenArtifact::parse(&library.name)?;
        }
        Ok(())
    }
}

/// Safety ceilings for installer archive inspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstallerLimits {
    /// Maximum entries in the zip central directory.
    pub max_entries: usize,
    /// Maximum uncompressed size of a single entry.
    pub max_entry_uncompressed: u64,
    /// Maximum uncompressed size of all entries together.
    pub max_total_uncompressed: u64,
    /// Maximum size of `install_profile.json`.
    pub max_install_profile_bytes: usize,
    /// Maximum size of `version.json`.
    pub max_version_json_bytes: usize,
}

impl Default for InstallerLimits {
    fn default() -> Self {
        Self {
            max_entries: 8192,
            max_entry_uncompressed: 64 * 1024 * 1024,
            max_total_uncompressed: 512 * 1024 * 1024,
            max_install_profile_bytes: 16 * 1024 * 1024,
            max_version_json_bytes: 16 * 1024 * 1024,
        }
    }
}

/// A validated view over an installer jar's metadata.
///
/// Opening the archive checks every central-directory entry for traversal, symlinks,
/// encryption, duplicate/case-colliding names and size ceilings. It never extracts entries and
/// never exposes arbitrary read access: only the two metadata documents are returned.
#[derive(Debug, Clone)]
pub struct InstallerArchive {
    profile: InstallProfile,
    version: InstallerVersionJson,
    entry_count: usize,
    total_uncompressed: u64,
}

impl InstallerArchive {
    /// Inspect an in-memory installer jar.
    pub fn open(bytes: &[u8]) -> Result<Self> {
        Self::from_reader(std::io::Cursor::new(bytes))
    }

    /// Inspect a seekable installer jar with the default limits.
    pub fn from_reader<R: Read + Seek>(reader: R) -> Result<Self> {
        Self::from_reader_with_limits(reader, InstallerLimits::default())
    }

    /// Inspect a seekable installer jar with explicit limits.
    pub fn from_reader_with_limits<R: Read + Seek>(
        reader: R,
        limits: InstallerLimits,
    ) -> Result<Self> {
        let mut archive = zip::ZipArchive::new(reader).map_err(|source| MetadataError::Zip {
            document: DOCUMENT_ARCHIVE,
            source,
        })?;
        if archive.len() > limits.max_entries {
            return Err(archive_error(format!(
                "archive has {} entries, over the {} limit",
                archive.len(),
                limits.max_entries
            )));
        }

        let mut names = HashSet::new();
        let mut total_uncompressed = 0u64;
        for index in 0..archive.len() {
            let entry = archive
                .by_index_raw(index)
                .map_err(|source| MetadataError::Zip {
                    document: DOCUMENT_ARCHIVE,
                    source,
                })?;
            let name = entry
                .name()
                .map_err(|source| MetadataError::Zip {
                    document: DOCUMENT_ARCHIVE,
                    source,
                })?
                .into_owned();
            if entry.is_symlink() {
                return Err(archive_error(format!("entry `{name}` is a symlink")));
            }
            if entry.encrypted() {
                return Err(archive_error(format!("entry `{name}` is encrypted")));
            }
            entry
                .enclosed_name()
                .ok_or_else(|| archive_error(format!("entry `{name}` escapes the archive root")))?;
            // validate the raw zip name: `PathBuf::to_string_lossy` would render the
            // separators as `\` on Windows and reject every valid `maven/...` entry
            validate_archive_path(&name)?;
            if entry.size() > limits.max_entry_uncompressed {
                return Err(archive_error(format!(
                    "entry `{name}` is {} bytes, over the {} byte limit",
                    entry.size(),
                    limits.max_entry_uncompressed
                )));
            }
            total_uncompressed = total_uncompressed.saturating_add(entry.size());
            if total_uncompressed > limits.max_total_uncompressed {
                return Err(archive_error(format!(
                    "archive expands past the {} byte limit",
                    limits.max_total_uncompressed
                )));
            }
            // Windows would merge `A.jar` and `a.jar`; reject the ambiguity up front
            if !names.insert(name.to_ascii_lowercase()) {
                return Err(archive_error(format!(
                    "duplicate or case-colliding entry `{name}`"
                )));
            }
        }

        let profile_body = read_entry(
            &mut archive,
            INSTALL_PROFILE_ENTRY,
            limits.max_install_profile_bytes,
        )?;
        let profile = InstallProfile::parse(&profile_body)?;
        // legacy installers (<=1.8.9) embed the launch profile in versionInfo and have no
        // separate version.json; modern ones always carry the file
        let version = match read_entry_optional(
            &mut archive,
            VERSION_JSON_ENTRY,
            limits.max_version_json_bytes,
        )? {
            Some(body) => InstallerVersionJson::parse(&body)?,
            None => profile.version_info.clone().ok_or_else(|| {
                archive_error(format!(
                    "installer is missing `{VERSION_JSON_ENTRY}` and has no versionInfo"
                ))
            })?,
        };
        check_profile_version(&profile, &version)?;
        Ok(Self {
            profile,
            version,
            entry_count: archive.len(),
            total_uncompressed,
        })
    }

    /// Parsed `install_profile.json`.
    pub fn install_profile(&self) -> &InstallProfile {
        &self.profile
    }

    /// Parsed `version.json`.
    pub fn version_json(&self) -> &InstallerVersionJson {
        &self.version
    }

    /// Number of entries in the archive.
    pub const fn entry_count(&self) -> usize {
        self.entry_count
    }

    /// Sum of the declared uncompressed entry sizes.
    pub const fn total_uncompressed(&self) -> u64 {
        self.total_uncompressed
    }
}

/// A maven descriptor for one Forge/NeoForge installer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallerArtifact {
    /// Minecraft version.
    pub game: String,
    /// Loader version (without the game prefix).
    pub loader: String,
    /// Full maven version (`1.20.1-47.4.10` for Forge, `21.1.268` for NeoForge).
    pub maven_version: String,
    /// Main artifact coordinate (`group:artifact:version`).
    pub coordinate: MavenArtifact,
    /// Installer jar coordinate.
    pub installer: MavenArtifact,
    /// Universal jar coordinate.
    pub universal: MavenArtifact,
    /// Installer jar URL.
    pub installer_url: Url,
    /// Universal jar URL.
    pub universal_url: Url,
    /// SHA-1 from the maven `.sha1` sidecar.
    pub installer_sha1: String,
    /// Installer-relative path of the launch profile.
    pub version_json_entry: &'static str,
}

impl InstallerArtifact {
    /// Verify the downloaded installer against the sidecar SHA-1 and inspect its metadata.
    ///
    /// The caller (download/install) owns the bytes; this only hashes and parses them. A mismatch
    /// is an [`MetadataError::Archive`] before any document is parsed.
    pub fn verify_and_open(&self, bytes: &[u8]) -> Result<InstallerArchive> {
        let actual = launcher_utils::hash_reader(HashAlgorithm::Sha1, bytes)
            .map_err(|error| archive_error(format!("failed to hash installer: {error}")))?;
        if !actual.eq_ignore_ascii_case(&self.installer_sha1) {
            return Err(archive_error(format!(
                "installer sha1 `{actual}` does not match expected `{}`",
                self.installer_sha1
            )));
        }
        InstallerArchive::open(bytes)
    }
}

/// Forge release channels published in `promotions_slim.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PromotionChannel {
    /// The channel the UI should default to.
    Recommended,
    /// The newest build.
    Latest,
}

impl PromotionChannel {
    /// Wire spelling (`recommended` / `latest`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Recommended => "recommended",
            Self::Latest => "latest",
        }
    }
}

/// `promotions_slim.json` — `{mc}-{channel}` -> loader version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Promotions {
    promos: BTreeMap<String, String>,
}

impl Promotions {
    /// Parse and validate the promotions document.
    pub fn parse(body: &str) -> Result<Self> {
        let wire: WirePromotions = parse_json(DOCUMENT_PROMOTIONS, body)?;
        for (key, value) in &wire.promos {
            if key.trim().is_empty() || value.trim().is_empty() {
                return Err(schema(
                    DOCUMENT_PROMOTIONS,
                    "promotion has an empty key or value",
                ));
            }
            if value.contains('/') || value.contains('\\') || value.chars().any(char::is_control) {
                return Err(schema(
                    DOCUMENT_PROMOTIONS,
                    format!("promotion value `{value}` is not a version"),
                ));
            }
        }
        if wire.promos.is_empty() {
            return Err(schema(
                DOCUMENT_PROMOTIONS,
                "promotions document has no promos",
            ));
        }
        Ok(Self {
            promos: wire.promos,
        })
    }

    /// Loader version the provider recommends for a game version.
    pub fn recommended(&self, game: &str) -> Option<&str> {
        self.lookup(game, PromotionChannel::Recommended)
    }

    /// Newest loader version the provider lists for a game version.
    pub fn latest(&self, game: &str) -> Option<&str> {
        self.lookup(game, PromotionChannel::Latest)
    }

    /// Full maven version (`{game}-{loader}`) for a channel.
    pub fn maven_version(&self, game: &str, channel: PromotionChannel) -> Option<String> {
        self.lookup(game, channel)
            .map(|loader| format!("{game}-{loader}"))
    }

    /// Every game version that has at least one promotion, in key order.
    pub fn game_versions(&self) -> Vec<&str> {
        let mut games = self
            .promos
            .keys()
            .filter_map(|key| split_promotion_key(key).map(|(game, _)| game))
            .collect::<Vec<_>>();
        games.sort_unstable();
        games.dedup();
        games
    }

    fn lookup(&self, game: &str, channel: PromotionChannel) -> Option<&str> {
        let key = format!("{game}-{}", channel.as_str());
        self.promos.get(&key).map(String::as_str)
    }
}

#[derive(Deserialize)]
struct WirePromotions {
    #[serde(default)]
    promos: BTreeMap<String, String>,
}

/// `maven-metadata.xml` for one artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MavenMetadata {
    /// Group id as published.
    pub group_id: String,
    /// Artifact id as published.
    pub artifact_id: String,
    /// Newest version as published.
    pub latest: Option<String>,
    /// Last release version as published.
    pub release: Option<String>,
    /// Every version, in document order (normally newest first).
    pub versions: Vec<String>,
}

impl MavenMetadata {
    /// Parse a maven metadata document with a minimal, namespace-free reader.
    pub fn parse(body: &str) -> Result<Self> {
        let mut reader = Reader::from_str(body);
        reader.config_mut().trim_text(true);
        let mut stack: Vec<String> = Vec::new();
        let mut group_id = String::new();
        let mut artifact_id = String::new();
        let mut latest = None;
        let mut release = None;
        let mut versions = Vec::new();
        let mut buffer = Vec::new();
        loop {
            let event = reader
                .read_event_into(&mut buffer)
                .map_err(|error| schema(DOCUMENT_MAVEN_METADATA, error.to_string()))?;
            match event {
                Event::Start(start) => {
                    stack.push(start.name().as_ref().to_owned());
                }
                Event::End(_) => {
                    let _ = stack.pop();
                }
                Event::Empty(start) => {
                    let name = start.name();
                    if name.as_ref() == "version"
                        && stack_ends_with(&stack, &["metadata", "versioning", "versions"])
                    {
                        return Err(schema(DOCUMENT_MAVEN_METADATA, "empty <version> element"));
                    }
                }
                Event::Text(text) => {
                    let value = text.trim();
                    if value.is_empty() {
                        continue;
                    }
                    if stack_ends_with(&stack, &["metadata", "groupId"]) {
                        group_id = value.to_owned();
                    } else if stack_ends_with(&stack, &["metadata", "artifactId"]) {
                        artifact_id = value.to_owned();
                    } else if stack_ends_with(&stack, &["metadata", "versioning", "latest"]) {
                        latest = Some(value.to_owned());
                    } else if stack_ends_with(&stack, &["metadata", "versioning", "release"]) {
                        release = Some(value.to_owned());
                    } else if stack_ends_with(
                        &stack,
                        &["metadata", "versioning", "versions", "version"],
                    ) {
                        if value.contains('/') || value.contains('\\') {
                            return Err(schema(
                                DOCUMENT_MAVEN_METADATA,
                                format!("version `{value}` contains a path separator"),
                            ));
                        }
                        versions.push(value.to_owned());
                    }
                }
                Event::Eof => break,
                _ => {}
            }
            buffer.clear();
        }
        if group_id.trim().is_empty() {
            return Err(schema(DOCUMENT_MAVEN_METADATA, "group id is missing"));
        }
        if artifact_id.trim().is_empty() {
            return Err(schema(DOCUMENT_MAVEN_METADATA, "artifact id is missing"));
        }
        if versions.is_empty() {
            return Err(schema(DOCUMENT_MAVEN_METADATA, "versions list is empty"));
        }
        versions.dedup();
        Ok(Self {
            group_id,
            artifact_id,
            latest,
            release,
            versions,
        })
    }
}

/// Startup configuration for [`ForgeMetadata`].
#[derive(Debug, Clone)]
pub struct ForgeConfig {
    /// Maven repository base. Tests point it at a local server.
    pub maven_url: String,
    /// Promotions document URL.
    pub promotions_url: String,
    /// Freshness when the server sends no `Cache-Control`.
    pub cache_ttl: Duration,
    /// Start in offline mode (cache only).
    pub offline: bool,
    /// Shared HTTP configuration.
    pub http: HttpConfig,
}

impl Default for ForgeConfig {
    fn default() -> Self {
        Self {
            maven_url: DEFAULT_MAVEN_URL.to_owned(),
            promotions_url: DEFAULT_PROMOTIONS_URL.to_owned(),
            cache_ttl: DEFAULT_CACHE_TTL,
            offline: false,
            http: HttpConfig::default(),
        }
    }
}

/// Forge metadata facade over the shared conditional-GET cache.
#[derive(Debug)]
pub struct ForgeMetadata {
    base: Url,
    promotions_url: Url,
    fetcher: DocumentFetcher,
}

impl ForgeMetadata {
    /// Build the client. The database is shared with the rest of the app.
    pub fn new(db: Database, config: ForgeConfig) -> Result<Self> {
        let base = api_base(&config.maven_url, DOCUMENT_CONFIG)?;
        let promotions_url = api_base(&config.promotions_url, DOCUMENT_CONFIG)?;
        let fetcher = DocumentFetcher::new(
            db,
            SOURCE_NAME,
            config.cache_ttl,
            config.http,
            config.offline,
        )?;
        Ok(Self {
            base,
            promotions_url,
            fetcher,
        })
    }

    /// Maven base this client uses.
    pub fn base_url(&self) -> &Url {
        &self.base
    }

    /// Whether offline mode is on.
    pub fn offline(&self) -> bool {
        self.fetcher.offline()
    }

    /// Switch offline mode at runtime.
    pub fn set_offline(&self, offline: bool) {
        self.fetcher.set_offline(offline);
    }

    /// Recommended/latest promotions, cached.
    pub async fn promotions(&self) -> Result<Promotions> {
        self.fetcher
            .fetch_parsed(&self.promotions_url, Promotions::parse)
            .await
    }

    /// Maven metadata listing, cached.
    pub async fn maven_metadata(&self) -> Result<MavenMetadata> {
        let url = join_maven(&self.base, MAVEN_METADATA_PATH)?;
        self.fetcher.fetch_parsed(&url, MavenMetadata::parse).await
    }

    /// Maven versions whose game prefix matches `game`, in provider order.
    pub async fn versions_for_game(&self, game: &str) -> Result<Vec<String>> {
        validate_game_id(game)?;
        let prefix = format!("{game}-");
        let metadata = self.maven_metadata().await?;
        Ok(metadata
            .versions
            .into_iter()
            .filter(|version| version.starts_with(&prefix))
            .collect())
    }

    /// Full maven version (`{game}-{loader}`) the provider recommends, if any.
    pub async fn recommended(&self, game: &str) -> Result<Option<String>> {
        validate_game_id(game)?;
        Ok(self
            .promotions()
            .await?
            .maven_version(game, PromotionChannel::Recommended))
    }

    /// Full maven version (`{game}-{loader}`) the provider marks latest, if any.
    pub async fn latest(&self, game: &str) -> Result<Option<String>> {
        validate_game_id(game)?;
        Ok(self
            .promotions()
            .await?
            .maven_version(game, PromotionChannel::Latest))
    }

    /// Maven descriptor for one installer, including the sidecar SHA-1.
    ///
    /// `loader` may be the bare loader version (`47.4.10`) or the full maven version
    /// (`1.20.1-47.4.10`). The installer jar itself is not downloaded here; the download crate
    /// owns binary transfers and the install engine opens it with [`InstallerArchive::open`].
    pub async fn installer(&self, game: &str, loader: &str) -> Result<InstallerArtifact> {
        let maven_version = forge_maven_version(game, loader)?;
        let coordinate = MavenArtifact::new(FORGE_GROUP, FORGE_ARTIFACT, maven_version.clone())?;
        let installer = coordinate.with_classifier("installer", "jar");
        let universal = coordinate.with_classifier("universal", "jar");
        let installer_url = installer.url(&self.base)?;
        let universal_url = universal.url(&self.base)?;
        let sidecar = installer.sidecar_url(&self.base, HashAlgorithm::Sha1)?;
        let installer_sha1 = self
            .fetcher
            .fetch_parsed(&sidecar, parse_sha1_sidecar)
            .await?;
        Ok(InstallerArtifact {
            game: game.to_owned(),
            loader: forge_loader_version(game, &maven_version)
                .unwrap_or(loader)
                .to_owned(),
            maven_version,
            coordinate,
            installer,
            universal,
            installer_url,
            universal_url,
            installer_sha1,
            version_json_entry: VERSION_JSON_ENTRY,
        })
    }
}

/// Extract the Minecraft version prefix from a Forge maven version.
///
/// `1.20.1-47.4.10` -> `1.20.1`, `26.3-66.1.9` -> `26.3`. Release candidates contain a dash and
/// cannot be decoded reliably; use [`ForgeMetadata::versions_for_game`] for an exact match.
pub fn forge_game_version(version: &str) -> Option<&str> {
    let prefix = version.split('-').next()?;
    let mut parts = prefix.split('.');
    let first = parts.next()?;
    if !first.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    let _second = parts.next()?;
    Some(prefix)
}

/// Build the full maven version from a game id and a bare or already-prefixed loader version.
pub fn forge_maven_version(game: &str, loader: &str) -> Result<String> {
    validate_game_id(game)?;
    let loader = loader.trim();
    if loader.is_empty() || loader.chars().any(char::is_control) {
        return Err(schema(DOCUMENT_COORDINATE, "loader version is empty"));
    }
    if let Some(bare) = loader
        .strip_prefix(game)
        .and_then(|rest| rest.strip_prefix('-'))
    {
        if bare.is_empty() {
            return Err(schema(
                DOCUMENT_COORDINATE,
                format!("`{loader}` is not a Forge version for {game}"),
            ));
        }
        return Ok(format!("{game}-{bare}"));
    }
    if loader.contains('-') {
        // pre-1.13 maven versions sometimes carry a trailing `-{mc}` suffix
        if loader.ends_with(&format!("-{game}")) {
            return Ok(format!("{game}-{loader}"));
        }
        return Err(schema(
            DOCUMENT_COORDINATE,
            format!("`{loader}` is not a Forge loader version for {game}"),
        ));
    }
    Ok(format!("{game}-{loader}"))
}

/// Bare loader part of a full Forge version, when the prefix matches.
pub fn forge_loader_version<'a>(game: &str, version: &'a str) -> Option<&'a str> {
    version
        .strip_prefix(game)
        .and_then(|rest| rest.strip_prefix('-'))
        .filter(|loader| !loader.is_empty())
}

fn check_profile_version(profile: &InstallProfile, version: &InstallerVersionJson) -> Result<()> {
    match profile.kind() {
        InstallProfileKind::Legacy => {
            let Some(install) = &profile.install else {
                return Err(schema(
                    DOCUMENT_ARCHIVE,
                    "legacy profile has no install block",
                ));
            };
            if version.id != install.target {
                return Err(schema(
                    DOCUMENT_ARCHIVE,
                    "version.json id does not match install.target",
                ));
            }
            if version.inherits_from.as_deref() != Some(install.minecraft.as_str()) {
                return Err(schema(
                    DOCUMENT_ARCHIVE,
                    "version.json inheritsFrom does not match install.minecraft",
                ));
            }
        }
        InstallProfileKind::Spec0 | InstallProfileKind::Spec1 => {
            if version.id != profile.version.as_deref().unwrap_or_default() {
                return Err(schema(
                    DOCUMENT_ARCHIVE,
                    "version.json id does not match install_profile.version",
                ));
            }
            if version.inherits_from.as_deref() != profile.minecraft.as_deref() {
                return Err(schema(
                    DOCUMENT_ARCHIVE,
                    "version.json inheritsFrom does not match install_profile.minecraft",
                ));
            }
        }
    }
    Ok(())
}

fn validate_processor(index: usize, processor: &Processor) -> Result<()> {
    if processor.jar.trim().is_empty() {
        return Err(schema(
            DOCUMENT_PROFILE,
            format!("processors[{index}].jar is empty"),
        ));
    }
    MavenArtifact::parse(&processor.jar)?;
    for (position, entry) in processor.classpath.iter().enumerate() {
        MavenArtifact::parse(entry).map_err(|error| {
            schema(
                DOCUMENT_PROFILE,
                format!("processors[{index}].classpath[{position}]: {error}"),
            )
        })?;
    }
    for arg in &processor.args {
        Template::parse(arg)?;
    }
    for (path, sha1) in &processor.outputs {
        Template::parse(path)?;
        Template::parse(sha1)?;
    }
    for (key, value) in &processor.data {
        if key.trim().is_empty() {
            return Err(schema(
                DOCUMENT_PROFILE,
                format!("processors[{index}].data has an empty key"),
            ));
        }
        DataValue::parse(value)?;
    }
    Ok(())
}

fn validate_profile_library(index: usize, library: &InstallProfileLibrary) -> Result<()> {
    if library.name.trim().is_empty() {
        return Err(schema(
            DOCUMENT_PROFILE,
            format!("libraries[{index}].name is empty"),
        ));
    }
    MavenArtifact::parse(&library.name)?;
    let mut has_source = library
        .url
        .as_deref()
        .is_some_and(|url| !url.trim().is_empty());
    if let Some(artifact) = &library.downloads.artifact {
        has_source = true;
        if let Some(path) = &artifact.path {
            validate_archive_path(path)?;
        }
        if let Some(sha1) = &artifact.sha1 {
            validate_digest(DOCUMENT_PROFILE, "libraries", HashAlgorithm::Sha1, sha1)?;
        }
        if artifact.size == Some(0) {
            return Err(schema(
                DOCUMENT_PROFILE,
                format!("libraries[{index}] has a zero size"),
            ));
        }
        if !artifact.url.trim().is_empty() {
            parse_url(&artifact.url)?;
        }
    }
    if !has_source && library.downloads.classifiers.is_empty() {
        return Err(schema(
            DOCUMENT_PROFILE,
            format!("libraries[{index}] has no artifact url, downloads or maven base"),
        ));
    }
    if let Some(url) = library.url.as_deref().filter(|url| !url.trim().is_empty()) {
        parse_url(url)?;
    }
    Ok(())
}

fn validate_archive_path(name: &str) -> Result<()> {
    if name.contains('\\') || name.contains('\0') {
        return Err(archive_error(format!(
            "path `{name}` contains a forbidden character"
        )));
    }
    let bytes = name.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(archive_error(format!("path `{name}` has a drive prefix")));
    }
    launcher_utils::paths::validate_relative_path(Path::new(name))
        .map_err(|error| archive_error(format!("path `{name}`: {error}")))
}

fn validate_digest(
    document: &'static str,
    context: &str,
    algorithm: HashAlgorithm,
    value: &str,
) -> Result<()> {
    if value.len() != algorithm.hex_len() || !value.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return Err(schema(
            document,
            format!(
                "{context} has an invalid {} digest `{value}`",
                algorithm.as_str()
            ),
        ));
    }
    Ok(())
}

fn validate_game_id(game: &str) -> Result<()> {
    if game.trim().is_empty()
        || game.contains('/')
        || game.contains('\\')
        || game.chars().any(char::is_control)
    {
        return Err(schema(DOCUMENT_CONFIG, format!("invalid game id `{game}`")));
    }
    Ok(())
}

pub(crate) fn parse_sha1_sidecar(body: &str) -> Result<String> {
    let token = body.split_whitespace().next().unwrap_or_default();
    validate_digest(
        DOCUMENT_COORDINATE,
        "sha1 sidecar",
        HashAlgorithm::Sha1,
        token,
    )?;
    Ok(token.to_ascii_lowercase())
}

fn read_entry<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
    name: &str,
    limit: usize,
) -> Result<String> {
    read_entry_optional(archive, name, limit)?
        .ok_or_else(|| archive_error(format!("installer is missing `{name}`")))
}

fn read_entry_optional<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
    name: &str,
    limit: usize,
) -> Result<Option<String>> {
    let entry = match archive.by_name(name) {
        Ok(entry) => entry,
        Err(zip::result::ZipError::FileNotFound) => return Ok(None),
        Err(source) => {
            return Err(MetadataError::Zip {
                document: DOCUMENT_ARCHIVE,
                source,
            });
        }
    };
    let declared = usize::try_from(entry.size()).unwrap_or(usize::MAX);
    if declared > limit {
        return Err(archive_error(format!(
            "`{name}` is {declared} bytes, over the {limit} byte limit"
        )));
    }
    let mut bytes = Vec::with_capacity(declared.min(limit));
    entry
        .take(u64::try_from(limit).unwrap_or(u64::MAX) + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| archive_error(format!("failed to read `{name}`: {error}")))?;
    if bytes.len() > limit {
        return Err(archive_error(format!(
            "`{name}` expands past the {limit} byte limit"
        )));
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| archive_error(format!("`{name}` is not valid UTF-8")))
}

fn join_maven(base: &Url, relative: &str) -> Result<Url> {
    let mut base = base.clone();
    if !base.path().ends_with('/') {
        let path = format!("{}/", base.path());
        base.set_path(&path);
    }
    base.join(relative)
        .map_err(|source| MetadataError::InvalidUrl {
            value: format!("{base}{relative}"),
            source,
        })
}

fn join_fs(root: &str, relative: &str) -> String {
    if root.is_empty() {
        relative.to_owned()
    } else {
        format!("{}/{relative}", root.trim_end_matches('/'))
    }
}

fn split_promotion_key(key: &str) -> Option<(&str, &str)> {
    let (game, channel) = key.rsplit_once('-')?;
    match channel {
        "recommended" | "latest" => Some((game, channel)),
        _ => None,
    }
}

fn stack_ends_with(stack: &[String], suffix: &[&str]) -> bool {
    stack.len() >= suffix.len()
        && stack[stack.len() - suffix.len()..]
            .iter()
            .zip(suffix)
            .all(|(actual, expected)| actual.as_str() == *expected)
}

fn archive_error(message: impl Into<String>) -> MetadataError {
    MetadataError::Archive {
        document: DOCUMENT_ARCHIVE,
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coordinate_round_trips_classifier_and_extension() {
        let parsed = MavenArtifact::parse("net.minecraftforge:forge:1.20.1-47.4.10:installer@jar")
            .expect("coordinate");
        assert_eq!(parsed.classifier.as_deref(), Some("installer"));
        assert_eq!(parsed.extension, "jar");
        assert_eq!(
            parsed.path(),
            "net/minecraftforge/forge/1.20.1-47.4.10/forge-1.20.1-47.4.10-installer.jar"
        );
    }

    #[test]
    fn coordinate_rejects_traversal_and_extra_parts() {
        assert!(MavenArtifact::parse("net.minecraftforge:forge").is_err());
        assert!(MavenArtifact::parse("net.minecraftforge:../forge:1.0").is_err());
        assert!(MavenArtifact::parse("a:b:c:d:e").is_err());
    }

    #[test]
    fn template_classifies_builtins_and_data_keys() {
        let template = Template::parse("{ROOT}/run.sh").expect("template");
        assert_eq!(
            template.variables().cloned().collect::<Vec<_>>(),
            vec![ProcessorVariable::Root]
        );
        let template = Template::parse("{MC_SLIM}").expect("template");
        assert_eq!(
            template.variables().cloned().collect::<Vec<_>>(),
            vec![ProcessorVariable::Data("MC_SLIM".to_owned())]
        );
    }

    #[test]
    fn template_rejects_stray_braces() {
        assert!(Template::parse("{ROOT").is_err());
        assert!(Template::parse("ROOT}").is_err());
        assert!(Template::parse("{}").is_err());
    }

    #[test]
    fn data_value_forms_are_typed() {
        assert!(matches!(
            DataValue::parse("[net.minecraft:client:1.20.1:slim]").expect("library"),
            DataValue::Library(_)
        ));
        assert!(matches!(
            DataValue::parse("/data/client.lzma").expect("installer path"),
            DataValue::InstallerPath(_)
        ));
        assert_eq!(
            DataValue::parse("'045d6edac8fe1b004e159c49704b5b729f551079'").expect("literal"),
            DataValue::Literal("045d6edac8fe1b004e159c49704b5b729f551079".to_owned())
        );
        assert!(DataValue::parse("/../escape").is_err());
        assert!(DataValue::parse("[../evil:artifact:1.0]").is_err());
    }

    #[test]
    fn forge_version_helpers_handle_full_and_bare_forms() {
        assert_eq!(
            forge_maven_version("1.20.1", "47.4.10").expect("bare"),
            "1.20.1-47.4.10"
        );
        assert_eq!(
            forge_maven_version("1.20.1", "1.20.1-47.4.10").expect("full"),
            "1.20.1-47.4.10"
        );
        assert_eq!(
            forge_game_version("1.8.9-11.15.1.2318-1.8.9"),
            Some("1.8.9")
        );
        assert_eq!(forge_game_version("26.3-66.1.9"), Some("26.3"));
        assert_eq!(
            forge_maven_version("1.8.9", "11.15.1.2318-1.8.9").expect("legacy bare"),
            "1.8.9-11.15.1.2318-1.8.9"
        );
        assert_eq!(
            forge_maven_version("1.8.9", "1.8.9-11.15.1.2318-1.8.9").expect("legacy full"),
            "1.8.9-11.15.1.2318-1.8.9"
        );
        assert!(forge_maven_version("1.20.1", "1.19.2-47.4.10").is_err());
    }

    #[test]
    fn promotion_keys_split_on_the_last_dash() {
        assert_eq!(
            split_promotion_key("1.20.1-recommended"),
            Some(("1.20.1", "recommended"))
        );
        assert_eq!(
            split_promotion_key("26.4-rc-1-latest"),
            Some(("26.4-rc-1", "latest"))
        );
        assert_eq!(split_promotion_key("1.20.1-beta"), None);
    }
}
