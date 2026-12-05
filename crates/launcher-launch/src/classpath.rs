//! Deterministic classpath assembly.
//!
//! The resolver already returns launch libraries in child-first order. This
//! module turns their repository-relative paths into absolute files, drops
//! duplicates, appends the client jar and joins everything with the separator
//! the JVM on this host expects. The joined form is an `OsString`; the
//! source of truth is always the `entries` vector.
//!
//! A classpath entry is rejected when it is relative, missing, contains the
//! platform separator or contains a NUL. Those are not recoverable by the JVM
//! and would produce a confusing "class not found" later.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use launcher_resolver::ResolvedDependencies;
use launcher_utils::safe_join;

use crate::error::LaunchError;

/// Windows uses `;`, every other JVM host uses `:`.
pub const fn separator_for(os: ClasspathOs) -> char {
    match os {
        ClasspathOs::Windows => ';',
        ClasspathOs::Unix => ':',
    }
}

/// Host family that decides the classpath separator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClasspathOs {
    /// Windows.
    Windows,
    /// Linux, macOS and the other Unix-like hosts.
    Unix,
}

impl ClasspathOs {
    /// The host this process runs on.
    pub const fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else {
            Self::Unix
        }
    }

    /// Separator this host's JVM expects.
    pub const fn separator(self) -> char {
        separator_for(self)
    }
}

/// A validated classpath.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Classpath {
    entries: Vec<PathBuf>,
    joined: OsString,
    separator: char,
}

impl Classpath {
    /// Build from absolute jar paths in launch order.
    ///
    /// Every entry must exist and be a regular file. Duplicates are removed by
    /// platform-aware key, keeping the first occurrence.
    pub fn from_paths(
        paths: impl IntoIterator<Item = PathBuf>,
        separator: char,
    ) -> Result<Self, LaunchError> {
        if separator != ';' && separator != ':' {
            return Err(LaunchError::invalid_field(
                "classpath.separator",
                "must be `;` or `:`",
            ));
        }

        let mut entries = Vec::new();
        let mut seen = HashSet::new();
        for path in paths {
            validate_entry(&path, separator)?;
            let key = path_key(&path);
            if seen.insert(key) {
                entries.push(path);
            }
        }

        let joined = join_entries(&entries, separator);
        Ok(Self {
            entries,
            joined,
            separator,
        })
    }

    /// Build from a resolved dependency set plus the client jar.
    ///
    /// Library paths come from `ResolvedArtifact::path`, which is the Maven
    /// path relative to the libraries root. The client jar is appended last
    /// (the game's own classes normally live in it), after deduplication.
    pub fn from_resolved(
        libraries_root: impl AsRef<Path>,
        dependencies: &ResolvedDependencies,
        client_jar: impl AsRef<Path>,
        separator: char,
    ) -> Result<Self, LaunchError> {
        if dependencies.is_blocked() {
            let count = dependencies
                .conflicts
                .with_severity(launcher_resolver::ConflictSeverity::Error)
                .count();
            return Err(LaunchError::BlockingConflict { count });
        }

        let root = libraries_root.as_ref();
        require_absolute("classpath.librariesRoot", root)?;

        let mut paths = Vec::with_capacity(dependencies.libraries.len() + 1);
        for artifact in &dependencies.libraries {
            let relative = Path::new(&artifact.path);
            let path =
                safe_join(root, relative).map_err(|error| LaunchError::InvalidClasspathEntry {
                    path: format!("{} ({error})", artifact.path),
                })?;
            paths.push(path);
        }
        paths.push(client_jar.as_ref().to_path_buf());
        Self::from_paths(paths, separator)
    }

    /// Absolute jar paths in launch order.
    pub fn entries(&self) -> &[PathBuf] {
        &self.entries
    }

    /// Joined value handed to `-cp`.
    pub fn joined(&self) -> &OsString {
        &self.joined
    }

    /// Lossy string form for logs and tests. Never use it to build argv.
    pub fn joined_lossy(&self) -> String {
        self.joined.to_string_lossy().into_owned()
    }

    /// Separator used for this classpath.
    pub const fn separator(&self) -> char {
        self.separator
    }

    /// True when there are no entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Re-check that every entry still exists.
    pub fn validate_exists(&self) -> Result<(), LaunchError> {
        for path in &self.entries {
            if !path.is_file() {
                return Err(LaunchError::MissingFile { path: path.clone() });
            }
        }
        Ok(())
    }
}

