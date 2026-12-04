//! Loss reporting and export options.
//!
//! Every export starts by building this report. Nothing is allowed to disappear
//! silently: an entry names the level, the affected path or field, and the reason.
//! The worst entry drives the aggregate, and the aggregate drives policy: strict
//! exports fail on approximate or worse, and genuinely unrepresentable content
//! fails even in permissive mode.

use std::fmt;
use std::path::PathBuf;

use pack_core::Environment;

use crate::error::{FormatError, FormatKind};

/// How faithfully a piece of the pack survives an export.
///
/// The order is the severity order used by [`LossReport::level`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LossLevel {
    /// Carried through byte for byte or field for field.
    Exact,
    /// Represented differently but with the same meaning.
    Equivalent,
    /// Represented with a real but acceptable approximation.
    Approximate,
    /// The target format cannot express this at all.
    Unsupported,
    /// The target platform does not allow distributing this content.
    DistributionBlocked,
    /// The export is possible only after an explicit user choice.
    NeedsUserDecision,
}

impl LossLevel {
    /// Stable lowercase token.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::Equivalent => "equivalent",
            Self::Approximate => "approximate",
            Self::Unsupported => "unsupported",
            Self::DistributionBlocked => "distribution_blocked",
            Self::NeedsUserDecision => "needs_user_decision",
        }
    }

    /// True for levels that actually lose information.
    pub const fn is_loss(self) -> bool {
        matches!(
            self,
            Self::Approximate
                | Self::Unsupported
                | Self::DistributionBlocked
                | Self::NeedsUserDecision
        )
    }

    /// True when no export can safely continue at this level.
    pub const fn is_blocking(self) -> bool {
        matches!(self, Self::Unsupported | Self::DistributionBlocked)
    }
}

impl fmt::Display for LossLevel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One affected piece of the pack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LossEntry {
    /// Severity of this entry.
    pub level: LossLevel,
    /// File or artifact path, when the loss is about content.
    pub path: Option<String>,
    /// Model field, when the loss is about metadata or a rule.
    pub field: Option<String>,
    /// Why the target cannot carry it, in user-facing English.
    pub reason: String,
}

impl LossEntry {
    /// Entry about an artifact or override path.
    pub fn path(level: LossLevel, path: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            level,
            path: Some(path.into()),
            field: None,
            reason: reason.into(),
        }
    }

    /// Entry about a model field or format option.
    pub fn field(level: LossLevel, field: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            level,
            path: None,
            field: Some(field.into()),
            reason: reason.into(),
        }
    }

    /// Entry that concerns the whole pack.
    pub fn general(level: LossLevel, reason: impl Into<String>) -> Self {
        Self {
            level,
            path: None,
            field: None,
            reason: reason.into(),
        }
    }
}

/// Every compromise an export had to make.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LossReport {
    entries: Vec<LossEntry>,
}

impl LossReport {
    /// Empty report, which means a lossless export.
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends one entry.
    pub fn push(&mut self, entry: LossEntry) {
        self.entries.push(entry);
    }

    /// Appends every entry from another report.
    pub fn extend(&mut self, other: LossReport) {
        self.entries.extend(other.entries);
    }

    /// Records one entry and returns `self`, for builder-style exporters.
    pub fn with(mut self, entry: LossEntry) -> Self {
        self.push(entry);
        self
    }

    /// All entries, in insertion order.
    pub fn entries(&self) -> &[LossEntry] {
        &self.entries
    }

    /// True when nothing was recorded.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Worst level present, or [`LossLevel::Exact`] when empty.
    pub fn level(&self) -> LossLevel {
        self.entries
            .iter()
            .map(|entry| entry.level)
            .max()
            .unwrap_or(LossLevel::Exact)
    }

    /// True when some information was dropped or approximated.
    pub fn is_loss(&self) -> bool {
        self.level().is_loss()
    }

    /// True when the export cannot continue safely at all.
    pub fn is_blocking(&self) -> bool {
        self.entries.iter().any(|entry| entry.level.is_blocking())
    }

    /// Number of entries at exactly `level`.
    pub fn count(&self, level: LossLevel) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.level == level)
            .count()
    }

    /// One-line summary for errors and status badges.
    pub fn summary(&self) -> String {
        if self.entries.is_empty() {
            return "lossless".to_owned();
        }
        format!(
            "{} issue(s), worst level {}",
            self.entries.len(),
            self.level()
        )
    }

    /// Applies export policy: blocking levels always fail, and `fail_on_loss`
    /// additionally rejects approximate and user-decision levels.
    pub fn enforce(&self, options: &ExportOptions) -> Result<(), FormatError> {
        if self.is_blocking() || (options.fail_on_loss && self.is_loss()) {
            return Err(FormatError::LossExceeded {
                summary: self.summary(),
                report: self.clone(),
            });
        }
        Ok(())
    }
}

/// Which environment the exported pack should serve.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TargetSide {
    /// Keep both client and server content.
    #[default]
    Both,
    /// Client-only export.
    Client,
    /// Server-only export.
    Server,
}

impl TargetSide {
    /// True when `environment` is part of this target.
    pub const fn includes(self, environment: Environment) -> bool {
        match self {
            Self::Both => true,
            Self::Client => matches!(environment, Environment::Client),
            Self::Server => matches!(environment, Environment::Server),
        }
    }

    /// The concrete environment, or `None` for [`TargetSide::Both`].
    pub const fn environment(self) -> Option<Environment> {
        match self {
            Self::Both => None,
            Self::Client => Some(Environment::Client),
            Self::Server => Some(Environment::Server),
        }
    }

