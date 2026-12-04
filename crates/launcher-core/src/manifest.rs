//! The on-disk instance manifest (`instance.json`).
//!
//! The manifest is the authoritative instance record; the database row is a
//! derived index. The JSON shape is fixed and versioned, and older documents
//! migrate forward deterministically. A document from a newer build is
//! rejected instead of being guessed at.
//!
//! Current shape (`schemaVersion` 1):
//!
//! ```json
//! {
//!   "schemaVersion": 1,
//!   "id": "survival",
//!   "name": "Survival",
//!   "createdAt": "2026-12-04T00:00:00Z",
//!   "game": { "version": "1.21.1", "channel": "release" },
//!   "loader": { "id": "fabric", "version": "0.16.9" },
//!   "runtime": { "strategy": "managed", "javaMajor": 21, "customPath": null },
//!   "memory": { "minimum": 1024, "maximum": 4096 },
//!   "paths": { "gameDirectory": "game" },
//!   "installation": { "status": "ready", "generation": 1 }
//! }
//! ```

use std::fmt;
use std::path::Path;
use std::str::FromStr;

use launcher_utils::paths::validate_relative_path;
use launcher_utils::{Timestamp, format_timestamp, parse_timestamp};
use serde::de;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};
use thiserror::Error;

use crate::ids::{IdError, InstanceId};
use crate::state::InstanceState;

/// Schema version this crate writes.
pub const MANIFEST_SCHEMA_VERSION: u32 = 1;

/// Longest accepted display name, in Unicode scalar values.
pub const MAX_NAME_CHARS: usize = 128;

/// Smallest memory limit accepted, in MiB.
pub const MIN_MEMORY_MIB: u32 = 1;

/// Largest memory limit accepted, in MiB (1 TiB).
pub const MAX_MEMORY_MIB: u32 = 1_048_576;

/// The instance document stored as `instance.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceManifest {
    /// Schema version; always [`MANIFEST_SCHEMA_VERSION`] after loading.
    pub schema_version: u32,
    /// Stable instance id, also the directory name.
    pub id: InstanceId,
    /// User-visible name.
    pub name: String,
    /// Creation time.
    #[serde(with = "timestamp_serde")]
    pub created_at: Timestamp,
    /// Last metadata change, when one happened.
    #[serde(
        default,
        with = "timestamp_serde::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub updated_at: Option<Timestamp>,
    /// Minecraft version and channel.
    pub game: GameSpec,
    /// Loader selection.
    pub loader: LoaderSpec,
    /// Java selection.
    pub runtime: RuntimeSpec,
    /// Memory limits in MiB.
    pub memory: MemorySpec,
    /// Instance-relative paths.
    pub paths: PathsSpec,
    /// Installation head mirror.
    pub installation: InstallationSpec,
    /// Optional modpack subscription link.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack: Option<PackLink>,
}

impl InstanceManifest {
    /// Build a fresh manifest for a new instance.
    pub fn new(
        id: InstanceId,
        name: String,
        game: GameSpec,
        loader: LoaderSpec,
        runtime: RuntimeSpec,
        memory: MemorySpec,
    ) -> Self {
        Self {
            schema_version: MANIFEST_SCHEMA_VERSION,
            id,
            name,
            created_at: Timestamp::now(),
            updated_at: None,
            game,
            loader,
            runtime,
            memory,
            paths: PathsSpec::default(),
            installation: InstallationSpec::default(),
            pack: None,
        }
    }

    /// Parse a manifest from JSON bytes, migrating older schema versions.
    pub fn from_json_slice(bytes: &[u8]) -> Result<Self, ManifestError> {
        let value: Value = serde_json::from_slice(bytes)?;
        Self::from_value(value)
    }

    /// Parse a manifest from a JSON string.
    pub fn from_json_str(text: &str) -> Result<Self, ManifestError> {
        let value: Value = serde_json::from_str(text)?;
        Self::from_value(value)
    }

