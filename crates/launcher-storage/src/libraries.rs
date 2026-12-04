//! Maven-compatible library paths, native classifier helpers and verification.
//!
//! Logical identity and physical identity are separate: a maven coordinate
//! decides the destination path, while the file bytes are checked against an
//! expected digest when one is known. Duplicates are removed by destination
//! path, so the classpath never contains the same file twice.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use launcher_utils::{ContentHash, safe_join, verify_file};
use serde::{Deserialize, Serialize};

use crate::error::StorageError;
use crate::layout::{MavenCoordinate, library_path};

/// A library that should be present, with optional integrity metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryArtifact {
    /// Maven coordinate including classifier and extension.
    pub coordinate: MavenCoordinate,
    /// Declared size, when the source metadata has one.
    pub size: Option<u64>,
    /// Expected digest, when the source metadata has one.
    pub hash: Option<ContentHash>,
}

impl LibraryArtifact {
    /// Build an artifact without integrity metadata.
    pub fn new(coordinate: MavenCoordinate) -> Self {
        Self {
            coordinate,
            size: None,
            hash: None,
        }
    }

    /// Attach an expected size.
    pub fn with_size(mut self, size: u64) -> Self {
        self.size = Some(size);
        self
    }

    /// Attach an expected digest.
    pub fn with_hash(mut self, hash: ContentHash) -> Self {
        self.hash = Some(hash);
        self
    }
}

/// Absolute destination of a library file.
pub fn artifact_destination(
    libraries_root: impl AsRef<Path>,
    coordinate: &MavenCoordinate,
) -> Result<PathBuf, StorageError> {
    library_path(libraries_root, coordinate)
}

/// Classpath-ready paths in input order, with duplicate destinations removed.
pub fn classpath_paths(
    libraries_root: impl AsRef<Path>,
    libraries: &[LibraryArtifact],
) -> Result<Vec<PathBuf>, StorageError> {
    let root = libraries_root.as_ref();
    let mut seen = std::collections::HashSet::new();
    let mut paths = Vec::with_capacity(libraries.len());
    for library in libraries {
        let path = artifact_destination(root, &library.coordinate)?;
        if seen.insert(path_key(&path)) {
            paths.push(path);
        }
    }
    Ok(paths)
}

/// Why a library was dropped from the deduplicated list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LibraryConflictKind {
    /// The exact same coordinate appeared again.
    Duplicate,
    /// Two coordinates differ only by case and would collide on Windows.
    CaseCollision,
}

/// One library that was removed and the one that won.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryConflict {
    /// Coordinate kept in the output.
    pub kept: MavenCoordinate,
    /// Coordinate dropped from the output.
    pub rejected: MavenCoordinate,
    /// Why it was dropped.
    pub kind: LibraryConflictKind,
}

/// Deduplicated library list plus the conflicts it resolved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryList {
    /// Unique libraries in first-seen order.
    pub libraries: Vec<MavenCoordinate>,
    /// Resolved duplicates and case collisions.
    pub conflicts: Vec<LibraryConflict>,
}

impl LibraryList {
    /// True when no duplicate had to be removed.
    pub fn is_conflict_free(&self) -> bool {
        self.conflicts.is_empty()
    }
}

/// Remove duplicate destinations while preserving classpath order.
pub fn dedupe_libraries(
    libraries: impl IntoIterator<Item = MavenCoordinate>,
) -> Result<LibraryList, StorageError> {
    let mut kept: Vec<MavenCoordinate> = Vec::new();
    let mut keys: BTreeMap<String, usize> = BTreeMap::new();
    let mut conflicts = Vec::new();

    for coordinate in libraries {
        let path = coordinate.relative_path()?;
        let key = path_key(&path);
        match keys.get(&key) {
            Some(index) => {
                let existing = &kept[*index];
                let kind = if existing == &coordinate {
                    LibraryConflictKind::Duplicate
                } else {
                    LibraryConflictKind::CaseCollision
                };
                conflicts.push(LibraryConflict {
                    kept: existing.clone(),
                    rejected: coordinate,
                    kind,
                });
            }
            None => {
                keys.insert(key, kept.len());
                kept.push(coordinate);
            }
        }
    }

    Ok(LibraryList {
        libraries: kept,
        conflicts,
    })
}

