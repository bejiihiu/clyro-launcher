//! Native pack format.
//!
//! Reads and writes the launcher's own `pack.toml` + archive layout, including
//! schema version checks and lossless round-tripping of the normalized model.
//!
//! Layout written by the exporter:
//!
//! ```text
//! pack.toml
//! pack.lock.json
//! README.md
//! overrides/{common,client,server}/...
//! files/...
//! releases/<version>.json     (when the lock has release metadata)
//! ```
//!
//! ZIP entries are written in a fixed order with a fixed timestamp and mode, so two
//! exports of the same pack are byte-identical. Import never executes anything and
//! never touches the network; archives go through the `pack-security` gate before a
//! single byte is extracted.
//!
//! Errors use the shared [`pack_format_api::FormatError`] on purpose: formats are
//! adapters over one model, and callers should not have to know which adapter
//! produced an "archive is hostile" or "not a pack" failure.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod detect;
mod export;
mod import;

use async_trait::async_trait;
use pack_format_api::{
    DetectionResult, ExportArtifact, ExportOptions, FormatCapabilities, FormatError, FormatKind,
    ImportInput, NormalizedPack, PackExporter, PackImporter, ResolvedPack,
};

/// Manifest file name at the pack root.
pub const MANIFEST_FILE: &str = "pack.toml";
/// Lock file name at the pack root.
pub const LOCK_FILE: &str = "pack.lock.json";
/// Readme written next to the manifest.
pub const README_FILE: &str = "README.md";
/// Directory for small repository-owned files.
pub const FILES_DIR: &str = "files";
/// Directory for immutable release metadata.
pub const RELEASES_DIR: &str = "releases";
/// Conventional extension for a native pack archive.
pub const ARCHIVE_EXTENSION: &str = ".lpack";

/// Largest manifest or lock accepted from an input. Real documents are kilobytes;
/// the cap stops a hostile archive from making the reader allocate gigabytes.
pub const MAX_DOCUMENT_BYTES: u64 = 8 * 1024 * 1024;

/// Reader for the native format.
#[derive(Clone, Copy, Debug, Default)]
pub struct NativeImporter;

impl NativeImporter {
    /// Builds a native importer.
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl PackImporter for NativeImporter {
    fn format(&self) -> FormatKind {
        FormatKind::Native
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

/// Writer for the native format.
#[derive(Clone, Copy, Debug, Default)]
pub struct NativeExporter;

impl NativeExporter {
    /// Builds a native exporter.
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl PackExporter for NativeExporter {
    fn format(&self) -> FormatKind {
        FormatKind::Native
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
