//! The two traits every format adapter implements.
//!
//! Both are `async-trait` so the registry can hold `Box<dyn PackImporter>` and call
//! them from an install pipeline without knowing the concrete format. Detection is
//! separate from import on purpose: the UI needs to show a format and confidence
//! before it asks the user to confirm anything, and an orchestrator needs to pick
//! the right adapter before reading the whole archive.

use async_trait::async_trait;

use crate::capabilities::FormatCapabilities;
use crate::detect::DetectionResult;
use crate::error::{FormatError, FormatKind};
use crate::input::ImportInput;
use crate::loss::{ExportArtifact, ExportOptions};
use crate::model::{NormalizedPack, ResolvedPack};

/// Reads one external format into the normalized model.
#[async_trait]
pub trait PackImporter: Send + Sync {
    /// Format this adapter handles.
    fn format(&self) -> FormatKind;

    /// Checks structural markers and reports what it found.
    ///
    /// Never classify by file name alone. The result must carry enough evidence
    /// for a caller to show why the classification was made, and must return
    /// [`FormatKind::Unknown`] when the markers are absent or ambiguous.
    async fn detect(&self, input: &ImportInput) -> Result<DetectionResult, FormatError>;

    /// Reads the input into the normalized model.
    ///
    /// Implementations must validate paths, sizes and hashes, must not execute
    /// anything the pack contains, and must not fetch the network.
    async fn import(&self, input: &ImportInput) -> Result<NormalizedPack, FormatError>;
}

/// Writes the normalized model into one external format.
#[async_trait]
pub trait PackExporter: Send + Sync {
    /// Format this adapter writes.
    fn format(&self) -> FormatKind;

    /// What this format can express.
    async fn capabilities(&self) -> FormatCapabilities;

    /// Writes `pack` according to `options`.
    ///
    /// The returned artifact always carries a loss report. An exporter must apply
    /// [`crate::loss::LossReport::enforce`] before writing anything, so a strict
    /// export never leaves a partial target behind.
    async fn export(
        &self,
        pack: &ResolvedPack,
        options: ExportOptions,
    ) -> Result<ExportArtifact, FormatError>;
}
