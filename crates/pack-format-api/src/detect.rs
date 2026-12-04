//! Detection results and the evidence behind them.
//!
//! Detection is a small argument, not a guess: every adapter appends what it saw,
//! and the result carries the summed weight. A caller can require a minimum
//! confidence, show the evidence to a user, or ask for an explicit format choice
//! when two probes are close.

use crate::error::FormatKind;

/// One observation that supports or weakens a format classification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetectionEvidence {
    /// Stable code, for example `marker.present` or `manifest.invalid`.
    pub code: String,
    /// Human-readable detail, safe to show in a UI.
    pub detail: String,
    /// Points this observation contributes, 0..=100.
    pub weight: u8,
}

impl DetectionEvidence {
    /// Builds an evidence record.
    pub fn new(code: impl Into<String>, detail: impl Into<String>, weight: u8) -> Self {
        Self {
            code: code.into(),
            detail: detail.into(),
            weight,
        }
    }

    /// Evidence that observed something but does not discriminate by itself.
    pub fn neutral(code: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::new(code, detail, 0)
    }
}

/// What `detect` concluded.
#[derive(Clone, Debug, PartialEq)]
pub struct DetectionResult {
    /// Best matching format, or [`FormatKind::Unknown`].
    pub format: FormatKind,
    /// Confidence in the reported format, 0.0..=1.0.
    pub confidence: f32,
    /// Everything the probe looked at, in the order it was checked.
    pub evidence: Vec<DetectionEvidence>,
}

impl DetectionResult {
    /// Builds a result whose confidence is the sum of evidence weights, capped at
    /// 1.0. Weights are percentages, so a complete marker set is 100.
    pub fn scored(format: FormatKind, evidence: Vec<DetectionEvidence>) -> Self {
        let total: u32 = evidence.iter().map(|item| u32::from(item.weight)).sum();
        let confidence = (total.min(100) as f32) / 100.0;
        Self {
            format,
            confidence,
            evidence,
        }
    }

    /// Nothing matched. Evidence still explains why, but confidence is zero.
    pub fn unknown(evidence: Vec<DetectionEvidence>) -> Self {
        Self {
            format: FormatKind::Unknown,
            confidence: 0.0,
            evidence,
        }
    }

    /// Overrides the computed confidence, clamped to 0.0..=1.0.
    pub fn with_confidence(mut self, confidence: f32) -> Self {
        self.confidence = confidence.clamp(0.0, 1.0);
        self
    }

    /// True when the probe is sure enough to skip an explicit user choice.
    pub fn is_confident(&self) -> bool {
        self.format.is_known() && self.confidence >= 0.75
    }

    /// Finds an evidence record by its code.
    pub fn evidence(&self, code: &str) -> Option<&DetectionEvidence> {
        self.evidence.iter().find(|item| item.code == code)
    }

    /// Short sentence for a status line.
    pub fn summary(&self) -> String {
        if self.format == FormatKind::Unknown {
            format!(
                "no known pack format ({} observations)",
                self.evidence.len()
            )
        } else {
            format!(
                "{} detected with {:.0}% confidence",
                self.format,
                self.confidence * 100.0
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evidence_weights_become_confidence() {
        let result = DetectionResult::scored(
            FormatKind::Native,
            vec![
                DetectionEvidence::new("marker.manifest", "pack.toml at root", 35),
                DetectionEvidence::new("marker.lock", "pack.lock.json at root", 35),
                DetectionEvidence::new("manifest.parses", "manifest parsed", 15),
                DetectionEvidence::new("lock.parses", "lock parsed", 15),
            ],
        );
        assert_eq!(result.confidence, 1.0);
        assert!(result.is_confident());
        assert_eq!(result.evidence("marker.lock").expect("lock").weight, 35);
    }

    #[test]
    fn unknown_input_stays_at_zero_even_with_observations() {
        let result = DetectionResult::unknown(vec![DetectionEvidence::neutral(
            "marker.nested",
            "pack.toml only under a subdirectory",
        )]);
        assert_eq!(result.format, FormatKind::Unknown);
        assert_eq!(result.confidence, 0.0);
        assert!(!result.is_confident());
        assert!(result.summary().contains("no known"));
    }

    #[test]
    fn confidence_is_clamped() {
        let result = DetectionResult::scored(
            FormatKind::Native,
            vec![DetectionEvidence::new("x", "overweight", 200)],
        );
        assert_eq!(result.confidence, 1.0);
        assert_eq!(result.with_confidence(-1.0).confidence, 0.0);
    }
}