/// Verification state of one library.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LibraryStatus {
    /// File exists and the caller gave no size or hash to check.
    Present,
    /// File exists and every supplied check passed.
    Verified,
    /// File does not exist.
    Missing,
    /// File exists with a different size.
    SizeMismatch {
        /// Size from metadata.
        expected: u64,
        /// Size on disk.
        actual: u64,
    },
    /// File exists with the expected size but a different digest.
    HashMismatch,
}

/// One library check result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryCheck {
    /// Coordinate that was checked.
    pub coordinate: MavenCoordinate,
    /// Absolute path that was inspected.
    pub path: PathBuf,
    /// What the check found.
    pub status: LibraryStatus,
}

/// Result of checking a library set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryVerification {
    /// One entry per requested library.
    pub checks: Vec<LibraryCheck>,
    /// Missing files.
    pub missing: usize,
    /// Files that exist but failed a size or hash check.
    pub mismatched: usize,
}

impl LibraryVerification {
    /// True when every file exists and passed the supplied checks.
    pub fn is_complete(&self) -> bool {
        self.missing == 0 && self.mismatched == 0
    }
}

/// Check every library path, size and digest.
pub fn verify_libraries(
    libraries_root: impl AsRef<Path>,
    libraries: &[LibraryArtifact],
) -> Result<LibraryVerification, StorageError> {
    let root = libraries_root.as_ref();
    let mut checks = Vec::with_capacity(libraries.len());
    let mut missing = 0;
    let mut mismatched = 0;

    for library in libraries {
        let path = artifact_destination(root, &library.coordinate)?;
        let metadata = match std::fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                missing += 1;
                checks.push(LibraryCheck {
                    coordinate: library.coordinate.clone(),
                    path,
                    status: LibraryStatus::Missing,
                });
                continue;
            }
            Err(error) => return Err(StorageError::io(&path, error)),
        };

        if !metadata.is_file() {
            missing += 1;
            checks.push(LibraryCheck {
                coordinate: library.coordinate.clone(),
                path,
                status: LibraryStatus::Missing,
            });
            continue;
        }

        if let Some(expected) = library.size
            && metadata.len() != expected
        {
            mismatched += 1;
            checks.push(LibraryCheck {
                coordinate: library.coordinate.clone(),
                path,
                status: LibraryStatus::SizeMismatch {
                    expected,
                    actual: metadata.len(),
                },
            });
            continue;
        }

        let status = match &library.hash {
            Some(hash) => {
                if verify_file(&path, hash).map_err(StorageError::from)? {
                    LibraryStatus::Verified
                } else {
                    mismatched += 1;
                    LibraryStatus::HashMismatch
                }
            }
            None => LibraryStatus::Present,
        };
        checks.push(LibraryCheck {
            coordinate: library.coordinate.clone(),
            path,
            status,
        });
    }

    Ok(LibraryVerification {
        checks,
        missing,
        mismatched,
    })
}

/// Read-only lookup paths for a library, including the historical flat layout.
///
/// The first entry is always the canonical maven path and is the only one the
/// installer may write. The second is the old `<artifact>/<version>/<file>`
/// layout some early launchers produced; it is checked only when reading.
pub fn legacy_library_candidates(
    libraries_root: impl AsRef<Path>,
    coordinate: &MavenCoordinate,
) -> Result<Vec<PathBuf>, StorageError> {
    let root = libraries_root.as_ref();
    let primary = library_path(root, coordinate)?;
    let flat = safe_join(
        root,
        Path::new(coordinate.artifact())
            .join(coordinate.version())
            .join(coordinate.file_name()),
    )
    .map_err(|error| StorageError::InvalidPath {
        path: coordinate.to_string_path(),
        reason: error.to_string(),
    })?;

    let mut candidates = vec![primary];
    if candidates.first().is_none_or(|path| path != &flat) {
        candidates.push(flat);
    }
    Ok(candidates)
}

/// Normalize an OS name to the spellings Mojang uses in rules.
pub fn normalize_os(os: &str) -> Option<&'static str> {
    match os.trim().to_ascii_lowercase().as_str() {
        "windows" | "win" => Some("windows"),
        "linux" => Some("linux"),
        "macos" | "mac" | "osx" | "darwin" => Some("macos"),
        _ => None,
    }
}

