//! What a caller asks the installation engine to install.
//!
//! A request always names an exact Minecraft version and an exact loader version
//! when a loader is used. Floating labels such as `latest` are rejected before
//! any metadata request, because a resumable plan must not silently change its
//! inputs between runs.

use std::path::PathBuf;

use launcher_core::{InstanceId, LoaderId, RuntimeStrategy};
use serde::{Deserialize, Serialize};

use crate::error::InstallError;
use crate::plan::{GameRef, ProcessorConsent};

/// Which side of the game is being installed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallSide {
    /// Client jar, libraries, natives and assets.
    #[default]
    Client,
    /// Server jar and libraries; no natives or assets.
    Server,
}

impl InstallSide {
    /// Stable text form.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Client => "client",
            Self::Server => "server",
        }
    }
}

/// Loader selection with a pinned version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoaderRequest {
    /// Loader id (`fabric`, `quilt`, `forge`, `neoforge`).
    pub id: LoaderId,
    /// Exact loader version.
    pub version: String,
}

impl LoaderRequest {
    /// Validate the loader id and version.
    pub fn validate(&self) -> Result<(), InstallError> {
        if self.id == LoaderId::Vanilla {
            return Err(InstallError::request(
                "loader `vanilla` must be expressed as `loader: None`",
            ));
        }
        validate_exact_label("loader version", &self.version, 128)
    }
}

/// Controls that affect execution rather than the resolved content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallOptions {
    /// Maximum number of artifact transfers the engine keeps in flight.
    ///
    /// This is a hard upper bound at the step layer; the download manager still
    /// applies its own global and per-host limits.
    pub concurrency: usize,
    /// Re-hash files that already exist before skipping them.
    ///
    /// When false, an existing file with the right size is trusted. New
    /// downloads are always fully verified by the download manager.
    pub verify_existing: bool,
    /// Include optional metadata files (mappings and similar).
    ///
    /// Vanilla does not need them for launch, so the default is false.
    pub optional_dependencies: bool,
    /// Free space to keep untouched on every target volume.
    pub disk_reserve_bytes: u64,
    /// Consent and bounds for Forge/NeoForge installer processors.
    pub processors: ProcessorConsent,
    /// Absolute Java executable used to run installer processors.
    ///
    /// The runtime manager picks it; the install engine never guesses a JVM. An
    /// absent value is fine for loaders without processors and produces a typed
    /// error when a processor step is reached.
    pub processor_java: Option<PathBuf>,
}

impl Default for InstallOptions {
    fn default() -> Self {
        Self {
            concurrency: 4,
            verify_existing: true,
            optional_dependencies: false,
            disk_reserve_bytes: crate::engine::DEFAULT_RESERVE_BYTES,
            processors: ProcessorConsent::default(),
            processor_java: None,
        }
    }
}

/// How Java should be selected for the instance.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum RuntimePreference {
    /// Derive the major version from the version metadata.
    #[default]
    Auto,
    /// Launcher-managed runtime with an explicit major version.
    Managed(u16),
    /// Java already installed on the host.
    System(u16),
    /// A user-provided `java` executable.
    Custom(PathBuf),
}

impl RuntimePreference {
    /// Strategy written to the instance runtime profile.
    pub const fn strategy(&self) -> RuntimeStrategy {
        match self {
            Self::Auto | Self::Managed(_) => RuntimeStrategy::Managed,
            Self::System(_) => RuntimeStrategy::System,
            Self::Custom(_) => RuntimeStrategy::Custom,
        }
    }

    /// Explicit major version, when the caller pinned one.
    pub const fn major_override(&self) -> Option<u16> {
        match self {
            Self::Managed(major) | Self::System(major) => Some(*major),
            Self::Auto | Self::Custom(_) => None,
        }
    }

    /// Custom executable path.
    pub fn custom_path(&self) -> Option<&PathBuf> {
        match self {
            Self::Custom(path) => Some(path),
            _ => None,
        }
    }

