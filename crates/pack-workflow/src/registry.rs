//! Format detection and importer/exporter lookup.
//!
//! Detection is deliberately not a filename table. Every registered adapter runs
//! its own structural probe over the same [`ImportInput`], the registry keeps all
//! of the evidence, and a caller either gets a confident winner or a typed
//! ambiguity. That is the only design that does not duplicate archive reading or
//! drift from each adapter's own validation rules.
//!
//! ```
//! use pack_workflow::registry::ImporterRegistry;
//!
//! let registry = ImporterRegistry::new();
//! assert!(registry.len() >= 5);
//! ```

use std::sync::Arc;

use pack_format_api::{
    DetectionEvidence, DetectionResult, FormatKind, ImportInput, NormalizedPack, PackExporter,
    PackImporter,
};
use pack_format_curseforge::CurseForgeExporter;
use pack_format_modrinth::ModrinthExporter;
use pack_format_native::NativeExporter;
use pack_format_packwiz::PackwizExporter;
use pack_format_prism::PrismExporter;

use crate::error::WorkflowError;

/// The winner of [`ImporterRegistry::import_best`].
#[derive(Clone, Debug)]
pub struct BestImport {
    /// Format the registry selected.
    pub format: FormatKind,
    /// Evidence of the winning probe.
    pub detection: DetectionResult,
    /// Every probe result, including the losing ones.
    pub detections: Vec<DetectionResult>,
    /// The imported normalized pack.
    pub pack: NormalizedPack,
}

/// Adapters that can read external pack formats.
///
/// Registration order is stable and is the order probes run in, which keeps
/// evidence lists deterministic.
#[derive(Clone, Default)]
pub struct ImporterRegistry {
    importers: Vec<Arc<dyn PackImporter>>,
}

impl ImporterRegistry {
    /// Registers the five formats this build supports.
    pub fn new() -> Self {
        Self {
            importers: vec![
                Arc::new(pack_format_native::NativeImporter::new()),
                Arc::new(pack_format_modrinth::ModrinthImporter::new()),
                Arc::new(pack_format_curseforge::CurseForgeImporter::new()),
                Arc::new(pack_format_prism::PrismImporter::new()),
                Arc::new(pack_format_packwiz::PackwizImporter::new()),
            ],
        }
    }

    /// Adds one adapter. A duplicate format is rejected.
    pub fn register(&mut self, importer: Arc<dyn PackImporter>) -> Result<(), WorkflowError> {
        let format = importer.format();
        if self.importers.iter().any(|item| item.format() == format) {
            return Err(WorkflowError::InvalidInput {
                detail: format!("an importer for `{format}` is already registered"),
            });
        }
        self.importers.push(importer);
        Ok(())
    }

    /// Number of registered adapters.
    pub fn len(&self) -> usize {
        self.importers.len()
    }

    /// True when no adapter is registered.
    pub fn is_empty(&self) -> bool {
        self.importers.is_empty()
    }

