//! Format-agnostic archive guards.
//!
//! These helpers know nothing about zip or tar. They take the numbers an
//! archive reader already has (entry name, compressed size, uncompressed size)
//! and decide whether the archive is safe to keep reading. `pack-security` and
//! the installer both call them, so zip-bomb rules live in exactly one place.
//!
//! The tracker is what catches the sneaky cases: the same path twice, or two
//! paths that only differ by case and would collide on Windows.

use std::collections::HashMap;
use std::path::Path;

use unicode_normalization::UnicodeNormalization;

use crate::error::{ArchiveError, PathError, Result, UtilsError};
use crate::paths::normalize_relative;

/// Ceilings applied to every archive before extraction.
#[derive(Debug, Clone, PartialEq)]
pub struct ArchiveLimits {
    /// Maximum number of entries in the archive.
    pub max_entries: usize,
    /// Maximum cumulative uncompressed size in bytes.
    pub max_uncompressed: u64,
    /// Maximum number of path components in one entry.
    pub max_depth: usize,
    /// Maximum expansion ratio (uncompressed / compressed).
    pub max_compression_ratio: f64,
    /// Maximum entry name length in bytes.
    pub max_name_len: usize,
}

impl Default for ArchiveLimits {
    fn default() -> Self {
        Self {
            max_entries: 65_536,
            max_uncompressed: 16 * 1024 * 1024 * 1024,
            max_depth: 64,
            max_compression_ratio: 200.0,
            max_name_len: 1024,
        }
    }
}

/// Archive readers report directory entries with a trailing separator
/// (`mods/`); drop one so the path rules see the real name. Anything else
/// (double separators, a lone `/`) still falls through to the strict checks.
fn entry_relative(name: &str) -> &str {
    if name.len() > 1 {
        name.strip_suffix(['/', '\\']).unwrap_or(name)
    } else {
        name
    }
}

/// Validate one entry name against the path rules, length and depth ceiling.
///
/// A single trailing separator is accepted and ignored, since that is how
/// directory entries are spelled in zip files.
pub fn check_entry_name(limits: &ArchiveLimits, name: &str) -> Result<()> {
    if name.len() > limits.max_name_len {
        return Err(UtilsError::Archive {
            reason: ArchiveError::NameTooLong {
                len: name.len(),
                max: limits.max_name_len,
            },
        });
    }

    let components = normalize_relative(Path::new(entry_relative(name)))?;
    if components.len() > limits.max_depth {
        return Err(UtilsError::Archive {
            reason: ArchiveError::DepthTooDeep {
                depth: components.len(),
                max: limits.max_depth,
            },
        });
    }
    Ok(())
}

/// Check that one entry does not expand beyond the ratio ceiling.
pub fn check_entry_size(limits: &ArchiveLimits, compressed: u64, uncompressed: u64) -> Result<()> {
    if uncompressed == 0 {
        return Ok(());
    }
    let ratio = if compressed == 0 {
        f64::INFINITY
    } else {
        uncompressed as f64 / compressed as f64
    };
    if !ratio.is_finite() || ratio > limits.max_compression_ratio {
        return Err(UtilsError::Archive {
            reason: ArchiveError::CompressionRatioTooHigh {
                ratio,
                limit: limits.max_compression_ratio,
            },
        });
    }
    Ok(())
}

/// Check that `additional` more uncompressed bytes still fit the budget.
///
/// Returns the new running total on success.
pub fn check_total_size(limits: &ArchiveLimits, current: u64, additional: u64) -> Result<u64> {
    let requested = current.saturating_add(additional);
    if requested > limits.max_uncompressed {
        return Err(UtilsError::Archive {
            reason: ArchiveError::UncompressedTooLarge {
                limit: limits.max_uncompressed,
                requested,
            },
        });
    }
    Ok(requested)
}

/// Tracks exact duplicates, case collisions and Unicode-normalization collisions
/// across an archive.
#[derive(Debug, Default)]
pub struct PathTracker {
    exact: HashMap<String, String>,
    folded: HashMap<String, String>,
    normalized: HashMap<String, String>,
}

impl PathTracker {
    /// Empty tracker.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of accepted entries.
    pub fn len(&self) -> usize {
        self.exact.len()
    }

    /// Whether nothing has been accepted yet.
    pub fn is_empty(&self) -> bool {
        self.exact.is_empty()
    }

