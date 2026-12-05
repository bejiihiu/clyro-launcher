//! Typed import diagnostics.
//!
//! [`PackImporter::import`](pack_format_api::PackImporter::import) returns only the
//! normalized pack. Everything Prism knows but the pack model cannot hold (unknown
//! components, launcher-managed directories, local settings, ignored files) ends up
//! here so a caller can show it instead of pretending the archive was understood
//! completely.

use std::collections::BTreeMap;
use std::fmt;

use pack_core::LoaderType;
use pack_format_api::NormalizedPack;

/// Which game directory the archive used.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GameDirectory {
    /// `minecraft/`, what Prism writes.
    #[default]
    Minecraft,
    /// `.minecraft/`, what older MultiMC exports use.
    DotMinecraft,
}

impl GameDirectory {
    /// Directory name as it appears in the archive.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Minecraft => "minecraft",
            Self::DotMinecraft => ".minecraft",
        }
    }
}

impl fmt::Display for GameDirectory {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// What a component became in the normalized model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComponentRole {
    /// The `net.minecraft` game component.
    Minecraft,
    /// A loader component this build understands.
    Loader(LoaderType),
    /// Anything else, kept for the report only.
    Unknown,
}

/// One cached requirement from a component's `cachedRequires` list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CachedRequirement {
    /// Component uid the requirement points at.
    pub uid: String,
    /// Exact version it asks for.
    pub equals: Option<String>,
    /// Version it suggests.
    pub suggests: Option<String>,
}

/// One component from `mmc-pack.json`, mapped or not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComponentInfo {
    /// Component uid.
    pub uid: String,
    /// Exact version string, possibly empty when Prism did not write one.
    pub version: String,
    /// `important` flag from the wire file.
    pub important: bool,
    /// Whether the component is disabled.
    pub disabled: bool,
    /// `dependencyOnly` flag from the wire file.
    pub dependency_only: bool,
    /// Human name cached by Prism, when it wrote one.
    pub cached_name: Option<String>,
    /// Version cached by Prism, when it wrote one.
    pub cached_version: Option<String>,
    /// Dependency list cached by Prism, when it wrote one.
    pub cached_requires: Vec<CachedRequirement>,
    /// What the component became.
    pub role: ComponentRole,
}

/// Why a path was left out of the pack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IgnoreReason {
    /// Local player data (saves, screenshots, logs, options, ...).
    UserData,
    /// Prism-managed state such as `patches/`, `libraries/` or `jarmods/`.
    LauncherManaged,
    /// A top-level entry this build does not claim to understand.
    UnknownTopLevel,
    /// The other game directory when both `minecraft/` and `.minecraft/` exist.
    SecondGameDirectory,
}

impl IgnoreReason {
    /// True when the path could have travelled in a different pack format.
    pub const fn is_portable(self) -> bool {
        !matches!(
            self,
            Self::UserData | Self::LauncherManaged | Self::SecondGameDirectory
        )
    }

    /// Stable lowercase token.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UserData => "user_data",
            Self::LauncherManaged => "launcher_managed",
            Self::UnknownTopLevel => "unknown_top_level",
            Self::SecondGameDirectory => "second_game_directory",
        }
    }
}

impl fmt::Display for IgnoreReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One path the import did not carry into the pack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IgnoredEntry {
    /// Path as it appeared in the instance, `/` separated.
    pub path: String,
    /// Why it was ignored.
    pub reason: IgnoreReason,
}

impl IgnoredEntry {
    /// Builds an ignored entry.
    pub fn new(path: impl Into<String>, reason: IgnoreReason) -> Self {
        Self {
            path: path.into(),
            reason,
        }
    }
}

impl fmt::Display for IgnoredEntry {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} ({})", self.path, self.reason)
    }
}

/// Instance settings parsed from `instance.cfg`.
///
/// Only the settings the pack model can approximate are exposed as fields. The full
/// key/value map is kept so nothing is lost from the report.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InstanceSettings {
    /// Display name.
    pub name: Option<String>,
    /// Icon key, which points at Prism's icon store, not a pack file.
    pub icon_key: Option<String>,
    /// Free-form notes.
    pub notes: Option<String>,
    /// Absolute Java path, only meaningful on the exporting machine.
    pub java_path: Option<String>,
    /// Minimum memory in MiB, when it parses as a number.
    pub min_mem_alloc_mb: Option<u32>,
    /// Maximum memory in MiB, when it parses as a number.
    pub max_mem_alloc_mb: Option<u32>,
    /// `InstanceType`, normally `OneSix`.
    pub instance_type: Option<String>,
    /// `LaunchMaximized`, when it parses as a boolean.
    pub launch_maximized: Option<bool>,
    /// `OverrideMemory`, when it parses as a boolean.
    pub override_memory: Option<bool>,
    /// `OverrideJavaLocation` / `OverrideJava`, when it parses as a boolean.
    pub override_java_location: Option<bool>,
    /// `OverrideJavaArgs`, when it parses as a boolean.
    pub override_java_args: Option<bool>,
    /// Every key/value pair exactly as it was written.
    pub entries: BTreeMap<String, String>,
}