    /// Stable token.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Both => "both",
            Self::Client => "client",
            Self::Server => "server",
        }
    }
}

/// Where an exporter should put the result.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ExportDestination {
    /// Return archive bytes in memory.
    #[default]
    Bytes,
    /// Write an unpacked pack into this directory.
    Directory(PathBuf),
}

/// Caller knobs shared by every exporter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportOptions {
    /// Reject the export when the target loses or approximates anything.
    pub fail_on_loss: bool,
    /// Include files carried inside the pack.
    pub include_embedded: bool,
    /// Side the export should serve.
    pub target_side: TargetSide,
    /// Archive bytes or an unpacked directory.
    pub destination: ExportDestination,
    /// Write `releases/<version>.json` when the lock has release metadata.
    pub include_release_metadata: bool,
    /// Allow writing into a non-empty directory. Off by default so a stale file
    /// can never survive into a published pack.
    pub allow_existing_directory: bool,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            fail_on_loss: false,
            include_embedded: true,
            target_side: TargetSide::Both,
            destination: ExportDestination::Bytes,
            include_release_metadata: true,
            allow_existing_directory: false,
        }
    }
}

impl ExportOptions {
    /// Strict export into memory.
    pub fn strict() -> Self {
        Self {
            fail_on_loss: true,
            ..Self::default()
        }
    }

    /// Writes an unpacked directory instead of an archive.
    pub fn into_directory(mut self, path: impl Into<PathBuf>) -> Self {
        self.destination = ExportDestination::Directory(path.into());
        self
    }
}

/// Where the exporter put the result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExportLocation {
    /// A self-contained archive.
    Bytes(Vec<u8>),
    /// An unpacked pack directory.
    Directory(PathBuf),
}

impl ExportLocation {
    /// The bytes, when this is an in-memory export.
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(bytes) => Some(bytes),
            Self::Directory(_) => None,
        }
    }

    /// The directory, when this is an unpacked export.
    pub fn as_directory(&self) -> Option<&PathBuf> {
        match self {
            Self::Directory(path) => Some(path),
            Self::Bytes(_) => None,
        }
    }
}

/// What an exporter produced.
#[derive(Clone, Debug)]
pub struct ExportArtifact {
    /// Format that was written.
    pub format: FormatKind,
    /// Archive bytes or directory path.
    pub location: ExportLocation,
    /// Everything the export could not carry exactly.
    pub loss_report: LossReport,
    /// Non-fatal notes that are not losses.
    pub warnings: Vec<String>,
}

impl ExportArtifact {
    /// Convenience constructor.
    pub fn new(
        format: FormatKind,
        location: ExportLocation,
        loss_report: LossReport,
        warnings: Vec<String>,
    ) -> Self {
        Self {
            format,
            location,
            loss_report,
            warnings,
        }
    }

    /// True when the export had no compromises at all.
    pub fn is_lossless(&self) -> bool {
        !self.loss_report.is_loss()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_aggregates_to_the_worst_level() {
        let report = LossReport::new()
            .with(LossEntry::path(LossLevel::Exact, "mods/a.jar", "copied"))
            .with(LossEntry::field(
                LossLevel::Equivalent,
                "channels",
                "channels become git tags",
            ));
        assert_eq!(report.level(), LossLevel::Equivalent);
        assert!(!report.is_loss(), "equivalent is not a loss");
        assert!(!report.is_blocking());

        let report = report.with(LossEntry::path(
            LossLevel::Approximate,
            "options.txt",
            "key bindings are host specific",
        ));
        assert_eq!(report.level(), LossLevel::Approximate);
        assert!(report.is_loss());
        assert_eq!(report.count(LossLevel::Exact), 1);
    }

    #[test]
    fn empty_report_is_exact() {
        let report = LossReport::new();
        assert_eq!(report.level(), LossLevel::Exact);
        assert_eq!(report.summary(), "lossless");
        assert!(report.enforce(&ExportOptions::default()).is_ok());
    }

    #[test]
    fn fail_on_loss_rejects_approximate_but_not_equivalent() {
        let equivalent = LossReport::new().with(LossEntry::general(
            LossLevel::Equivalent,
            "representable with another name",
        ));
        assert!(equivalent.enforce(&ExportOptions::strict()).is_ok());

        let approximate =
            LossReport::new().with(LossEntry::general(LossLevel::Approximate, "close enough"));
        let error = approximate
            .enforce(&ExportOptions::strict())
            .expect_err("strict rejects approximate");
        assert_eq!(error.code(), "loss_exceeded");
        assert!(approximate.enforce(&ExportOptions::default()).is_ok());
    }

    #[test]
    fn blocking_levels_fail_even_in_permissive_mode() {
        let report = LossReport::new().with(LossEntry::general(
            LossLevel::DistributionBlocked,
            "author disabled third-party downloads",
        ));
        assert!(report.enforce(&ExportOptions::default()).is_err());
        assert_eq!(
            report
                .enforce(&ExportOptions::default())
                .expect_err("blocked")
                .code(),
            "loss_exceeded"
        );
    }

    #[test]
    fn target_side_maps_to_an_environment() {
        assert!(TargetSide::Both.includes(Environment::Server));
        assert!(!TargetSide::Client.includes(Environment::Server));
        assert_eq!(TargetSide::Server.environment(), Some(Environment::Server));
        assert_eq!(TargetSide::Both.environment(), None);
    }
}