    /// Parse a manifest value, migrating schema 0 documents in place.
    pub fn from_value(mut value: Value) -> Result<Self, ManifestError> {
        let version = schema_version_of(&value)?;
        if version > u64::from(MANIFEST_SCHEMA_VERSION) {
            return Err(ManifestError::UnsupportedSchema {
                found: version,
                supported: MANIFEST_SCHEMA_VERSION,
            });
        }
        if version == 0 {
            migrate_v0(&mut value)?;
        }

        let manifest: Self = serde_json::from_value(value)?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Serialize to pretty JSON with a trailing newline.
    pub fn to_json_vec(&self) -> Result<Vec<u8>, ManifestError> {
        self.validate()?;
        let mut bytes = serde_json::to_vec_pretty(self)?;
        bytes.push(b'\n');
        Ok(bytes)
    }

    /// Serialize to a pretty JSON string.
    pub fn to_json_string(&self) -> Result<String, ManifestError> {
        let bytes = self.to_json_vec()?;
        String::from_utf8(bytes).map_err(|error| ManifestError::InvalidField {
            field: "manifest",
            reason: error.to_string(),
        })
    }

    /// Check every invariant the crate relies on.
    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.schema_version != MANIFEST_SCHEMA_VERSION {
            return Err(ManifestError::UnsupportedSchema {
                found: u64::from(self.schema_version),
                supported: MANIFEST_SCHEMA_VERSION,
            });
        }

        if let Some(reason) = display_name_error(&self.name) {
            return Err(ManifestError::InvalidField {
                field: "name",
                reason,
            });
        }

        let version = self.game.version.trim();
        if version.is_empty() {
            return Err(ManifestError::InvalidField {
                field: "game.version",
                reason: "must not be empty".to_owned(),
            });
        }
        if version.chars().count() > 64 || version.chars().any(char::is_control) {
            return Err(ManifestError::InvalidField {
                field: "game.version",
                reason: "must be at most 64 printable characters".to_owned(),
            });
        }

        if let Some(loader_version) = &self.loader.version {
            let trimmed = loader_version.trim();
            if trimmed.is_empty() || trimmed.chars().count() > 128 {
                return Err(ManifestError::InvalidField {
                    field: "loader.version",
                    reason: "must be 1 to 128 characters".to_owned(),
                });
            }
            if trimmed.chars().any(char::is_control) {
                return Err(ManifestError::InvalidField {
                    field: "loader.version",
                    reason: "must not contain control characters".to_owned(),
                });
            }
        }

        self.runtime.validate()?;
        self.memory.validate()?;

        if validate_relative_path(Path::new(&self.paths.game_directory)).is_err() {
            return Err(ManifestError::InvalidField {
                field: "paths.gameDirectory",
                reason: "must be a safe relative path".to_owned(),
            });
        }

        if self.installation.generation > i64::MAX as u64 {
            return Err(ManifestError::InvalidField {
                field: "installation.generation",
                reason: "does not fit in a signed 64-bit integer".to_owned(),
            });
        }

        if let Some(updated) = self.updated_at
            && updated < self.created_at
        {
            return Err(ManifestError::InvalidField {
                field: "updatedAt",
                reason: "must not be earlier than createdAt".to_owned(),
            });
        }

        if let Some(pack) = &self.pack {
            pack.validate()?;
        }

        Ok(())
    }
}

/// Check a user-facing instance name.
///
/// Names are display strings, never paths, but separators and control characters
/// are rejected so an imported name cannot be mistaken for a path.
pub fn display_name_error(name: &str) -> Option<String> {
    if name.trim() != name {
        return Some("must not start or end with whitespace".to_owned());
    }
    let count = name.chars().count();
    if !(1..=MAX_NAME_CHARS).contains(&count) {
        return Some(format!("must be 1 to {MAX_NAME_CHARS} characters"));
    }
    if name == "." || name == ".." {
        return Some("`.` and `..` are not valid names".to_owned());
    }
    if name
        .chars()
        .any(|character| character.is_control() || matches!(character, '/' | '\\' | '\0'))
    {
        return Some("must not contain path separators or control characters".to_owned());
    }
    None
}

