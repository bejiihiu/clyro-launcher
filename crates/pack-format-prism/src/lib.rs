//! Prism Launcher / MultiMC instance archives.
//!
//! Prism archives are a physical export of one instance, not a declarative modpack
//! format. The layout is a root `instance.cfg` (INI-style settings), a root
//! `mmc-pack.json` (component pins) and a game directory named `minecraft/` (Prism)
//! or `.minecraft/` (older MultiMC exports).
//!
//! Import is network-free. Component uids become the runtime (`net.minecraft` plus
//! one loader component), portable game content becomes final-lock artifacts whose
//! bytes are embedded in the archive, `config/` becomes a common override layer, and
//! local user data (saves, screenshots, logs, crash reports, options, server and
//! account lists) is excluded unless the caller opts in. Unknown components are
//! preserved in a typed diagnostic report instead of being dropped.
//!
//! Export needs a final lock and writes a deterministic ZIP: `instance.cfg`,
//! `mmc-pack.json` and `minecraft/` with every file this crate can actually
//! materialize. Prism has no channels, git history, merge rules or client/server
//! layer model, so all of that is reported through the loss report; artifacts whose
//! bytes are not embedded are blocking losses because a Prism archive cannot
//! reference a download URL.
//!
//! ```
//! use pack_format_api::{FormatKind, PackImporter};
//! use pack_format_prism::PrismImporter;
//!
//! let importer = PrismImporter::new();
//! assert_eq!(importer.format(), FormatKind::Prism);
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod detect;
mod export;
mod import;
mod mapping;
mod report;
mod wire;

use async_trait::async_trait;
use pack_format_api::{
    DetectionResult, ExportArtifact, ExportOptions, FormatCapabilities, FormatError, FormatKind,
    ImportInput, NormalizedPack, PackExporter, PackImporter, ResolvedPack,
};

pub use mapping::{
    GAME_DIR_MULTIMC, GAME_DIR_PRISM, INSTANCE_CFG_FILE, MMC_PACK_FILE, PRISM_FORMAT_VERSION,
};
pub use report::{
    CachedRequirement, ComponentInfo, ComponentRole, GameDirectory, IgnoreReason, IgnoredEntry,
    ImportDiagnostics, InstanceSettings, PrismImport, PrismWarning,
};

/// Knobs that change what an import keeps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PrismImportOptions {
    /// Keep local user data (saves, screenshots, logs, options, server lists).
    ///
    /// Off by default: a Prism archive is often an export of a played instance, and
    /// carrying someone's worlds and account lists into a shared pack is both a
    /// privacy problem and a sync problem.
    pub include_user_data: bool,
}

impl PrismImportOptions {
    /// Default options: pack content only.
    pub const fn new() -> Self {
        Self {
            include_user_data: false,
        }
    }

    /// Keeps local user data as well.
    pub const fn with_user_data(mut self) -> Self {
        self.include_user_data = true;
        self
    }
}

/// Reader for Prism / MultiMC instance archives.
#[derive(Clone, Copy, Debug, Default)]
pub struct PrismImporter {
    options: PrismImportOptions,
}

impl PrismImporter {
    /// Builds an importer with the default options.
    pub const fn new() -> Self {
        Self {
            options: PrismImportOptions::new(),
        }
    }

    /// Builds an importer with explicit options.
    pub const fn with_options(options: PrismImportOptions) -> Self {
        Self { options }
    }

    /// Options this importer was built with.
    pub const fn options(&self) -> PrismImportOptions {
        self.options
    }

    /// Imports and returns the typed diagnostic report next to the pack.
    ///
    /// [`PackImporter::import`] returns only the normalized pack; the warnings land
    /// in [`NormalizedPack::warnings`]. Use this when the caller needs the structured
    /// list of unknown components, ignored paths and parsed instance settings.
    pub async fn import_with_report(
        &self,
        input: &ImportInput,
    ) -> Result<PrismImport, FormatError> {
        let input = input.clone();
        let options = self.options;
        tokio::task::spawn_blocking(move || import::import_blocking(&input, options))
            .await
            .map_err(|error| FormatError::Task {
                detail: error.to_string(),
            })?
    }
}

#[async_trait]
impl PackImporter for PrismImporter {
    fn format(&self) -> FormatKind {
        FormatKind::Prism
    }

    async fn detect(&self, input: &ImportInput) -> Result<DetectionResult, FormatError> {
        let input = input.clone();
        tokio::task::spawn_blocking(move || detect::detect_blocking(&input))
            .await
            .map_err(|error| FormatError::Task {
                detail: error.to_string(),
            })?
    }

    async fn import(&self, input: &ImportInput) -> Result<NormalizedPack, FormatError> {
        Ok(self.import_with_report(input).await?.pack)
    }
}

/// Knobs for writing an instance archive.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PrismExportOptions {
    /// Game directory name to write. Prism uses `minecraft/`; use
    /// [`GameDirectory::DotMinecraft`] for an older MultiMC install.
    pub game_dir: GameDirectory,
}

impl PrismExportOptions {
    /// Prism's layout (`minecraft/`).
    pub const fn new() -> Self {
        Self {
            game_dir: GameDirectory::Minecraft,
        }
    }

    /// Writes the MultiMC `.minecraft/` spelling instead.
    pub const fn with_dot_minecraft(mut self) -> Self {
        self.game_dir = GameDirectory::DotMinecraft;
        self
    }
}

/// Writer for Prism / MultiMC instance archives.
#[derive(Clone, Copy, Debug, Default)]
pub struct PrismExporter {
    options: PrismExportOptions,
}

impl PrismExporter {
    /// Builds a Prism exporter with the default layout.
    pub const fn new() -> Self {
        Self {
            options: PrismExportOptions::new(),
        }
    }

    /// Builds an exporter with explicit options.
    pub const fn with_options(options: PrismExportOptions) -> Self {
        Self { options }
    }

    /// Options this exporter was built with.
    pub const fn options(&self) -> PrismExportOptions {
        self.options
    }
}

#[async_trait]
impl PackExporter for PrismExporter {
    fn format(&self) -> FormatKind {
        FormatKind::Prism
    }

    async fn capabilities(&self) -> FormatCapabilities {
        export::capabilities()
    }

    async fn export(
        &self,
        pack: &ResolvedPack,
        options: ExportOptions,
    ) -> Result<ExportArtifact, FormatError> {
        let pack = pack.clone();
        let prism_options = self.options;
        tokio::task::spawn_blocking(move || export::export_blocking(&pack, options, prism_options))
            .await
            .map_err(|error| FormatError::Task {
                detail: error.to_string(),
            })?
    }
}
