//! Lifecycle stage of a lock.
//!
//! Importing a `.mrpack` gives us SHA-1 and SHA-512 but not the SHA-256 that is
//! our internal identity: that digest can only be computed after the file has
//! actually been downloaded. A [`LockStage::Draft`] lock is allowed to carry
//! artifacts without SHA-256 as long as some hash can still verify the download,
//! and entries that are already final keep their SHA-256. A CurseForge manifest
//! goes further and names files only by
//! project/file id, so a draft artifact from a provider-resolvable source may have
//! no hash and a zero size at all; the provider fills those in before finalization.
//! Once every artifact is fetched, the draft is finalized into a
//! [`LockStage::Final`] lock where SHA-256 and a real size are mandatory.
//!
//! The default is [`LockStage::Final`], which is what every document written
//! before this stage existed already meant.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Whether a lock is still waiting for SHA-256 digests or is ready to publish.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LockStage {
    /// Every artifact has its SHA-256; this lock can be installed and published.
    #[default]
    Final,
    /// At least one artifact is still missing its SHA-256, which will be filled
    /// in after download.
    Draft,
}

impl LockStage {
    /// Wire token.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Final => "final",
            Self::Draft => "draft",
        }
    }

    /// True for a draft lock.
    pub const fn is_draft(self) -> bool {
        matches!(self, Self::Draft)
    }

    /// True for a final lock.
    pub const fn is_final(self) -> bool {
        matches!(self, Self::Final)
    }
}

impl fmt::Display for LockStage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_final_and_tokens_roundtrip() {
        assert_eq!(LockStage::default(), LockStage::Final);
        for stage in [LockStage::Final, LockStage::Draft] {
            let text = serde_json::to_string(&stage).expect("serialize");
            assert_eq!(text, format!("\"{}\"", stage.as_str()));
            let back: LockStage = serde_json::from_str(&text).expect("deserialize");
            assert_eq!(back, stage);
        }
    }

    #[test]
    fn draft_and_final_predicates() {
        assert!(LockStage::Draft.is_draft());
        assert!(!LockStage::Draft.is_final());
        assert!(LockStage::Final.is_final());
        assert_eq!(LockStage::Draft.to_string(), "draft");
    }
}