fn schema_version_of(value: &Value) -> Result<u64, ManifestError> {
    let object = value.as_object().ok_or(ManifestError::InvalidField {
        field: "manifest",
        reason: "expected a JSON object".to_owned(),
    })?;
    match object.get("schemaVersion") {
        None => Ok(0),
        Some(Value::Number(number)) => number.as_u64().ok_or(ManifestError::InvalidField {
            field: "schemaVersion",
            reason: "must be a non-negative integer".to_owned(),
        }),
        Some(other) => Err(ManifestError::InvalidField {
            field: "schemaVersion",
            reason: format!("expected an integer, found {other}"),
        }),
    }
}

/// Rewrite the legacy schema 0 shape into schema 1, touching only known fields.
fn migrate_v0(value: &mut Value) -> Result<(), ManifestError> {
    let object = value.as_object_mut().ok_or(ManifestError::InvalidField {
        field: "manifest",
        reason: "expected a JSON object".to_owned(),
    })?;

    rename(object, "schema_version", "schemaVersion");
    rename(object, "created_at", "createdAt");
    rename(object, "updated_at", "updatedAt");

    normalize_timestamp(object, "createdAt", Some("1970-01-01T00:00:00Z"))?;
    normalize_timestamp(object, "updatedAt", None)?;

    let id = object
        .get("id")
        .and_then(Value::as_str)
        .ok_or(ManifestError::InvalidField {
            field: "id",
            reason: "missing in schema 0 document".to_owned(),
        })?
        .to_owned();

    let game = object
        .entry("game")
        .or_insert_with(|| Value::Object(Map::new()));
    let game = game.as_object_mut().ok_or(ManifestError::InvalidField {
        field: "game",
        reason: "expected an object".to_owned(),
    })?;
    game.entry("channel")
        .or_insert_with(|| Value::String("release".to_owned()));

    let loader = object
        .entry("loader")
        .or_insert_with(|| Value::Object(Map::new()));
    let loader = loader.as_object_mut().ok_or(ManifestError::InvalidField {
        field: "loader",
        reason: "expected an object".to_owned(),
    })?;
    loader
        .entry("id")
        .or_insert_with(|| Value::String("vanilla".to_owned()));
    loader.entry("version").or_insert(Value::Null);

    let runtime = object
        .entry("runtime")
        .or_insert_with(|| Value::Object(Map::new()));
    let runtime = runtime.as_object_mut().ok_or(ManifestError::InvalidField {
        field: "runtime",
        reason: "expected an object".to_owned(),
    })?;
    rename(runtime, "custom_path", "customPath");
    runtime
        .entry("strategy")
        .or_insert_with(|| Value::String("managed".to_owned()));
    runtime
        .entry("javaMajor")
        .or_insert_with(|| Value::Number(8.into()));
    normalize_number(runtime, "javaMajor")?;

    let memory = object
        .entry("memory")
        .or_insert_with(|| Value::Object(Map::new()));
    let memory = memory.as_object_mut().ok_or(ManifestError::InvalidField {
        field: "memory",
        reason: "expected an object".to_owned(),
    })?;
    rename(memory, "min", "minimum");
    rename(memory, "max", "maximum");
    memory
        .entry("minimum")
        .or_insert_with(|| Value::Number(1024.into()));
    memory
        .entry("maximum")
        .or_insert_with(|| Value::Number(4096.into()));

    let paths = object
        .entry("paths")
        .or_insert_with(|| Value::Object(Map::new()));
    let paths = paths.as_object_mut().ok_or(ManifestError::InvalidField {
        field: "paths",
        reason: "expected an object".to_owned(),
    })?;
    rename(paths, "gameDir", "gameDirectory");
    rename(paths, "game_directory", "gameDirectory");
    paths
        .entry("gameDirectory")
        .or_insert_with(|| Value::String("game".to_owned()));

    let installation = object
        .entry("installation")
        .or_insert_with(|| Value::Object(Map::new()));
    let installation: &mut Map<String, Value> =
        installation
            .as_object_mut()
            .ok_or(ManifestError::InvalidField {
                field: "installation",
                reason: "expected an object".to_owned(),
            })?;
    installation
        .entry("generation")
        .or_insert_with(|| Value::Number(0.into()));
    let generation = installation
        .get("generation")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    installation.entry("status").or_insert_with(|| {
        Value::String(if generation > 0 { "ready" } else { "created" }.to_owned())
    });

    object
        .entry("name")
        .or_insert_with(|| Value::String(id.clone()));
    object.insert(
        "schemaVersion".to_owned(),
        Value::Number(u64::from(MANIFEST_SCHEMA_VERSION).into()),
    );

    Ok(())
}