/// Normalize an architecture to `x64`, `x86` or `arm64`.
pub fn normalize_arch(arch: &str) -> Option<&'static str> {
    match arch.trim().to_ascii_lowercase().as_str() {
        "x64" | "x86_64" | "amd64" => Some("x64"),
        "x86" | "i386" | "i686" | "x32" | "32" => Some("x86"),
        "arm64" | "aarch64" => Some("arm64"),
        _ => None,
    }
}

/// Native classifier candidates in preference order.
///
/// Modern metadata uses `natives-windows` / `natives-macos`; older metadata
/// used `natives-windows-64`, `natives-windows-32` and `natives-osx`. Returning
/// candidates instead of one value lets callers try the historical names.
pub fn native_classifier_candidates(os: &str, arch: &str) -> Vec<&'static str> {
    let Some(os) = normalize_os(os) else {
        return Vec::new();
    };
    let Some(arch) = normalize_arch(arch) else {
        return Vec::new();
    };
    match (os, arch) {
        ("windows", "x64") => vec!["natives-windows", "natives-windows-64"],
        ("windows", "x86") => vec!["natives-windows-32", "natives-windows"],
        ("windows", "arm64") => vec!["natives-windows-arm64", "natives-windows"],
        ("linux", "x64") => vec!["natives-linux", "natives-linux-64"],
        ("linux", "x86") => vec!["natives-linux-32", "natives-linux"],
        ("linux", "arm64") => vec!["natives-linux-arm64", "natives-linux"],
        ("macos", "x64") => vec!["natives-macos", "natives-osx"],
        ("macos", "arm64") => vec!["natives-macos-arm64", "natives-macos", "natives-osx"],
        _ => Vec::new(),
    }
}

/// Best native classifier for a platform, when the mapping is unambiguous.
pub fn native_classifier(os: &str, arch: &str) -> Option<&'static str> {
    native_classifier_candidates(os, arch).into_iter().next()
}

/// Pick a classifier out of a Mojang `natives` map.
///
/// The map is keyed by the OS names used in rules (`windows`, `osx`, `linux`).
/// `macos` is accepted as an alias for `osx` because loader metadata uses both.
pub fn classifier_from_os_map(natives: &BTreeMap<String, String>, os: &str) -> Option<String> {
    let os = normalize_os(os)?;
    for (key, value) in natives {
        let Some(key) = normalize_os(key) else {
            continue;
        };
        if key == os {
            return Some(value.clone());
        }
    }
    None
}

/// Build the destination path string used for duplicate detection.
fn path_key(path: &Path) -> String {
    path.components()
        .filter_map(|component| match component {
            std::path::Component::Normal(part) => Some(part.to_string_lossy().to_lowercase()),
            _ => None,
        })
        .collect::<Vec<String>>()
        .join("/")
}