    /// Validate the preference.
    pub fn validate(&self) -> Result<(), InstallError> {
        if let Some(major) = self.major_override()
            && !(1..=255).contains(&major)
        {
            return Err(InstallError::request(
                "runtime java major must be between 1 and 255",
            ));
        }
        if let Some(path) = self.custom_path() {
            if path.as_os_str().is_empty() {
                return Err(InstallError::request("custom java path is empty"));
            }
            if !path.is_absolute() {
                return Err(InstallError::request("custom java path must be absolute"));
            }
            if path.to_string_lossy().contains('\0') {
                return Err(InstallError::request(
                    "custom java path contains a NUL byte",
                ));
            }
        }
        Ok(())
    }
}

/// One installation request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallRequest {
    /// Instance to install into.
    pub instance_id: InstanceId,
    /// Exact Minecraft version and channel.
    pub game: GameRef,
    /// Loader, when one is used.
    pub loader: Option<LoaderRequest>,
    /// Client or server.
    pub side: InstallSide,
    /// Execution options.
    pub options: InstallOptions,
    /// Java selection.
    pub java: RuntimePreference,
}

impl InstallRequest {
    /// A client-side vanilla request with default options.
    pub fn vanilla(instance_id: InstanceId, game: GameRef) -> Self {
        Self {
            instance_id,
            game,
            loader: None,
            side: InstallSide::Client,
            options: InstallOptions::default(),
            java: RuntimePreference::Auto,
        }
    }

    /// Loader id used by the registry (`vanilla` for a plain install).
    pub fn loader_id(&self) -> &str {
        self.loader
            .as_ref()
            .map_or("vanilla", |loader| loader.id.as_str())
    }

    /// Validate the whole request before any network or disk work.
    pub fn validate(&self) -> Result<(), InstallError> {
        self.game.validate()?;
        if let Some(loader) = &self.loader {
            loader.validate()?;
        }
        if self.options.concurrency == 0 || self.options.concurrency > 64 {
            return Err(InstallError::request(
                "concurrency must be between 1 and 64",
            ));
        }
        self.java.validate()?;
        if let Some(path) = &self.options.processor_java {
            if path.as_os_str().is_empty() {
                return Err(InstallError::request("processor java path is empty"));
            }
            if !path.is_absolute() {
                return Err(InstallError::request(
                    "processor java path must be absolute",
                ));
            }
            if path.to_string_lossy().contains('\0') {
                return Err(InstallError::request(
                    "processor java path contains a NUL byte",
                ));
            }
        }
        Ok(())
    }
}

/// Reject empty, overlong or floating labels in metadata-facing strings.
pub(crate) fn validate_exact_label(
    field: &str,
    value: &str,
    max_chars: usize,
) -> Result<(), InstallError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(InstallError::request(format!("{field} is empty")));
    }
    if trimmed != value {
        return Err(InstallError::request(format!(
            "{field} must not start or end with whitespace"
        )));
    }
    if value.chars().count() > max_chars {
        return Err(InstallError::request(format!(
            "{field} is longer than {max_chars} characters"
        )));
    }
    if value.chars().any(char::is_control) {
        return Err(InstallError::request(format!(
            "{field} contains a control character"
        )));
    }
    if matches!(
        value.to_ascii_lowercase().as_str(),
        "latest" | "release" | "snapshot" | "recommended" | "*" | "any"
    ) {
        return Err(InstallError::request(format!(
            "{field} `{value}` is floating; pin an exact version"
        )));
    }
    Ok(())
}

impl GameRef {
    /// Validate the pinned version and channel.
    pub fn validate(&self) -> Result<(), InstallError> {
        validate_exact_label("game version", &self.version, 64)?;
        if self.version.contains(['/', '\\']) {
            return Err(InstallError::request(
                "game version must not contain a path separator",
            ));
        }
        Ok(())
    }
}
