//! Typed, deterministic conflict reporting.
//!
//! Resolution does not stop at the first bad artifact. It collects every problem in a
//! [`ConflictReport`], keeps the artifacts it can use, and lets the installation engine decide
//! whether to abort, repair or ask the user. Two resolves over the same metadata always produce
//! the same report: conflicts are sorted by severity, coordinate and message.
//!
//! - [`ConflictSeverity::Error`] means the result would not launch (no download URL, missing
//!   native, no hash provenance).
//! - [`ConflictSeverity::Warning`] means something was adjusted (a duplicate version was dropped,
//!   a native was denied by rules).
//! - [`ConflictSeverity::Info`] is reserved for harmless observations.

use std::fmt;

use crate::maven::MavenCoordinate;

/// How much a conflict matters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ConflictSeverity {
    /// Resolution can continue and the result can launch.
    Info,
    /// Resolution adjusted something but the result is usable.
    Warning,
    /// The result is not installable or not launchable as-is.
    Error,
}

impl ConflictSeverity {
    /// Stable text form for logs and UI.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

impl fmt::Display for ConflictSeverity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The concrete problem found while resolving.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConflictKind {
    /// Two artifacts occupy one classpath slot (`group:artifact:classifier@ext`) with different
    /// versions, URLs or hashes. The first one in child-first order was kept.
    DuplicateCoordinate {
        /// Artifact that stayed in the result.
        kept: MavenCoordinate,
        /// Artifact that was dropped.
        dropped: MavenCoordinate,
        /// Kept URL, when it has one.
        kept_url: Option<String>,
        /// Dropped URL, when it has one.
        dropped_url: Option<String>,
        /// Kept digests as `algorithm:hex`.
        kept_hashes: Vec<String>,
        /// Dropped digests as `algorithm:hex`.
        dropped_hashes: Vec<String>,
    },
    /// A library has no usable download: no URL, no embedded location or no digest.
    MissingArtifact {
        /// Coordinate, or `None` for the client jar.
        coordinate: Option<MavenCoordinate>,
        /// Why it cannot be used.
        reason: String,
    },
    /// A native mapping exists for this OS but no classifier jar is published for this arch.
    UnsupportedNative {
        /// Library whose native is missing.
        coordinate: MavenCoordinate,
        /// Target OS spelling.
        os: String,
        /// Target architecture spelling.
        arch: String,
    },
    /// A native for this OS exists but its rules deny the current platform.
    RuleMismatch {
        /// Library whose rules denied it.
        coordinate: MavenCoordinate,
        /// What the rules and the native map disagreed about.
        reason: String,
    },
}

impl ConflictKind {
    /// Human-readable description. Stable across runs; safe for logs.
    pub fn message(&self) -> String {
        match self {
            Self::DuplicateCoordinate {
                kept,
                dropped,
                kept_url,
                dropped_url,
                kept_hashes,
                dropped_hashes,
            } => format!(
                "duplicate classpath slot for {}: kept `{kept}` (url {}, hashes [{}]), \
                 dropped `{dropped}` (url {}, hashes [{}])",
                kept.group_artifact(),
                kept_url.as_deref().unwrap_or("<embedded>"),
                kept_hashes.join(", "),
                dropped_url.as_deref().unwrap_or("<embedded>"),
                dropped_hashes.join(", "),
            ),
            Self::MissingArtifact { coordinate, reason } => match coordinate {
                Some(coordinate) => format!("artifact `{coordinate}` cannot be used: {reason}"),
                None => format!("client artifact cannot be used: {reason}"),
            },
            Self::UnsupportedNative {
                coordinate,
                os,
                arch,
            } => format!(
                "`{coordinate}` declares a native for {os} but publishes no classifier for {arch}"
            ),
            Self::RuleMismatch { coordinate, reason } => {
                format!("`{coordinate}` rules deny the current platform: {reason}")
            }
        }
    }

    /// Default severity for this kind.
    pub const fn severity(&self) -> ConflictSeverity {
        match self {
            Self::DuplicateCoordinate { .. } | Self::RuleMismatch { .. } => {
                ConflictSeverity::Warning
            }
            Self::MissingArtifact { .. } | Self::UnsupportedNative { .. } => {
                ConflictSeverity::Error
            }
        }
    }

    /// Coordinate the conflict is about, when there is one.
    pub fn coordinate(&self) -> Option<&MavenCoordinate> {
        match self {
            Self::DuplicateCoordinate { kept, .. } => Some(kept),
            Self::MissingArtifact { coordinate, .. } => coordinate.as_ref(),
            Self::UnsupportedNative { coordinate, .. } | Self::RuleMismatch { coordinate, .. } => {
                Some(coordinate)
            }
        }
    }