    /// Insert a normalized relative path.
    ///
    /// Rejects the same path twice (after `.` normalization), two paths whose
    /// case-folded keys collide, and two paths that are canonically equivalent
    /// after Unicode normalization (an NFC and an NFD spelling of the same name
    /// land on the same file on APFS/HFS+ and some Windows APIs).
    pub fn insert(&mut self, relative: &Path) -> Result<()> {
        let display = relative.display().to_string();
        let name = relative
            .to_str()
            .ok_or_else(|| UtilsError::path(&display, PathError::NonUnicode))?;
        let components = normalize_relative(Path::new(entry_relative(name)))?;
        let key = components.join("/");
        let folded = key.to_lowercase();
        let normalized: String = folded.nfc().collect();

        if let Some(first) = self.exact.get(&key) {
            return Err(UtilsError::Archive {
                reason: ArchiveError::DuplicateEntry {
                    name: display,
                    first: first.clone(),
                },
            });
        }
        if let Some(first) = self.folded.get(&folded) {
            return Err(UtilsError::Archive {
                reason: ArchiveError::CaseCollision {
                    first: first.clone(),
                    second: display,
                },
            });
        }
        if let Some(first) = self.normalized.get(&normalized) {
            return Err(UtilsError::Archive {
                reason: ArchiveError::UnicodeCollision {
                    first: first.clone(),
                    second: display,
                },
            });
        }

        self.exact.insert(key, display.clone());
        self.folded.insert(folded, display.clone());
        self.normalized.insert(normalized, display);
        Ok(())
    }
}

/// Stateful guard: limits plus running totals plus duplicate tracking.
///
/// Feed every entry through [`ArchiveGuard::admit`] before reading its bytes.
#[derive(Debug)]
pub struct ArchiveGuard {
    limits: ArchiveLimits,
    tracker: PathTracker,
    total_uncompressed: u64,
    entries: usize,
}

impl ArchiveGuard {
    /// Guard with explicit limits.
    pub fn new(limits: ArchiveLimits) -> Self {
        Self {
            limits,
            tracker: PathTracker::new(),
            total_uncompressed: 0,
            entries: 0,
        }
    }

    /// Guard with [`ArchiveLimits::default`].
    pub fn with_default_limits() -> Self {
        Self::new(ArchiveLimits::default())
    }

    /// Limits in force.
    pub fn limits(&self) -> &ArchiveLimits {
        &self.limits
    }

    /// Number of accepted entries.
    pub fn entries(&self) -> usize {
        self.entries
    }

    /// Running uncompressed total.
    pub fn total_uncompressed(&self) -> u64 {
        self.total_uncompressed
    }

    /// Validate and reserve one entry name.
    pub fn check_entry_name(&mut self, name: &str) -> Result<()> {
        if self.entries + 1 > self.limits.max_entries {
            return Err(UtilsError::Archive {
                reason: ArchiveError::TooManyEntries {
                    max: self.limits.max_entries,
                },
            });
        }
        check_entry_name(&self.limits, name)?;
        self.tracker.insert(Path::new(name))?;
        self.entries += 1;
        Ok(())
    }

    /// Check one entry's expansion ratio.
    pub fn check_entry_size(&self, compressed: u64, uncompressed: u64) -> Result<()> {
        check_entry_size(&self.limits, compressed, uncompressed)
    }

    /// Add to the running uncompressed total.
    pub fn check_total_size(&mut self, additional: u64) -> Result<()> {
        self.total_uncompressed =
            check_total_size(&self.limits, self.total_uncompressed, additional)?;
        Ok(())
    }