fn rename(object: &mut Map<String, Value>, from: &str, to: &str) {
    if !object.contains_key(to)
        && let Some(value) = object.remove(from)
    {
        object.insert(to.to_owned(), value);
    }
}

fn normalize_timestamp(
    object: &mut Map<String, Value>,
    field: &str,
    default: Option<&str>,
) -> Result<(), ManifestError> {
    match object.get(field) {
        Some(Value::Number(number)) => {
            let seconds = number.as_i64().ok_or(ManifestError::InvalidField {
                field: "timestamp",
                reason: format!("`{field}` is not a valid unix timestamp"),
            })?;
            let text =
                format_timestamp(seconds).map_err(|error| ManifestError::InvalidTimestamp {
                    field: "timestamp",
                    reason: error.to_string(),
                })?;
            object.insert(field.to_owned(), Value::String(text));
        }
        Some(Value::String(_)) | None => {
            if let (None, Some(default)) = (object.get(field), default) {
                object.insert(field.to_owned(), Value::String(default.to_owned()));
            }
        }
        Some(_) => {
            return Err(ManifestError::InvalidField {
                field: "timestamp",
                reason: format!("`{field}` must be a string or a unix timestamp"),
            });
        }
    }
    Ok(())
}

fn normalize_number(object: &mut Map<String, Value>, field: &str) -> Result<(), ManifestError> {
    match object.get(field) {
        Some(Value::String(text)) => {
            let parsed = text
                .parse::<u64>()
                .map_err(|_| ManifestError::InvalidField {
                    field: "runtime.javaMajor",
                    reason: format!("`{text}` is not a number"),
                })?;
            object.insert(field.to_owned(), Value::Number(parsed.into()));
        }
        Some(Value::Number(_)) | None => {}
        Some(_) => {
            return Err(ManifestError::InvalidField {
                field: "runtime.javaMajor",
                reason: "must be a number".to_owned(),
            });
        }
    }
    Ok(())
}

/// Minecraft release channel.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GameChannel {
    /// Stable release.
    #[default]
    Release,
    /// Weekly snapshot.
    Snapshot,
    /// Old beta.
    OldBeta,
    /// Old alpha.
    OldAlpha,
}

impl GameChannel {
    /// Stable text form.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Release => "release",
            Self::Snapshot => "snapshot",
            Self::OldBeta => "old_beta",
            Self::OldAlpha => "old_alpha",
        }
    }
}

/// Game version selection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GameSpec {
    /// Minecraft version string, e.g. `1.21.1`.
    pub version: String,
    /// Release channel.
    #[serde(default)]
    pub channel: GameChannel,
}

impl GameSpec {
    /// Release-channel game spec.
    pub fn release(version: impl Into<String>) -> Self {
        Self {
            version: version.into(),
            channel: GameChannel::Release,
        }
    }
}

/// Loader id. Known loaders are typed; unknown ids stay usable as custom text.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum LoaderId {
    /// No loader.
    Vanilla,
    /// Fabric.
    Fabric,
    /// Quilt.
    Quilt,
    /// Forge.
    Forge,
    /// NeoForge.
    NeoForge,
    /// A loader this build does not know yet.
    Custom(String),
}

