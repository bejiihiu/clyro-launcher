//! CurseForge modpack format.
//!
//! Detection, import and export for the ZIP layout CurseForge uses: a root
//! `manifest.json` whose `manifestType` is `minecraftModpack`, plus an `overrides/`
//! tree.
//!
//! The important difference from `.mrpack` is that `files[]` names files only by
//! numeric `projectID`/`fileID`. There is no URL, file name, size or hash. Import
//! therefore produces a **draft** lock whose artifacts carry
//! [`pack_core::ArtifactSource::CurseForge`] and stay unresolved until the provider
//! layer fills in the real target, size and digests. This crate never fetches the
//! network and never invents a download URL or hash.
//!
//! Export requires a **final** lock. Only artifacts that already carry CurseForge
//! ids become `files[]`; locally available bytes can travel as overrides when the
//! caller allows redistribution; everything else is reported through the loss
//! report.
//!
//! ```
//! use pack_format_api::{FormatKind, PackImporter};
//! use pack_format_curseforge::CurseForgeImporter;
//!
//! let importer = CurseForgeImporter::new();
//! assert_eq!(importer.format(), FormatKind::CurseForge);
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod detect;
mod export;
mod import;
mod manifest;
mod mapping;

use async_trait::async_trait;
use pack_format_api::{
    DetectionResult, ExportArtifact, ExportOptions, FormatCapabilities, FormatError, FormatKind,
    ImportInput, NormalizedPack, PackExporter, PackImporter, ResolvedPack,
};

/// Default override directory name.
pub use manifest::DEFAULT_OVERRIDES_DIR;
/// Manifest file name at the archive root.
pub use manifest::MANIFEST_FILE;
/// Required value of `manifestType`.
pub use manifest::MANIFEST_TYPE;
/// Only manifest version this build reads and writes.
pub use manifest::SUPPORTED_MANIFEST_VERSION;

/// Reader for the CurseForge format.
#[derive(Clone, Copy, Debug, Default)]
pub struct CurseForgeImporter;

impl CurseForgeImporter {
    /// Builds a CurseForge importer.
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl PackImporter for CurseForgeImporter {
    fn format(&self) -> FormatKind {
        FormatKind::CurseForge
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

/// Writer for the CurseForge format.
#[derive(Clone, Copy, Debug, Default)]
pub struct CurseForgeExporter;

impl CurseForgeExporter {
    /// Builds a CurseForge exporter.
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl PackExporter for CurseForgeExporter {
    fn format(&self) -> FormatKind {
        FormatKind::CurseForge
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