    /// Registered formats in registration order.
    pub fn formats(&self) -> impl Iterator<Item = FormatKind> + '_ {
        self.importers.iter().map(|importer| importer.format())
    }

    /// Looks up the adapter for one format.
    pub fn importer(&self, format: FormatKind) -> Option<&Arc<dyn PackImporter>> {
        self.importers
            .iter()
            .find(|importer| importer.format() == format)
    }

    /// Runs every structural probe.
    ///
    /// A probe that fails is recorded as neutral evidence instead of aborting the
    /// whole detection: an `.mrpack` adapater failing to read a directory is not
    /// a reason to stop a native directory probe. The returned list is always in
    /// registration order.
    pub async fn detect(&self, input: &ImportInput) -> Vec<DetectionResult> {
        let mut results = Vec::with_capacity(self.importers.len());
        for importer in &self.importers {
            let format = importer.format();
            match importer.detect(input).await {
                Ok(mut result) => {
                    if result.format != format && result.format != FormatKind::Unknown {
                        result.evidence.push(DetectionEvidence::neutral(
                            "probe.mismatch",
                            format!(
                                "the {format} adapter reported a different format: {}",
                                result.format
                            ),
                        ));
                        result.format = FormatKind::Unknown;
                    }
                    results.push(result);
                }
                Err(error) => {
                    results.push(DetectionResult::unknown(vec![DetectionEvidence::neutral(
                        "probe.error",
                        format!("the {format} probe failed: {error}"),
                    )]))
                }
            }
        }
        results
    }

    /// Detects and imports with the highest-confidence unambiguous adapter.
    ///
    /// A tie at the top is a [`WorkflowError::AmbiguousFormat`] rather than a
    /// coin flip. The caller can show the evidence and ask the user to pick one.
    pub async fn import_best(&self, input: &ImportInput) -> Result<BestImport, WorkflowError> {
        let detections = self.detect(input).await;
        let mut ranked: Vec<(usize, f32)> = detections
            .iter()
            .enumerate()
            .filter(|(_, result)| result.format.is_known() && result.confidence > 0.0)
            .map(|(index, result)| (index, result.confidence))
            .collect();
        ranked.sort_by(|left, right| {
            right
                .1
                .partial_cmp(&left.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| left.0.cmp(&right.0))
        });

        let Some((best_index, best_confidence)) = ranked.first().copied() else {
            return Err(WorkflowError::UnrecognizedFormat {
                detail: summarize(&detections),
            });
        };
        let best = &detections[best_index];
        if !best.is_confident() {
            return Err(WorkflowError::UnrecognizedFormat {
                detail: format!(
                    "best match {} has only {:.0}% confidence",
                    best.format,
                    best.confidence * 100.0
                ),
            });
        }
        if let Some((_, second_confidence)) = ranked.get(1)
            && *second_confidence >= best_confidence - 1e-6
        {
            let candidates = ranked
                .iter()
                .filter(|(_, confidence)| (confidence - best_confidence).abs() <= 1e-6)
                .map(|(index, _)| detections[*index].format)
                .collect::<Vec<_>>();
            return Err(WorkflowError::AmbiguousFormat {
                candidates: candidates.iter().map(|kind| kind.to_string()).collect(),
            });
        }

        let importer =
            self.importer(best.format)
                .ok_or_else(|| WorkflowError::UnregisteredFormat {
                    format: best.format.to_string(),
                })?;
        let pack = importer.import(input).await?;
        Ok(BestImport {
            format: best.format,
            detection: best.clone(),
            detections,
            pack,
        })
    }
}

impl std::fmt::Debug for ImporterRegistry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ImporterRegistry")
            .field("formats", &self.formats().collect::<Vec<_>>())
            .finish()
    }
}

/// Importers plus exporters for every supported format.
///
/// The UI and the publish layer only need one handle that can answer "who reads
/// this?" and "who writes this?", so the registry owns both halves.
pub struct FormatRegistry {
    importers: ImporterRegistry,
    exporters: Vec<Arc<dyn PackExporter>>,
}

impl Default for FormatRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatRegistry {
    /// Registers all five importers and exporters.
    pub fn new() -> Self {
        let mut exporters: Vec<Arc<dyn PackExporter>> = vec![
            Arc::new(NativeExporter::new()),
            Arc::new(ModrinthExporter::new()),
            Arc::new(CurseForgeExporter::new()),
            Arc::new(PrismExporter::new()),
            Arc::new(PackwizExporter::new()),
        ];
        exporters.sort_by_key(|exporter| exporter.format().as_str());
        Self {
            importers: ImporterRegistry::new(),
            exporters,
        }
    }

    /// Read-side adapters.
    pub fn importers(&self) -> &ImporterRegistry {
        &self.importers
    }

    /// Write-side adapters in stable format order.
    pub fn exporters(&self) -> impl Iterator<Item = &Arc<dyn PackExporter>> {
        self.exporters.iter()
    }

    /// Looks up an exporter by format.
    pub fn exporter(&self, format: FormatKind) -> Option<&Arc<dyn PackExporter>> {
        self.exporters
            .iter()
            .find(|exporter| exporter.format() == format)
    }

    /// Runs every structural probe.
    pub async fn detect(&self, input: &ImportInput) -> Vec<DetectionResult> {
        self.importers.detect(input).await
    }

    /// Detects and imports with the best unambiguous adapter.
    pub async fn import_best(&self, input: &ImportInput) -> Result<BestImport, WorkflowError> {
        self.importers.import_best(input).await
    }

    /// Every format this build reads and writes.
    pub fn formats(&self) -> Vec<FormatKind> {
        self.importers.formats().collect()
    }
}

impl std::fmt::Debug for FormatRegistry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FormatRegistry")
            .field("importers", &self.importers)
            .field(
                "exporters",
                &self
                    .exporters
                    .iter()
                    .map(|exporter| exporter.format())
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

fn summarize(detections: &[DetectionResult]) -> String {
    if detections.is_empty() {
        return "no adapters are registered".to_owned();
    }
    detections
        .iter()
        .map(|result| format!("{} {:.0}%", result.format, result.confidence * 100.0))
        .collect::<Vec<_>>()
        .join(", ")
}