impl LoaderId {
    /// Parse a loader id.
    pub fn parse(value: &str) -> Result<Self, LoaderIdError> {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Err(LoaderIdError::Empty);
        }
        if trimmed.chars().count() > 64 {
            return Err(LoaderIdError::TooLong);
        }
        if trimmed.chars().any(|character| {
            character.is_control()
                || character.is_whitespace()
                || matches!(character, '/' | '\\' | ':' | '\0')
        }) {
            return Err(LoaderIdError::InvalidCharacter);
        }

        Ok(match trimmed.to_ascii_lowercase().as_str() {
            "vanilla" => Self::Vanilla,
            "fabric" => Self::Fabric,
            "quilt" => Self::Quilt,
            "forge" => Self::Forge,
            "neoforge" => Self::NeoForge,
            _ => Self::Custom(trimmed.to_owned()),
        })
    }

    /// Text form written to the manifest.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Vanilla => "vanilla",
            Self::Fabric => "fabric",
            Self::Quilt => "quilt",
            Self::Forge => "forge",
            Self::NeoForge => "neoforge",
            Self::Custom(value) => value,
        }
    }
}

impl fmt::Display for LoaderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for LoaderId {
    type Err = LoaderIdError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl Serialize for LoaderId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for LoaderId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).map_err(de::Error::custom)
    }
}

/// A malformed loader id.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LoaderIdError {
    /// Empty value.
    #[error("loader id is empty")]
    Empty,
    /// Longer than 64 characters.
    #[error("loader id is longer than 64 characters")]
    TooLong,
    /// Contains a separator, whitespace or control character.
    #[error("loader id contains an invalid character")]
    InvalidCharacter,
}

/// Loader selection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoaderSpec {
    /// Loader id.
    pub id: LoaderId,
    /// Loader version, when known.
    pub version: Option<String>,
}

impl LoaderSpec {
    /// Vanilla selection.
    pub fn vanilla() -> Self {
        Self {
            id: LoaderId::Vanilla,
            version: None,
        }
    }

    /// Loader with an explicit version.
    pub fn with_version(id: LoaderId, version: impl Into<String>) -> Self {
        Self {
            id,
            version: Some(version.into()),
        }
    }
}

/// How Java is selected.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuntimeStrategy {
    /// Launcher-managed runtime.
    #[default]
    Managed,
    /// Java found on the host.
    System,
    /// User-provided executable.
    Custom,
}

impl RuntimeStrategy {
    /// Stable text form.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Managed => "managed",
            Self::System => "system",
            Self::Custom => "custom",
        }
    }
}

/// Java selection for one instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeSpec {
    /// Selection strategy.
    #[serde(default)]
    pub strategy: RuntimeStrategy,
    /// Required Java major version.
    pub java_major: u16,
    /// Absolute executable path, required for [`RuntimeStrategy::Custom`].
    #[serde(default)]
    pub custom_path: Option<String>,
}

impl RuntimeSpec {
    /// Managed runtime for one Java major.
    pub fn managed(java_major: u16) -> Self {
        Self {
            strategy: RuntimeStrategy::Managed,
            java_major,
            custom_path: None,
        }
    }

    fn validate(&self) -> Result<(), ManifestError> {
        if self.java_major == 0 || self.java_major > 255 {
            return Err(ManifestError::InvalidField {
                field: "runtime.javaMajor",
                reason: "must be between 1 and 255".to_owned(),
            });
        }

        match self.strategy {
            RuntimeStrategy::Custom => {
                let path = self
                    .custom_path
                    .as_deref()
                    .ok_or(ManifestError::InvalidField {
                        field: "runtime.customPath",
                        reason: "is required for the custom strategy".to_owned(),
                    })?;
                if path.trim().is_empty() || path.contains('\0') {
                    return Err(ManifestError::InvalidField {
                        field: "runtime.customPath",
                        reason: "must be a non-empty path without NUL bytes".to_owned(),
                    });
                }
                if !Path::new(path).is_absolute() {
                    return Err(ManifestError::InvalidField {
                        field: "runtime.customPath",
                        reason: "must be an absolute path".to_owned(),
                    });
                }
            }
            RuntimeStrategy::Managed | RuntimeStrategy::System => {
                if self.custom_path.is_some() {
                    return Err(ManifestError::InvalidField {
                        field: "runtime.customPath",
                        reason: "is only allowed with the custom strategy".to_owned(),
                    });
                }
            }
        }

        Ok(())
    }
}