impl MavenCoordinate {
    /// Coordinate rendered for error messages (`group:artifact:version:classifier`).
    pub(crate) fn to_string_path(&self) -> String {
        let classifier = match self.classifier() {
            Some(classifier) => format!(":{classifier}"),
            None => String::new(),
        };
        format!(
            "{}:{}:{}{}@{}",
            self.group(),
            self.artifact(),
            self.version(),
            classifier,
            self.extension()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use launcher_utils::HashAlgorithm;

    const JAR: &[u8] = b"jar bytes";

    fn coordinate(group: &str, artifact: &str, version: &str) -> MavenCoordinate {
        MavenCoordinate::new(group, artifact, version).expect("coordinate")
    }

    fn sha1(bytes: &[u8]) -> ContentHash {
        let hex = launcher_utils::hash_reader(HashAlgorithm::Sha1, bytes).expect("hash");
        ContentHash::new(HashAlgorithm::Sha1, hex).expect("content hash")
    }

    #[test]
    fn destinations_and_classpath_keep_order_and_drop_duplicates() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = coordinate("com.example", "alpha", "1.0");
        let second = coordinate("com.example", "beta", "2.0");
        let libraries = vec![
            LibraryArtifact::new(first.clone()),
            LibraryArtifact::new(second.clone()),
            LibraryArtifact::new(first.clone()),
        ];

        let paths = classpath_paths(dir.path(), &libraries).expect("classpath");
        assert_eq!(paths.len(), 2);
        assert!(paths[0].ends_with("com/example/alpha/1.0/alpha-1.0.jar"));
        assert!(paths[1].ends_with("com/example/beta/2.0/beta-2.0.jar"));

        let list = dedupe_libraries(vec![first.clone(), second.clone(), first]).expect("dedupe");
        assert_eq!(list.libraries.len(), 2);
        assert_eq!(list.conflicts.len(), 1);
        assert_eq!(list.conflicts[0].kind, LibraryConflictKind::Duplicate);
        assert!(!list.is_conflict_free());
    }

    #[test]
    fn case_collisions_are_reported_but_never_kept_twice() {
        let list = dedupe_libraries(vec![
            coordinate("com.example", "Lib", "1.0"),
            coordinate("com.example", "lib", "1.0"),
        ])
        .expect("dedupe");
        assert_eq!(list.libraries.len(), 1);
        assert_eq!(list.conflicts.len(), 1);
        assert_eq!(list.conflicts[0].kind, LibraryConflictKind::CaseCollision);
    }

    #[test]
    fn native_classifiers_cover_modern_and_legacy_names() {
        assert_eq!(
            native_classifier("Windows", "x86_64"),
            Some("natives-windows")
        );
        assert_eq!(
            native_classifier_candidates("windows", "i686"),
            vec!["natives-windows-32", "natives-windows"]
        );
        assert_eq!(
            native_classifier_candidates("macos", "aarch64"),
            vec!["natives-macos-arm64", "natives-macos", "natives-osx"]
        );
        assert_eq!(
            native_classifier("linux", "arm64"),
            Some("natives-linux-arm64")
        );
        assert!(native_classifier("plan9", "x64").is_none());
    }

    #[test]
    fn os_map_selection_accepts_osx_and_macos() {
        let mut map = BTreeMap::new();
        map.insert("windows".to_owned(), "natives-windows".to_owned());
        map.insert("osx".to_owned(), "natives-osx".to_owned());
        assert_eq!(
            classifier_from_os_map(&map, "macos"),
            Some("natives-osx".to_owned())
        );
        assert_eq!(
            classifier_from_os_map(&map, "windows"),
            Some("natives-windows".to_owned())
        );
        assert!(classifier_from_os_map(&map, "linux").is_none());
    }

    #[test]
    fn verification_reports_present_missing_and_mismatch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let present = coordinate("com.example", "alpha", "1.0");
        let missing = coordinate("com.example", "beta", "2.0");
        let corrupt = coordinate("com.example", "gamma", "3.0");

        let good_path = artifact_destination(root, &present).expect("path");
        std::fs::create_dir_all(good_path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&good_path, JAR).expect("write");

        let bad_path = artifact_destination(root, &corrupt).expect("path");
        std::fs::create_dir_all(bad_path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&bad_path, b"wrong").expect("write");

        let libraries = vec![
            LibraryArtifact::new(present)
                .with_size(JAR.len() as u64)
                .with_hash(sha1(JAR)),
            LibraryArtifact::new(missing),
            LibraryArtifact::new(corrupt)
                .with_size(4)
                .with_hash(sha1(JAR)),
        ];
        let report = verify_libraries(root, &libraries).expect("verify");
        assert_eq!(report.missing, 1);
        assert_eq!(report.mismatched, 1);
        assert!(!report.is_complete());
        assert!(matches!(report.checks[0].status, LibraryStatus::Verified));
        assert!(matches!(report.checks[1].status, LibraryStatus::Missing));
        assert!(matches!(
            report.checks[2].status,
            LibraryStatus::SizeMismatch {
                expected: 4,
                actual: 5
            }
        ));
    }

    #[test]
    fn legacy_candidate_list_includes_the_flat_fallback_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let coordinate = coordinate("com.example", "lib", "1.2.3");
        let candidates = legacy_library_candidates(dir.path(), &coordinate).expect("candidates");
        assert_eq!(candidates.len(), 2);
        assert!(candidates[0].ends_with("com/example/lib/1.2.3/lib-1.2.3.jar"));
        assert!(candidates[1].ends_with("lib/1.2.3/lib-1.2.3.jar"));
        assert_ne!(candidates[0], candidates[1]);
    }
}