/// Non-fatal observations produced by an import.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrismWarning {
    /// A component that is neither the game nor a loader this build understands.
    UnknownComponent {
        /// Component uid.
        uid: String,
        /// Exact version, possibly empty.
        version: String,
    },
    /// Local user data was left out.
    UserDataExcluded {
        /// Number of top-level user data entries.
        count: usize,
    },
    /// Local user data was carried because the caller opted in.
    UserDataIncluded {
        /// Number of top-level user data entries.
        count: usize,
    },
    /// `patches/` was found; the runtime is taken from components instead.
    PatchesNotModelled {
        /// Number of patch files seen.
        count: usize,
    },
    /// A launcher-managed directory was found and ignored.
    LauncherStateNotModelled {
        /// Directory name.
        path: String,
        /// Number of files below it, capped by the reader.
        count: usize,
    },
    /// Both game directory spellings exist.
    BothGameDirectories {
        /// One that was used.
        used: &'static str,
        /// One that was ignored.
        ignored: &'static str,
    },
    /// Settings that only make sense inside Prism.
    InstanceSettingsNotModelled {
        /// Setting keys that were found.
        keys: Vec<String>,
    },
    /// The instance is not a modern `OneSix` instance.
    NonOneSixInstance {
        /// `InstanceType` value.
        value: String,
    },
    /// The notes text was longer than the manifest limit.
    DescriptionTruncated {
        /// Original length in bytes.
        original: usize,
        /// Kept length in bytes.
        kept: usize,
    },
    /// A portable file had no bytes and was left out.
    EmptyFileSkipped {
        /// Instance-relative path.
        path: String,
    },
    /// The archive has no pack version, so the import uses `0.0.0`.
    NoPackVersion,
    /// A component is disabled, so it does not contribute to the runtime.
    DisabledComponent {
        /// Component uid.
        uid: String,
    },
    /// A top-level entry the importer does not understand.
    IgnoredPath {
        /// Path as it appeared in the instance.
        path: String,
        /// Why it was ignored.
        reason: IgnoreReason,
    },
}

impl fmt::Display for PrismWarning {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownComponent { uid, version } if version.is_empty() => write!(
                formatter,
                "component `{uid}` is not a game or loader pin and is preserved in the diagnostics only"
            ),
            Self::UnknownComponent { uid, version } => write!(
                formatter,
                "component `{uid}` {version} is not a game or loader pin and is preserved in the diagnostics only"
            ),
            Self::UserDataExcluded { count } => write!(
                formatter,
                "{count} local user data entr{} were left out; enable user data import if you really need them",
                if *count == 1 { "y" } else { "ies" }
            ),
            Self::UserDataIncluded { count } => write!(
                formatter,
                "{count} local user data entr{} were included because user data import is enabled",
                if *count == 1 { "y" } else { "ies" }
            ),
            Self::PatchesNotModelled { count } => write!(
                formatter,
                "{count} file(s) under `patches/` are not modelled; the runtime comes from the component list instead"
            ),
            Self::LauncherStateNotModelled { path, count } => write!(
                formatter,
                "`{path}/` contains {count} launcher-managed file(s) and was not imported"
            ),
            Self::BothGameDirectories { used, ignored } => write!(
                formatter,
                "both `{used}/` and `{ignored}/` exist; using `{used}/` and ignoring `{ignored}/`"
            ),
            Self::InstanceSettingsNotModelled { keys } => write!(
                formatter,
                "instance settings {} are specific to Prism and are not part of the pack model",
                keys.join(", ")
            ),
            Self::NonOneSixInstance { value } => write!(
                formatter,
                "instance type `{value}` is not `OneSix`; content was imported but the components may describe a legacy instance"
            ),
            Self::DescriptionTruncated { original, kept } => write!(
                formatter,
                "instance notes are {original} bytes and were truncated to {kept} bytes for the pack description"
            ),
            Self::EmptyFileSkipped { path } => {
                write!(formatter, "`{path}` is empty and was skipped")
            }
            Self::NoPackVersion => formatter.write_str(
                "a Prism instance archive has no pack version; the imported pack uses 0.0.0",
            ),
            Self::DisabledComponent { uid } => write!(
                formatter,
                "component `{uid}` is disabled and does not contribute to the runtime"
            ),
            Self::IgnoredPath { path, reason } => {
                write!(formatter, "`{path}` was ignored ({reason})")
            }
        }
    }
}

/// Structured result of an import.
#[derive(Clone, Debug)]
pub struct PrismImport {
    /// The normalized pack, identical to what the trait returns.
    pub pack: NormalizedPack,
    /// Everything the pack model could not hold.
    pub diagnostics: ImportDiagnostics,
}

/// Everything the pack model could not hold.
#[derive(Clone, Debug, Default)]
pub struct ImportDiagnostics {
    /// Game directory that was read.
    pub game_dir: Option<GameDirectory>,
    /// Every component, mapped or not.
    pub components: Vec<ComponentInfo>,
    /// Components that are not part of the supported runtime.
    pub unknown_components: Vec<ComponentInfo>,
    /// Parsed `instance.cfg`.
    pub instance: InstanceSettings,
    /// Paths that were deliberately not imported.
    pub ignored: Vec<IgnoredEntry>,
    /// Paths from `ignored` that cannot travel in a portable pack.
    pub non_portable_paths: Vec<String>,
    /// `patches/` file names that Prism would apply itself.
    pub patches: Vec<String>,
    /// Typed warnings, also rendered into [`NormalizedPack::warnings`].
    pub warnings: Vec<PrismWarning>,
}

impl ImportDiagnostics {
    /// Records an ignored path in both the typed list and the portability report.
    pub(crate) fn ignore(&mut self, path: impl Into<String>, reason: IgnoreReason) {
        let entry = IgnoredEntry::new(path, reason);
        if !entry.reason.is_portable() {
            self.non_portable_paths.push(entry.path.clone());
        }
        if entry.reason == IgnoreReason::UnknownTopLevel {
            self.warn(PrismWarning::IgnoredPath {
                path: entry.path.clone(),
                reason: entry.reason,
            });
        }
        self.ignored.push(entry);
    }

    /// Adds a typed warning.
    pub(crate) fn warn(&mut self, warning: PrismWarning) {
        self.warnings.push(warning);
    }
}