    /// Full check for one entry: name, duplicate, ratio, budget.
    ///
    /// State is committed only when every check passes, so a rejected entry
    /// does not consume an entry slot or budget.
    pub fn admit(&mut self, name: &str, compressed: u64, uncompressed: u64) -> Result<()> {
        if self.entries + 1 > self.limits.max_entries {
            return Err(UtilsError::Archive {
                reason: ArchiveError::TooManyEntries {
                    max: self.limits.max_entries,
                },
            });
        }
        check_entry_name(&self.limits, name)?;
        self.check_entry_size(compressed, uncompressed)?;
        let next_total = check_total_size(&self.limits, self.total_uncompressed, uncompressed)?;
        self.tracker.insert(Path::new(name))?;

        self.entries += 1;
        self.total_uncompressed = next_total;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_limits_are_sane() {
        let limits = ArchiveLimits::default();
        assert!(limits.max_entries > 1000);
        assert!(limits.max_uncompressed > 1024 * 1024 * 1024);
        assert!(limits.max_depth >= 16);
        assert!(limits.max_compression_ratio >= 100.0);
        assert!(limits.max_name_len >= 255);
    }

    #[test]
    fn rejects_traversal_and_reserved_names() {
        let limits = ArchiveLimits::default();
        assert!(check_entry_name(&limits, "../../etc/passwd").is_err());
        assert!(check_entry_name(&limits, "mods/..\\evil.jar").is_err());
        assert!(check_entry_name(&limits, "CON.txt").is_err());
        assert!(check_entry_name(&limits, "").is_err());
        assert!(check_entry_name(&limits, "mods/ok.jar").is_ok());
    }

    #[test]
    fn rejects_long_names_and_deep_paths() {
        let limits = ArchiveLimits {
            max_name_len: 32,
            max_depth: 2,
            ..ArchiveLimits::default()
        };
        assert!(check_entry_name(&limits, &"a".repeat(40)).is_err());
        assert!(check_entry_name(&limits, "a/b/c.txt").is_err());
        assert!(check_entry_name(&limits, "a/b.txt").is_ok());
    }

    #[test]
    fn accepts_directory_entries_with_one_trailing_separator() {
        let limits = ArchiveLimits::default();
        assert!(check_entry_name(&limits, "mods/").is_ok());
        assert!(check_entry_name(&limits, "mods\\").is_ok());
        assert!(check_entry_name(&limits, "a/b/").is_ok());
        // double separators and a lone root are still hostile
        assert!(check_entry_name(&limits, "mods//").is_err());
        assert!(check_entry_name(&limits, "/").is_err());
    }

    #[test]
    fn tracker_treats_directory_and_file_spellings_as_duplicates() {
        let mut tracker = PathTracker::new();
        tracker.insert(Path::new("mods/")).unwrap();
        assert!(tracker.insert(Path::new("mods")).is_err());
    }

    #[test]
    fn rejects_compression_bombs() {
        let limits = ArchiveLimits::default();
        // ratio 1.0 is fine
        assert!(check_entry_size(&limits, 1000, 1000).is_ok());
        // 200:1 sits on the boundary and is allowed, above is not
        assert!(check_entry_size(&limits, 1, 200).is_ok());
        assert!(check_entry_size(&limits, 1, 201).is_err());
        // zero compressed bytes with output is always a bomb
        assert!(check_entry_size(&limits, 0, 1).is_err());
        // zero-length entries are harmless
        assert!(check_entry_size(&limits, 0, 0).is_ok());
    }

    #[test]
    fn tracks_total_uncompressed_budget() {
        let limits = ArchiveLimits {
            max_uncompressed: 100,
            ..ArchiveLimits::default()
        };
        assert_eq!(check_total_size(&limits, 40, 60).unwrap(), 100);
        assert!(check_total_size(&limits, 40, 61).is_err());
        assert!(check_total_size(&limits, u64::MAX, 1).is_err());
    }

    #[test]
    fn tracker_rejects_duplicates_after_normalization() {
        let mut tracker = PathTracker::new();
        tracker.insert(Path::new("mods/a.jar")).unwrap();
        let duplicate = tracker.insert(Path::new("mods/./a.jar"));
        assert!(matches!(
            duplicate,
            Err(UtilsError::Archive {
                reason: ArchiveError::DuplicateEntry { .. }
            })
        ));
    }

    #[test]
    fn tracker_rejects_case_collisions() {
        let mut tracker = PathTracker::new();
        tracker.insert(Path::new("Mods/A.jar")).unwrap();
        let collision = tracker.insert(Path::new("mods/a.jar"));
        assert!(matches!(
            collision,
            Err(UtilsError::Archive {
                reason: ArchiveError::CaseCollision { .. }
            })
        ));
        assert_eq!(tracker.len(), 1);
    }

    #[test]
    fn tracker_rejects_canonically_equivalent_names() {
        let mut tracker = PathTracker::new();
        // café.jar with a precomposed U+00E9, then the e + combining acute U+0301 spelling
        tracker.insert(Path::new("mods/caf\u{00e9}.jar")).unwrap();
        let collision = tracker.insert(Path::new("mods/cafe\u{0301}.jar"));
        assert!(matches!(
            collision,
            Err(UtilsError::Archive {
                reason: ArchiveError::UnicodeCollision { .. }
            })
        ));
        assert_eq!(tracker.len(), 1);
    }

    #[test]
    fn guard_enforces_entry_count_and_state() {
        let mut guard = ArchiveGuard::new(ArchiveLimits {
            max_entries: 2,
            max_uncompressed: 10,
            ..ArchiveLimits::default()
        });
        guard.admit("a", 1, 5).unwrap();
        guard.admit("b", 1, 5).unwrap();
        assert_eq!(guard.entries(), 2);
        assert_eq!(guard.total_uncompressed(), 10);
        assert!(guard.admit("c", 1, 1).is_err());
    }

    #[test]
    fn guard_does_not_count_rejected_entries() {
        let mut guard = ArchiveGuard::with_default_limits();
        assert!(guard.admit("../evil", 1, 1).is_err());
        assert_eq!(guard.entries(), 0);
        assert_eq!(guard.total_uncompressed(), 0);
    }
}