    fn rank(&self) -> u8 {
        match self {
            Self::DuplicateCoordinate { .. } => 0,
            Self::MissingArtifact { .. } => 1,
            Self::UnsupportedNative { .. } => 2,
            Self::RuleMismatch { .. } => 3,
        }
    }
}

/// One conflict, ready for logs or the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    /// Severity derived from the kind.
    pub severity: ConflictSeverity,
    /// Structured reason.
    pub kind: ConflictKind,
    /// Pre-rendered message; the same text as [`ConflictKind::message`].
    pub message: String,
}

impl Conflict {
    /// Build a conflict and derive its severity/message.
    pub fn new(kind: ConflictKind) -> Self {
        Self {
            severity: kind.severity(),
            message: kind.message(),
            kind,
        }
    }

    fn sort_key(&self) -> (u8, String, u8, String) {
        (
            match self.severity {
                ConflictSeverity::Error => 0,
                ConflictSeverity::Warning => 1,
                ConflictSeverity::Info => 2,
            },
            self.kind
                .coordinate()
                .map(ToString::to_string)
                .unwrap_or_default(),
            self.kind.rank(),
            self.message.clone(),
        )
    }
}

impl fmt::Display for Conflict {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.severity, self.message)
    }
}

/// All conflicts found during one resolve.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConflictReport {
    conflicts: Vec<Conflict>,
}

impl ConflictReport {
    /// Empty report.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add one conflict.
    pub fn push(&mut self, conflict: Conflict) {
        self.conflicts.push(conflict);
    }

    /// Add a structured conflict.
    pub fn add(&mut self, kind: ConflictKind) {
        self.push(Conflict::new(kind));
    }

    /// Sort into the stable order every caller sees.
    pub fn sort(&mut self) {
        self.conflicts.sort_by_key(Conflict::sort_key);
    }

    /// Whether there is at least one error.
    pub fn has_blocking(&self) -> bool {
        self.conflicts
            .iter()
            .any(|conflict| conflict.severity == ConflictSeverity::Error)
    }

    /// Number of conflicts.
    pub fn len(&self) -> usize {
        self.conflicts.len()
    }

    /// Whether the report is empty.
    pub fn is_empty(&self) -> bool {
        self.conflicts.is_empty()
    }

    /// Iterate in insertion order; call [`Self::sort`] first for the stable order.
    pub fn iter(&self) -> impl Iterator<Item = &Conflict> {
        self.conflicts.iter()
    }

    /// Borrow the conflicts.
    pub fn as_slice(&self) -> &[Conflict] {
        &self.conflicts
    }

    /// Conflicts of one severity.
    pub fn with_severity(&self, severity: ConflictSeverity) -> impl Iterator<Item = &Conflict> {
        self.conflicts
            .iter()
            .filter(move |conflict| conflict.severity == severity)
    }
}

impl IntoIterator for ConflictReport {
    type Item = Conflict;
    type IntoIter = std::vec::IntoIter<Conflict>;

    fn into_iter(self) -> Self::IntoIter {
        self.conflicts.into_iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn coordinate(value: &str) -> MavenCoordinate {
        MavenCoordinate::parse(value).unwrap()
    }

    #[test]
    fn severity_is_derived_from_kind() {
        let error = Conflict::new(ConflictKind::MissingArtifact {
            coordinate: None,
            reason: "no url".to_owned(),
        });
        assert_eq!(error.severity, ConflictSeverity::Error);
        let warning = Conflict::new(ConflictKind::DuplicateCoordinate {
            kept: coordinate("g:a:2"),
            dropped: coordinate("g:a:1"),
            kept_url: None,
            dropped_url: None,
            kept_hashes: Vec::new(),
            dropped_hashes: Vec::new(),
        });
        assert_eq!(warning.severity, ConflictSeverity::Warning);
    }

    #[test]
    fn report_sorts_deterministically() {
        let mut report = ConflictReport::new();
        report.add(ConflictKind::RuleMismatch {
            coordinate: coordinate("z:z:1"),
            reason: "denied".to_owned(),
        });
        report.add(ConflictKind::MissingArtifact {
            coordinate: Some(coordinate("b:b:1")),
            reason: "no url".to_owned(),
        });
        report.add(ConflictKind::MissingArtifact {
            coordinate: Some(coordinate("a:a:1")),
            reason: "no url".to_owned(),
        });
        report.sort();
        let order: Vec<String> = report
            .iter()
            .map(|conflict| {
                conflict
                    .kind
                    .coordinate()
                    .map(ToString::to_string)
                    .unwrap_or_default()
            })
            .collect();
        assert_eq!(order, ["a:a:1", "b:b:1", "z:z:1"]);
        assert!(report.has_blocking());

        let mut again = report.clone();
        again.sort();
        assert_eq!(again, report);
    }

    #[test]
    fn empty_report_has_no_blockers() {
        let report = ConflictReport::new();
        assert!(report.is_empty());
        assert!(!report.has_blocking());
        assert_eq!(report.len(), 0);
    }
}
