//! Importer/exporter contracts shared by every modpack format.
//!
//! Formats translate between their wire representation and the normalized
//! `pack-core` model. They never own HTTP, storage or installation logic; the
//! caller wires those in.
//!
//! The flow is always the same:
//!
//! 1. [`PackImporter::detect`] reads structural markers and returns a
//!    [`DetectionResult`] with evidence. File names alone are never enough.
//! 2. [`PackImporter::import`] produces a [`NormalizedPack`]: parsed documents,
//!    real override files on disk, embedded content, warnings and provenance.
//! 3. [`PackExporter::capabilities`] says what the target format can express.
//! 4. [`PackExporter::export`] builds a [`LossReport`] first, enforces the
//!    caller's policy, then writes an archive or directory.
//!
//! The error type is shared on purpose. Formats are adapters over one model, and a
//! caller that catches a failure wants to know whether the input was unreadable,
//! hostile, unrecognized, or merely unrepresentable, not which crate produced it.
//!
//! ```
//! use pack_format_api::{DetectionEvidence, DetectionResult, FormatKind};
//!
//! let result = DetectionResult::scored(
//!     FormatKind::Native,
//!     vec![DetectionEvidence::new("marker.manifest", "pack.toml at root", 100)],
//! );
//! assert!(result.is_confident());
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod capabilities;
pub mod content;
pub mod detect;
pub mod error;
pub mod input;
pub mod loss;
pub mod model;
pub mod traits;

pub use capabilities::{
    Capability, FormatCapabilities, OverrideSupport, ProviderSourceSupport, SideRuleSupport,
};
pub use content::{read_override_tree, read_override_tree_async};
pub use detect::{DetectionEvidence, DetectionResult};
pub use error::{FormatError, FormatKind};
pub use input::{ImportInput, ImportOrigin, OriginKind};
pub use loss::{
    ExportArtifact, ExportDestination, ExportLocation, ExportOptions, LossEntry, LossLevel,
    LossReport, TargetSide,
};
pub use model::{
    EmbeddedFile, NormalizedPack, OverrideTree, OverrideTrees, PackFile, Provenance, ResolvedPack,
};
pub use pack_core::{LockStage, finalize_lock};
pub use pack_security::ArchiveLimits;
pub use traits::{PackExporter, PackImporter};