fn require_absolute(field: &'static str, path: &Path) -> Result<(), LaunchError> {
    if path.as_os_str().is_empty() || !path.is_absolute() {
        return Err(LaunchError::NotAbsolute {
            field,
            path: path.display().to_string(),
        });
    }
    Ok(())
}

fn validate_entry(path: &Path, separator: char) -> Result<(), LaunchError> {
    if path.as_os_str().is_empty() || !path.is_absolute() {
        return Err(LaunchError::InvalidClasspathEntry {
            path: format!("`{}` is not absolute", path.display()),
        });
    }
    let text = path.to_string_lossy();
    if text.contains(separator) {
        return Err(LaunchError::InvalidClasspathEntry {
            path: format!("`{text}` contains the classpath separator `{separator}`"),
        });
    }
    if text.contains('\0') || text.contains('\n') || text.contains('\r') {
        return Err(LaunchError::InvalidClasspathEntry {
            path: format!("`{text}` contains a control character"),
        });
    }
    if !path.is_file() {
        return Err(LaunchError::MissingFile {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

fn join_entries(entries: &[PathBuf], separator: char) -> OsString {
    let mut joined = OsString::new();
    for (index, entry) in entries.iter().enumerate() {
        if index > 0 {
            joined.push(separator.to_string());
        }
        joined.push(entry);
    }
    joined
}

fn path_key(path: &Path) -> String {
    let parts: Vec<String> = path
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(part) => {
                let text = part.to_string_lossy();
                if cfg!(windows) {
                    Some(text.to_ascii_lowercase())
                } else {
                    Some(text.into_owned())
                }
            }
            _ => None,
        })
        .collect();
    parts.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jar(root: &Path, name: &str) -> PathBuf {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, b"jar").expect("write");
        path
    }

    #[test]
    fn order_is_preserved_and_duplicates_are_dropped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = jar(dir.path(), "a/first.jar");
        let second = jar(dir.path(), "b/second.jar");
        let classpath = Classpath::from_paths(
            vec![first.clone(), second.clone(), first.clone()],
            ClasspathOs::current().separator(),
        )
        .expect("classpath");

        assert_eq!(classpath.entries(), &[first.clone(), second.clone()]);
        let separator = ClasspathOs::current().separator();
        assert_eq!(
            classpath.joined_lossy(),
            format!("{}{separator}{}", first.display(), second.display())
        );
    }

    #[test]
    fn windows_case_duplicates_are_removed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = jar(dir.path(), "Lib.jar");
        let second = jar(dir.path(), "lib.jar");
        let classpath = Classpath::from_paths(
            vec![first.clone(), second],
            ClasspathOs::current().separator(),
        )
        .expect("classpath");
        let expected = if cfg!(windows) { 1 } else { 2 };
        assert_eq!(classpath.entries().len(), expected);
    }

    #[test]
    fn missing_and_relative_entries_are_typed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("missing.jar");
        let error = Classpath::from_paths(vec![missing], ClasspathOs::current().separator())
            .expect_err("missing");
        assert!(matches!(error, LaunchError::MissingFile { .. }));

        let error =
            Classpath::from_paths(vec![PathBuf::from("relative.jar")], ':').expect_err("relative");
        assert!(matches!(error, LaunchError::InvalidClasspathEntry { .. }));
    }

    #[test]
    fn separator_inside_a_path_is_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = jar(dir.path(), "a;b.jar");
        let error = Classpath::from_paths(vec![path], ';').expect_err("separator");
        assert!(matches!(error, LaunchError::InvalidClasspathEntry { .. }));
    }

    #[test]
    fn empty_classpath_is_allowed_for_direct_process_launches() {
        let classpath = Classpath::from_paths(Vec::new(), ':').expect("empty");
        assert!(classpath.is_empty());
        assert_eq!(classpath.joined_lossy(), "");
    }

    #[test]
    fn platform_separator_matches_the_host() {
        assert_eq!(separator_for(ClasspathOs::Windows), ';');
        assert_eq!(separator_for(ClasspathOs::Unix), ':');
        assert_eq!(
            ClasspathOs::current().separator(),
            if cfg!(windows) { ';' } else { ':' }
        );
    }
}