impl Default for RuntimeSpec {
    fn default() -> Self {
        Self::managed(21)
    }
}

/// Memory limits in MiB.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemorySpec {
    /// Initial heap, MiB.
    pub minimum: u32,
    /// Maximum heap, MiB.
    pub maximum: u32,
}

impl MemorySpec {
    /// Build a memory spec.
    pub const fn new(minimum: u32, maximum: u32) -> Self {
        Self { minimum, maximum }
    }

    /// Check the bounds.
    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.minimum < MIN_MEMORY_MIB {
            return Err(ManifestError::InvalidField {
                field: "memory.minimum",
                reason: format!("must be at least {MIN_MEMORY_MIB} MiB"),
            });
        }
        if self.maximum < self.minimum {
            return Err(ManifestError::InvalidField {
                field: "memory.maximum",
                reason: "must be greater than or equal to the minimum".to_owned(),
            });
        }
        if self.maximum > MAX_MEMORY_MIB {
            return Err(ManifestError::InvalidField {
                field: "memory.maximum",
                reason: format!("must not exceed {MAX_MEMORY_MIB} MiB"),
            });
        }
        Ok(())
    }
}

impl Default for MemorySpec {
    fn default() -> Self {
        Self::new(1024, 4096)
    }
}

/// Instance-relative paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PathsSpec {
    /// Game directory, relative to the instance root.
    pub game_directory: String,
}

impl Default for PathsSpec {
    fn default() -> Self {
        Self {
            game_directory: "game".to_owned(),
        }
    }
}

/// Installation head mirrored into the manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallationSpec {
    /// Lifecycle state of the live installation.
    pub status: InstanceState,
    /// Committed generation.
    pub generation: u64,
}

impl Default for InstallationSpec {
    fn default() -> Self {
        Self {
            status: InstanceState::Created,
            generation: 0,
        }
    }
}

/// How an instance follows a modpack.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackMode {
    /// Imported once, no remote tracking.
    #[default]
    Snapshot,
    /// Tracks a remote but updates only after confirmation.
    Track,
    /// Updates managed files automatically.
    AutoUpdate,
}

/// Optional link from an instance to a modpack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackLink {
    /// Pack id inside the pack store.
    pub id: String,
    /// Installed release version, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
    /// Release channel followed by this instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    /// Subscription mode.
    #[serde(default)]
    pub mode: PackMode,
}

impl PackLink {
    fn validate(&self) -> Result<(), ManifestError> {
        if self.id.trim().is_empty() || self.id.chars().count() > 128 {
            return Err(ManifestError::InvalidField {
                field: "pack.id",
                reason: "must be 1 to 128 characters".to_owned(),
            });
        }
        if self.id.chars().any(char::is_control) {
            return Err(ManifestError::InvalidField {
                field: "pack.id",
                reason: "must not contain control characters".to_owned(),
            });
        }
        if let Some(release) = &self.release
            && (release.trim().is_empty() || release.chars().count() > 128)
        {
            return Err(ManifestError::InvalidField {
                field: "pack.release",
                reason: "must be 1 to 128 characters".to_owned(),
            });
        }
        if let Some(channel) = &self.channel
            && (channel.trim().is_empty() || channel.chars().count() > 64)
        {
            return Err(ManifestError::InvalidField {
                field: "pack.channel",
                reason: "must be 1 to 64 characters".to_owned(),
            });
        }
        Ok(())
    }
}

