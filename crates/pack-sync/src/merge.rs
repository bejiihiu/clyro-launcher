//! Three-way text merge.
//!
//! The merge itself is `diffy`'s diff3 implementation - a maintained crate with
//! the same Myers base as the rest of the ecosystem. What this module adds:
//!
//! - bounded reads, so a 200 MB log never lands in memory;
//! - UTF-8 validation with a BOM pass-through, and a hard "this is binary, ask a
//!   human" answer for anything else;
//! - line-ending tolerance: CRLF and LF versions of the same file merge as text,
//!   and the result keeps the instance's line endings;
//! - stable size and SHA-256 of the merged bytes, so the plan and the executor
//!   can agree that they produced the same content.
//!
//! A conflicted merge still returns the marked-up text. Callers may show it, but
//! the planner never writes it into the instance on its own.

use launcher_utils::{HashAlgorithm, hash_reader};
use serde::{Deserialize, Serialize};

use crate::error::SyncError;

/// Default cap for a mergeable text file: 2 MiB.
pub const DEFAULT_MAX_MERGE_BYTES: u64 = 2 * 1024 * 1024;

/// Merge knobs carried by the sync policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeLimits {
    /// Largest file, in bytes, that may be loaded for a merge.
    pub max_bytes: u64,
}

impl Default for MergeLimits {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_MERGE_BYTES,
        }
    }
}

impl MergeLimits {
    /// Limits with a custom byte cap.
    pub const fn with_max_bytes(max_bytes: u64) -> Self {
        Self { max_bytes }
    }
}

/// Why a file cannot be merged as text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MergeBlocker {
    /// The bytes are not UTF-8 text, or contain NUL. A human has to choose.
    NonUtf8,
    /// The file is larger than [`MergeLimits::max_bytes`].
    TooLarge {
        /// Actual size.
        size: u64,
        /// Configured cap.
        limit: u64,
    },
}

impl MergeBlocker {
    /// Short user-facing explanation.
    pub const fn summary(self) -> &'static str {
        match self {
            Self::NonUtf8 => "binary or non-UTF-8 content",
            Self::TooLarge { .. } => "file is too large to merge",
        }
    }
}

/// The bytes a merge produced, plus their identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeOutput {
    /// Merged text. For a conflict this contains diff3 markers.
    pub text: String,
    /// Size of `text` in bytes.
    pub size: u64,
    /// SHA-256 of `text`.
    pub sha256: String,
    /// Number of conflict regions. Zero for a clean merge.
    pub hunks: usize,
}

/// What a three-way merge decided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MergeOutcome {
    /// The three sides fit together; the text is ready to write.
    Clean(MergeOutput),
    /// Both sides changed the same region differently. The text has markers.
    Conflict(MergeOutput),
    /// Not text, or too big. The planner turns this into a decision for the user.
    NeedsDecision(MergeBlocker),
}

struct Decoded {
    text: String,
    bom: bool,
}

/// Merge `base`, `local` and `remote` for one file.
///
/// `local` is the instance version, `remote` the release version and `base` the
/// last installed release. All three must be the same conceptual file.
pub fn three_way(
    base: &[u8],
    local: &[u8],
    remote: &[u8],
    limits: &MergeLimits,
) -> Result<MergeOutcome, SyncError> {
    for bytes in [base, local, remote] {
        if bytes.len() as u64 > limits.max_bytes {
            return Ok(MergeOutcome::NeedsDecision(MergeBlocker::TooLarge {
                size: bytes.len() as u64,
                limit: limits.max_bytes,
            }));
        }
    }

    let base = match decode(base) {
        Ok(decoded) => decoded,
        Err(blocker) => return Ok(MergeOutcome::NeedsDecision(blocker)),
    };
    let local = match decode(local) {
        Ok(decoded) => decoded,
        Err(blocker) => return Ok(MergeOutcome::NeedsDecision(blocker)),
    };
    let remote = match decode(remote) {
        Ok(decoded) => decoded,
        Err(blocker) => return Ok(MergeOutcome::NeedsDecision(blocker)),
    };

    let eol = preferred_eol(&local.text);
    let keep_bom = local.bom;

    let base_text = normalize_eol(&base.text);
    let local_text = normalize_eol(&local.text);
    let remote_text = normalize_eol(&remote.text);

    let merged = diffy::MergeOptions::new().merge(&base_text, &local_text, &remote_text);
    match merged {
        Ok(text) => Ok(MergeOutcome::Clean(build_output(&text, eol, keep_bom)?)),
        Err(text) => Ok(MergeOutcome::Conflict(build_output(&text, eol, keep_bom)?)),
    }
}

fn decode(bytes: &[u8]) -> Result<Decoded, MergeBlocker> {
    if bytes.contains(&0) {
        return Err(MergeBlocker::NonUtf8);
    }
    let (bom, body) = match bytes.strip_prefix(b"\xEF\xBB\xBF") {
        Some(rest) => (true, rest),
        None => (false, bytes),
    };
    let text = std::str::from_utf8(body)
        .map_err(|_| MergeBlocker::NonUtf8)?
        .to_owned();
    Ok(Decoded { text, bom })
}

fn preferred_eol(text: &str) -> &'static str {
    let crlf = text.matches("\r\n").count();
    let total_lf = text.matches('\n').count();
    if crlf > 0 && crlf * 2 >= total_lf {
        "\r\n"
    } else {
        "\n"
    }
}

fn normalize_eol(text: &str) -> String {
    text.replace("\r\n", "\n")
}

