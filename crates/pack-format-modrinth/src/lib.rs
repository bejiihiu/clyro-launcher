//! Modrinth `.mrpack` format.
//!
//! Detection, import and export for the ZIP format Modrinth uses for modpacks.
//! Import maps `modrinth.index.json` into the normalized `pack-core` model and
//! produces a **draft** lock: the archive only carries SHA-1/SHA-512, while our
//! final lock needs SHA-256, which can only be computed after the files are
//! downloaded. Finalization lives in `pack-core` and turns that draft into a final
//! lock once the downloader has the digests.
//!
//! Import never fetches the network and never calls the Modrinth API. Export
//! requires a final lock, writes a deterministic ZIP and reports everything the
//! format cannot carry instead of dropping it silently.
//!
//! ```
//! use pack_format_api::{FormatKind, PackImporter};
//! use pack_format_modrinth::ModrinthImporter;
//!
//! let importer = ModrinthImporter::new();
//! assert_eq!(importer.format(), FormatKind::Modrinth);
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod detect;
mod export;
mod import;
mod index;
mod mapping;

use async_trait::async_trait;
use pack_format_api::{
    DetectionResult, ExportArtifact, ExportOptions, FormatCapabilities, FormatError, FormatKind,
    ImportInput, NormalizedPack, PackExporter, PackImporter, ResolvedPack,
};

/// File name of the index at the archive root.
pub use index::INDEX_FILE;

/// Override directory applied everywhere.
pub const COMMON_OVERRIDES_DIR: &str = "overrides";
/// Override directory layered on for clients.
pub const CLIENT_OVERRIDES_DIR: &str = "client-overrides";
/// Override directory layered on for servers.
pub const SERVER_OVERRIDES_DIR: &str = "server-overrides";
/// Conventional extension for a Modrinth pack archive.
pub const ARCHIVE_EXTENSION: &str = ".mrpack";

/// Reader for the Modrinth format.
#[derive(Clone, Copy, Debug, Default)]
pub struct ModrinthImporter;

impl ModrinthImporter {
    /// Builds a Modrinth importer.
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl PackImporter for ModrinthImporter {
    fn format(&self) -> FormatKind {
        FormatKind::Modrinth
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
        let input = input.clone();
        tokio::task::spawn_blocking(move || import::import_blocking(&input))
            .await
            .map_err(|error| FormatError::Task {
                detail: error.to_string(),
            })?
    }
}

/// Writer for the Modrinth format.
#[derive(Clone, Copy, Debug, Default)]
pub struct ModrinthExporter;

impl ModrinthExporter {
    /// Builds a Modrinth exporter.
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl PackExporter for ModrinthExporter {
    fn format(&self) -> FormatKind {
        FormatKind::Modrinth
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
        tokio::task::spawn_blocking(move || export::export_blocking(&pack, options))
            .await
            .map_err(|error| FormatError::Task {
                detail: error.to_string(),
            })?
    }
}