/// Malformed or unsupported manifest.
#[derive(Debug, Error)]
pub enum ManifestError {
    /// JSON parsing or serialization failed.
    #[error("manifest json error: {0}")]
    Json(#[from] serde_json::Error),

    /// The document was written by a newer build.
    #[error("manifest schema {found} is newer than the supported schema {supported}")]
    UnsupportedSchema {
        /// Version found in the document.
        found: u64,
        /// Highest version this build understands.
        supported: u32,
    },

    /// A field is missing, malformed or violates an invariant.
    #[error("manifest field `{field}` is invalid: {reason}")]
    InvalidField {
        /// Field path in the JSON document.
        field: &'static str,
        /// Human-readable reason.
        reason: String,
    },

    /// A timestamp could not be represented.
    #[error("manifest timestamp `{field}` is invalid: {reason}")]
    InvalidTimestamp {
        /// Field path in the JSON document.
        field: &'static str,
        /// Human-readable reason.
        reason: String,
    },

    /// The embedded instance id is not a valid slug.
    #[error("manifest instance id is invalid: {0}")]
    InvalidId(#[from] IdError),
}

/// RFC 3339 timestamp serde for manifest fields.
mod timestamp_serde {
    use super::*;

    pub fn serialize<S: Serializer>(value: &Timestamp, serializer: S) -> Result<S::Ok, S::Error> {
        let text = value.to_rfc3339().map_err(serde::ser::Error::custom)?;
        serializer.serialize_str(&text)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Timestamp, D::Error> {
        let value = Value::deserialize(deserializer)?;
        parse_value(&value).map_err(de::Error::custom)
    }

    pub mod option {
        use super::*;

        pub fn serialize<S: Serializer>(
            value: &Option<Timestamp>,
            serializer: S,
        ) -> Result<S::Ok, S::Error> {
            match value {
                Some(stamp) => super::serialize(stamp, serializer),
                None => serializer.serialize_none(),
            }
        }

        pub fn deserialize<'de, D: Deserializer<'de>>(
            deserializer: D,
        ) -> Result<Option<Timestamp>, D::Error> {
            let value = Option::<Value>::deserialize(deserializer)?;
            match value {
                None | Some(Value::Null) => Ok(None),
                Some(value) => parse_value(&value).map(Some).map_err(de::Error::custom),
            }
        }
    }

    fn parse_value(value: &Value) -> Result<Timestamp, String> {
        match value {
            Value::String(text) => parse_timestamp(text)
                .map(Timestamp::from_unix)
                .map_err(|error| error.to_string()),
            Value::Number(number) => {
                let seconds = number
                    .as_i64()
                    .ok_or_else(|| "timestamp number is out of range".to_owned())?;
                format_timestamp(seconds).map_err(|error| error.to_string())?;
                Ok(Timestamp::from_unix(seconds))
            }
            other => Err(format!("expected an RFC 3339 string, found {other}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> InstanceManifest {
        let id = InstanceId::parse("survival").expect("id");
        let mut manifest = InstanceManifest::new(
            id,
            "Survival".to_owned(),
            GameSpec::release("1.21.1"),
            LoaderSpec::with_version(LoaderId::Fabric, "0.16.9"),
            RuntimeSpec::managed(21),
            MemorySpec::new(1024, 4096),
        );
        manifest.installation = InstallationSpec {
            status: InstanceState::Ready,
            generation: 1,
        };
        manifest.created_at = Timestamp::from_unix(1_700_000_000);
        manifest
    }

    #[test]
    fn round_trip_keeps_the_documented_shape() {
        let manifest = sample();
        let text = manifest.to_json_string().expect("serialize");
        assert!(text.contains("\"schemaVersion\": 1"));
        assert!(text.contains("\"createdAt\": \"2023-11-14T22:13:20Z\""));
        assert!(text.contains("\"gameDirectory\": \"game\""));
        assert!(text.contains("\"customPath\": null"));
        assert!(text.contains("\"javaMajor\": 21"));

        let parsed = InstanceManifest::from_json_str(&text).expect("parse");
        assert_eq!(parsed, manifest);
    }

    #[test]
    fn schema_zero_migrates_deterministically() {
        let legacy = r#"{
            "id": "legacy",
            "name": "Legacy",
            "created_at": 1700000000,
            "game": { "version": "1.8.9" },
            "loader": { "id": "Forge", "version": "11.15.1.2318" },
            "runtime": { "javaMajor": "8" },
            "memory": { "min": 512, "max": 2048 },
            "paths": { "gameDir": "minecraft" },
            "installation": { "generation": 2 }
        }"#;

        let first = InstanceManifest::from_json_str(legacy).expect("migrate");
        let second = InstanceManifest::from_json_str(legacy).expect("migrate again");
        assert_eq!(first, second);
        assert_eq!(first.schema_version, 1);
        assert_eq!(first.created_at, Timestamp::from_unix(1_700_000_000));
        assert_eq!(first.game.channel, GameChannel::Release);
        assert_eq!(first.loader.id, LoaderId::Forge);
        assert_eq!(first.runtime.strategy, RuntimeStrategy::Managed);
        assert_eq!(first.runtime.java_major, 8);
        assert_eq!(first.memory, MemorySpec::new(512, 2048));
        assert_eq!(first.paths.game_directory, "minecraft");
        assert_eq!(first.installation.status, InstanceState::Ready);
    }

    #[test]
    fn newer_schema_is_rejected() {
        let text = r#"{"schemaVersion": 2, "id": "x", "name": "x"}"#;
        let error = InstanceManifest::from_json_str(text).expect_err("must reject");
        assert!(matches!(
            error,
            ManifestError::UnsupportedSchema {
                found: 2,
                supported: 1
            }
        ));
    }

    #[test]
    fn invalid_values_are_rejected() {
        let mut manifest = sample();
        manifest.memory = MemorySpec::new(4096, 1024);
        assert!(manifest.validate().is_err());

        let mut manifest = sample();
        manifest.paths.game_directory = "../outside".to_owned();
        assert!(manifest.validate().is_err());

        let mut manifest = sample();
        manifest.runtime = RuntimeSpec {
            strategy: RuntimeStrategy::Custom,
            java_major: 21,
            custom_path: Some("java".to_owned()),
        };
        assert!(manifest.validate().is_err());

        let mut manifest = sample();
        manifest.name = "bad/name".to_owned();
        assert!(manifest.validate().is_err());

        let mut manifest = sample();
        manifest.updated_at = Some(Timestamp::from_unix(1));
        assert!(manifest.validate().is_err());
    }

    #[test]
    fn custom_loader_and_pack_link_round_trip() {
        let mut manifest = sample();
        manifest.loader = LoaderSpec::with_version(LoaderId::parse("liteloader").unwrap(), "1.0");
        manifest.pack = Some(PackLink {
            id: "adventure".to_owned(),
            release: Some("1.2.0".to_owned()),
            channel: Some("stable".to_owned()),
            mode: PackMode::Track,
        });
        let text = manifest.to_json_string().expect("serialize");
        assert!(text.contains("\"id\": \"liteloader\""));
        assert!(text.contains("\"mode\": \"track\""));
        assert_eq!(InstanceManifest::from_json_str(&text).unwrap(), manifest);
    }

    #[test]
    fn timestamps_accept_rfc3339_and_reject_garbage() {
        let text = r#"{"schemaVersion":1,"id":"x","name":"x","createdAt":"not-a-time",
            "game":{"version":"1.21.1","channel":"release"},
            "loader":{"id":"vanilla","version":null},
            "runtime":{"strategy":"managed","javaMajor":21,"customPath":null},
            "memory":{"minimum":1024,"maximum":4096},
            "paths":{"gameDirectory":"game"},
            "installation":{"status":"created","generation":0}}"#;
        assert!(InstanceManifest::from_json_str(text).is_err());
    }
}