fn build_output(normalized: &str, eol: &str, bom: bool) -> Result<MergeOutput, SyncError> {
    let body = if eol == "\r\n" {
        normalized.replace('\n', "\r\n")
    } else {
        normalized.to_owned()
    };
    let text = if bom { format!("\u{feff}{body}") } else { body };
    let sha256 = hash_reader(HashAlgorithm::Sha256, text.as_bytes())
        .map_err(|source| SyncError::Hash { source })?;
    let hunks = text
        .lines()
        .filter(|line| line.starts_with("<<<<<<<"))
        .count();
    Ok(MergeOutput {
        size: text.len() as u64,
        sha256,
        hunks,
        text,
    })
}

/// Read a file for a merge, refusing anything above the cap before allocating.
pub fn read_merge_file(path: &std::path::Path, limits: &MergeLimits) -> Result<Vec<u8>, SyncError> {
    let metadata = std::fs::metadata(path).map_err(|source| SyncError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if metadata.len() > limits.max_bytes {
        return Err(SyncError::FileTooLarge {
            path: path.display().to_string(),
            size: metadata.len(),
            limit: limits.max_bytes,
        });
    }
    std::fs::read(path).map_err(|source| SyncError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// Verify that a merge result still has the hash the plan recorded.
pub fn verify_output(output: &MergeOutput, expected: &str) -> Result<(), SyncError> {
    if output.sha256 != expected {
        return Err(SyncError::HashMismatch {
            path: "<merge result>".to_owned(),
            expected: expected.to_owned(),
            actual: output.sha256.clone(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "alpha\nbeta\ngamma\n";

    fn merge(base: &str, local: &str, remote: &str) -> MergeOutcome {
        three_way(
            base.as_bytes(),
            local.as_bytes(),
            remote.as_bytes(),
            &MergeLimits::default(),
        )
        .expect("merge runs")
    }

    #[test]
    fn clean_merge_combines_different_regions() {
        let outcome = merge(
            BASE,
            "alpha LOCAL\nbeta\ngamma\n",
            "alpha\nbeta\ngamma REMOTE\n",
        );
        let MergeOutcome::Clean(output) = outcome else {
            panic!("expected a clean merge");
        };
        assert_eq!(output.text, "alpha LOCAL\nbeta\ngamma REMOTE\n");
        assert_eq!(output.hunks, 0);
        assert_eq!(output.size, output.text.len() as u64);
    }

    #[test]
    fn same_region_conflict_has_markers() {
        let outcome = merge(
            BASE,
            "alpha LOCAL\nbeta\ngamma\n",
            "alpha REMOTE\nbeta\ngamma\n",
        );
        let MergeOutcome::Conflict(output) = outcome else {
            panic!("expected a conflict");
        };
        assert!(output.text.contains("<<<<<<<"));
        assert!(output.text.contains(">>>>>>>"));
        assert!(output.text.contains("LOCAL"));
        assert!(output.text.contains("REMOTE"));
        assert_eq!(output.hunks, 1);
        assert_eq!(output.sha256.len(), 64);
    }

    #[test]
    fn identical_change_is_not_a_conflict() {
        let changed = "alpha\nBETA\ngamma\n";
        let outcome = merge(BASE, changed, changed);
        let MergeOutcome::Clean(output) = outcome else {
            panic!("expected a clean merge");
        };
        assert_eq!(output.text, changed);
    }

    #[test]
    fn binary_input_needs_a_decision() {
        let outcome = three_way(
            b"\x00\x01\x02",
            b"\x00\x01\x03",
            b"\x00\x01\x04",
            &MergeLimits::default(),
        )
        .expect("merge runs");
        assert!(matches!(
            outcome,
            MergeOutcome::NeedsDecision(MergeBlocker::NonUtf8)
        ));
    }

    #[test]
    fn invalid_utf8_needs_a_decision() {
        let outcome =
            three_way(b"a", &[0xff, 0xfe], b"c", &MergeLimits::default()).expect("merge runs");
        assert!(matches!(
            outcome,
            MergeOutcome::NeedsDecision(MergeBlocker::NonUtf8)
        ));
    }

    #[test]
    fn oversized_input_needs_a_decision() {
        let limits = MergeLimits::with_max_bytes(4);
        let outcome = three_way(b"12345", b"12345", b"12345", &limits).expect("merge runs");
        assert!(matches!(
            outcome,
            MergeOutcome::NeedsDecision(MergeBlocker::TooLarge { .. })
        ));
    }

    #[test]
    fn crlf_is_tolerated_and_preserved() {
        let outcome = merge(
            "a\r\nb\r\nc\r\nd\r\n",
            "a\r\nb local\r\nc\r\nd\r\n",
            "a\r\nb\r\nc\r\nd remote\r\n",
        );
        let MergeOutcome::Clean(output) = outcome else {
            panic!("expected a clean merge");
        };
        assert_eq!(output.text, "a\r\nb local\r\nc\r\nd remote\r\n");
        assert!(!output.text.contains("b local\nc"));
    }

    #[test]
    fn mixed_line_endings_do_not_show_up_as_changes() {
        let outcome = merge("a\nb\nc\n", "a\r\nb\r\nc\r\n", "a\nB\nc\n");
        let MergeOutcome::Clean(output) = outcome else {
            panic!("expected a clean merge");
        };
        assert!(output.text.contains('B'));
        assert!(output.text.contains("\r\n"));
    }

    #[test]
    fn bom_survives_the_merge() {
        let outcome = merge(
            "\u{feff}alpha\nbeta\ngamma\n",
            "\u{feff}alpha local\nbeta\ngamma\n",
            "\u{feff}alpha\nbeta\ngamma remote\n",
        );
        let MergeOutcome::Clean(output) = outcome else {
            panic!("expected a clean merge");
        };
        assert!(output.text.starts_with('\u{feff}'));
    }
}
