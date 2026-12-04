//! Per-launch native extraction.
//!
//! A native directory is mutable by definition: the JVM loads `.dll`/`.so`/
//! `.dylib` files from it and two concurrent launches must never share one.
//! Every workspace therefore gets a fresh directory name and owns it through an
//! RAII guard.
//!
//! Jars are hostile input. Extraction only accepts plain files whose names stay
//! inside the workspace, rejects symlinks, encrypted entries, traversal and
//! duplicate paths, and skips metadata/signature blobs.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use launcher_core::InstanceId;
use launcher_utils::{canonicalize_within, case_fold_key, remove_dir_all_retry};
use zip::ZipArchive;

use crate::error::StorageError;
use crate::layout::natives_launch_dir;

/// Native file extensions that are worth extracting.
pub const NATIVE_EXTENSIONS: &[&str] = &["dll", "so", "dylib", "jnilib"];

/// Safety limits for one extraction run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeLimits {
    /// Maximum entries inspected across every jar.
    pub max_entries: usize,
    /// Maximum size of one extracted file.
    pub max_file_size: u64,
    /// Maximum total bytes extracted.
    pub max_total_bytes: u64,
}

impl Default for NativeLimits {
    fn default() -> Self {
        Self {
            max_entries: 4096,
            max_file_size: 64 * 1024 * 1024,
            max_total_bytes: 512 * 1024 * 1024,
        }
    }
}

/// One native jar to extract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeJarSpec {
    /// Jar path.
    pub path: PathBuf,
    /// Extra path prefixes to skip (metadata `extract.exclude`, typically
    /// `META-INF/`). Matching is case-insensitive and relative.
    pub excludes: Vec<String>,
}

impl NativeJarSpec {
    /// A jar with no extra exclusions.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            excludes: Vec::new(),
        }
    }

    /// Add one exclusion prefix.
    pub fn exclude(mut self, prefix: impl Into<String>) -> Self {
        self.excludes.push(prefix.into());
        self
    }
}

/// One extracted native file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeFile {
    /// Relative path inside the workspace.
    pub name: String,
    /// Bytes written.
    pub size: u64,
}

/// What an extraction produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeExtractionReport {
    /// Workspace directory.
    pub directory: PathBuf,
    /// Files that were extracted.
    pub extracted: Vec<NativeFile>,
    /// Entries intentionally skipped (directories, metadata, non-native files).
    pub skipped: usize,
}

/// A unique, owned native directory.
///
/// Dropping the workspace removes the directory tree. Call [`keep`] when the
/// caller wants to inspect it after the run.
///
/// [`keep`]: NativeWorkspace::keep
#[derive(Debug)]
pub struct NativeWorkspace {
    path: PathBuf,
    keep: bool,
}

impl NativeWorkspace {
    /// Create a fresh workspace under `<natives root>/<instance>/`.
    ///
    /// The final directory name carries a random suffix, so two launches of the
    /// same instance never collide, even when they use the same label.
    pub fn create(
        natives_root: impl AsRef<Path>,
        instance: &InstanceId,
        label: &str,
    ) -> Result<Self, StorageError> {
        if label.is_empty() || label.len() > 64 {
            return Err(StorageError::InvalidPath {
                path: label.to_owned(),
                reason: "native workspace label must be 1..=64 bytes".to_owned(),
            });
        }
        // validate through the same segment rules the layout uses
        natives_launch_dir(natives_root.as_ref(), instance, label)?;

        let unique = format!("{label}-{}", uuid::Uuid::new_v4().simple());
        let path = natives_launch_dir(natives_root, instance, &unique)?;
        let parent = path.parent().ok_or_else(|| StorageError::InvalidPath {
            path: path.display().to_string(),
            reason: "native workspace has no parent".to_owned(),
        })?;
        std::fs::create_dir_all(parent).map_err(|error| StorageError::io(parent, error))?;

        for _ in 0..4 {
            match std::fs::create_dir(&path) {
                Ok(()) => {
                    return Ok(Self { path, keep: false });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    // astronomically unlikely, but do not reuse somebody else's dir
                    continue;
                }
                Err(error) => return Err(StorageError::io(&path, error)),
            }
        }
        Err(StorageError::Conflict {
            path,
            reason: "could not allocate a unique native workspace".to_owned(),
        })
    }

    /// Workspace directory.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Extract every native entry from `jars` into this workspace.
    pub fn extract(
        &self,
        jars: &[NativeJarSpec],
        limits: NativeLimits,
    ) -> Result<NativeExtractionReport, StorageError> {
        let mut report = NativeExtractionReport {
            directory: self.path.clone(),
            extracted: Vec::new(),
            skipped: 0,
        };
        let mut seen: HashSet<String> = HashSet::new();
        let mut entries = 0usize;
        let mut total = 0u64;

        for jar in jars {
            extract_jar(
                &self.path,
                jar,
                limits,
                &mut seen,
                &mut entries,
                &mut total,
                &mut report,
            )?;
        }

        report
            .extracted
            .sort_by(|left, right| left.name.cmp(&right.name));
        Ok(report)
    }

    /// Keep the directory after this workspace is dropped.
    pub fn keep(mut self) -> PathBuf {
        self.keep = true;
        self.path.clone()
    }
}

impl Drop for NativeWorkspace {
    fn drop(&mut self) {
        if !self.keep
            && let Err(error) = remove_dir_all_retry(&self.path)
        {
            tracing::warn!(
                path = %self.path.display(),
                %error,
                "could not clean up the native workspace; a later pass will retry"
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn extract_jar(
    workspace: &Path,
    jar: &NativeJarSpec,
    limits: NativeLimits,
    seen: &mut HashSet<String>,
    entries: &mut usize,
    total: &mut u64,
    report: &mut NativeExtractionReport,
) -> Result<(), StorageError> {
    let file =
        std::fs::File::open(&jar.path).map_err(|error| StorageError::io(&jar.path, error))?;
    let mut archive = ZipArchive::new(file).map_err(|error| StorageError::Archive {
        path: jar.path.clone(),
        reason: error.to_string(),
    })?;

    for index in 0..archive.len() {
        *entries += 1;
        if *entries > limits.max_entries {
            return Err(StorageError::Archive {
                path: jar.path.clone(),
                reason: format!("archive has more than {} entries", limits.max_entries),
            });
        }

        let mut entry = archive
            .by_index(index)
            .map_err(|error| StorageError::Archive {
                path: jar.path.clone(),
                reason: error.to_string(),
            })?;

        if entry.is_dir() {
            report.skipped += 1;
            continue;
        }
        if entry.encrypted() {
            return Err(StorageError::Archive {
                path: jar.path.clone(),
                reason: "encrypted native entry".to_owned(),
            });
        }
        if entry.is_symlink() {
            return Err(StorageError::Archive {
                path: jar.path.clone(),
                reason: "symlink native entry".to_owned(),
            });
        }

        let raw_name = entry
            .name()
            .map_err(|error| StorageError::Archive {
                path: jar.path.clone(),
                reason: format!("native entry name is not valid: {error}"),
            })?
            .into_owned();
        let name = raw_name.replace('\\', "/");
        if !is_plain_relative(&name) {
            return Err(StorageError::Archive {
                path: jar.path.clone(),
                reason: format!("unsafe native entry `{name}`"),
            });
        }
        if is_skipped(&name, &jar.excludes) {
            report.skipped += 1;
            continue;
        }
        if !has_native_extension(&name) {
            report.skipped += 1;
            continue;
        }

        let key = case_fold_key(Path::new(&name)).map_err(|error| StorageError::InvalidPath {
            path: name.clone(),
            reason: error.to_string(),
        })?;
        if !seen.insert(key) {
            return Err(StorageError::Archive {
                path: jar.path.clone(),
                reason: format!("duplicate native entry `{name}`"),
            });
        }

        if entry.size() > limits.max_file_size {
            return Err(StorageError::Archive {
                path: jar.path.clone(),
                reason: format!("native entry `{name}` is larger than the per-file limit"),
            });
        }
        *total = total.saturating_add(entry.size());
        if *total > limits.max_total_bytes {
            return Err(StorageError::Archive {
                path: jar.path.clone(),
                reason: "native entries exceed the total size limit".to_owned(),
            });
        }

        if let Some(mode) = entry.unix_mode()
            && !is_regular_mode(mode)
        {
            return Err(StorageError::Archive {
                path: jar.path.clone(),
                reason: format!("native entry `{name}` has a special file mode"),
            });
        }

        let destination = canonicalize_within(workspace, Path::new(&name))?;
        let parent = destination
            .parent()
            .ok_or_else(|| StorageError::InvalidPath {
                path: name.clone(),
                reason: "native entry has no parent directory".to_owned(),
            })?;
        std::fs::create_dir_all(parent).map_err(|error| StorageError::io(parent, error))?;

        let declared = entry.size();
        let mut bytes = Vec::new();
        entry
            .by_ref()
            .take(limits.max_file_size.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|error| StorageError::Archive {
                path: jar.path.clone(),
                reason: format!("cannot read native entry `{name}`: {error}"),
            })?;
        if bytes.len() as u64 != declared {
            return Err(StorageError::Archive {
                path: jar.path.clone(),
                reason: format!(
                    "native entry `{name}` declared {declared} bytes but produced {}",
                    bytes.len()
                ),
            });
        }

        let mut output = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&destination)
            .map_err(|error| StorageError::io(&destination, error))?;
        output
            .write_all(&bytes)
            .map_err(|error| StorageError::io(&destination, error))?;
        output
            .flush()
            .map_err(|error| StorageError::io(&destination, error))?;
        report.extracted.push(NativeFile {
            name,
            size: bytes.len() as u64,
        });
    }

    Ok(())
}

fn is_plain_relative(name: &str) -> bool {
    if name.is_empty() || name.starts_with('/') || name.starts_with('\\') {
        return false;
    }
    launcher_utils::validate_relative_path(Path::new(name)).is_ok()
}

fn is_skipped(name: &str, excludes: &[String]) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower
        .split('/')
        .next()
        .is_some_and(|first| first.eq_ignore_ascii_case("META-INF"))
    {
        return true;
    }
    if lower.ends_with(".sf")
        || lower.ends_with(".rsa")
        || lower.ends_with(".dsa")
        || lower.ends_with(".ec")
    {
        return true;
    }
    excludes.iter().any(|exclude| {
        let prefix = exclude.trim_start_matches(['/', '\\']).to_ascii_lowercase();
        !prefix.is_empty() && lower.starts_with(&prefix)
    })
}

fn has_native_extension(name: &str) -> bool {
    let Some((_, extension)) = name.rsplit_once('.') else {
        return false;
    };
    NATIVE_EXTENSIONS
        .iter()
        .any(|native| extension.eq_ignore_ascii_case(native))
}

fn is_regular_mode(mode: u32) -> bool {
    let kind = mode & 0o170000;
    kind == 0 || kind == 0o100000
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use zip::write::SimpleFileOptions;

    fn zip_bytes(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, bytes, mode) in entries {
            let base = SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated)
                .system(zip::System::Unix);
            // zip's unix_permissions masks the file type bits; use the raw
            // external attributes when the fixture wants a symlink
            let options = if mode & 0o170000 != 0 {
                base.external_attributes(mode << 16)
            } else {
                base.unix_permissions(*mode)
            };
            writer.start_file(*name, options).expect("start file");
            writer.write_all(bytes).expect("write entry");
        }
        writer.finish().expect("finish").into_inner()
    }

    fn write_jar(directory: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = directory.join(name);
        std::fs::write(&path, bytes).expect("write jar");
        path
    }

    fn instance() -> InstanceId {
        InstanceId::parse("survival").expect("instance")
    }

    #[test]
    fn extracts_only_native_files_and_skips_metadata() {
        let dir = tempfile::tempdir().expect("tempdir");
        let jar = write_jar(
            dir.path(),
            "native.jar",
            &zip_bytes(&[
                ("lwjgl.dll", b"dll", 0o644),
                ("lib/lwjgl.so", b"so", 0o644),
                ("META-INF/MANIFEST.MF", b"manifest", 0o644),
                ("META-INF/KEY.SF", b"signature", 0o644),
                ("LICENSE", b"license", 0o644),
                ("folder/", b"", 0o755),
            ]),
        );

        let workspace = NativeWorkspace::create(dir.path().join("natives"), &instance(), "launch")
            .expect("workspace");
        let report = workspace
            .extract(&[NativeJarSpec::new(jar)], NativeLimits::default())
            .expect("extract");
        assert_eq!(report.extracted.len(), 2);
        assert_eq!(
            std::fs::read(workspace.path().join("lwjgl.dll")).expect("read"),
            b"dll"
        );
        assert_eq!(
            std::fs::read(workspace.path().join("lib/lwjgl.so")).expect("read"),
            b"so"
        );
        assert!(!workspace.path().join("META-INF").exists());
        assert!(!workspace.path().join("LICENSE").exists());
        assert!(report.skipped >= 3);
    }

    #[test]
    fn traversal_absolute_and_symlink_entries_are_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let natives = dir.path().join("natives");
        let workspace =
            NativeWorkspace::create(&natives, &instance(), "launch").expect("workspace");

        for (label, entry) in [
            ("traversal", "../evil.dll"),
            ("absolute", "/evil.dll"),
            ("windows", "..\\evil.dll"),
        ] {
            let jar = write_jar(
                dir.path(),
                &format!("{label}.jar"),
                &zip_bytes(&[(entry, b"evil", 0o644)]),
            );
            let error = workspace
                .extract(&[NativeJarSpec::new(jar)], NativeLimits::default())
                .expect_err(label);
            assert!(matches!(error, StorageError::Archive { .. }));
        }

        let link_jar = write_jar(
            dir.path(),
            "link.jar",
            &zip_bytes(&[("link.dll", b"../outside", 0o120777)]),
        );
        let error = workspace
            .extract(&[NativeJarSpec::new(link_jar)], NativeLimits::default())
            .expect_err("symlink");
        assert!(matches!(error, StorageError::Archive { .. }));
        assert!(!dir.path().join("evil.dll").exists());
    }

    #[test]
    fn duplicate_native_entries_are_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace = NativeWorkspace::create(dir.path().join("natives"), &instance(), "launch")
            .expect("workspace");
        let jar = write_jar(
            dir.path(),
            "dup.jar",
            &zip_bytes(&[("a.dll", b"one", 0o644), ("A.DLL", b"two", 0o644)]),
        );
        let error = workspace
            .extract(&[NativeJarSpec::new(jar)], NativeLimits::default())
            .expect_err("duplicate");
        assert!(matches!(error, StorageError::Archive { .. }));
    }

    #[test]
    fn workspaces_are_unique_and_cleanup_on_drop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("natives");
        let first = NativeWorkspace::create(&root, &instance(), "launch").expect("first");
        let second = NativeWorkspace::create(&root, &instance(), "launch").expect("second");
        assert_ne!(first.path(), second.path());
        assert!(first.path().is_dir());
        assert!(second.path().is_dir());

        std::fs::write(first.path().join("loaded.dll"), b"loaded").expect("write");
        let first_path = first.path().to_path_buf();
        drop(first);
        assert!(!first_path.exists());
        assert!(second.path().is_dir());
    }

    #[test]
    fn keep_leaves_the_tree_for_inspection() {
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace = NativeWorkspace::create(dir.path().join("natives"), &instance(), "launch")
            .expect("workspace");
        let path = workspace.keep();
        assert!(path.is_dir());
        std::fs::remove_dir_all(path).expect("cleanup");
    }

    #[test]
    fn limits_reject_oversized_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace = NativeWorkspace::create(dir.path().join("natives"), &instance(), "launch")
            .expect("workspace");
        let jar = write_jar(
            dir.path(),
            "big.jar",
            &zip_bytes(&[("big.dll", &[0u8; 128], 0o644)]),
        );
        let limits = NativeLimits {
            max_file_size: 64,
            ..NativeLimits::default()
        };
        let error = workspace
            .extract(&[NativeJarSpec::new(jar)], limits)
            .expect_err("too big");
        assert!(matches!(error, StorageError::Archive { .. }));
    }

    #[test]
    fn metadata_excludes_are_honoured() {
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace = NativeWorkspace::create(dir.path().join("natives"), &instance(), "launch")
            .expect("workspace");
        let jar = write_jar(
            dir.path(),
            "exclude.jar",
            &zip_bytes(&[
                ("custom/skip.dll", b"skip", 0o644),
                ("keep.dll", b"keep", 0o644),
            ]),
        );
        let report = workspace
            .extract(
                &[NativeJarSpec::new(jar).exclude("custom/")],
                NativeLimits::default(),
            )
            .expect("extract");
        assert_eq!(report.extracted.len(), 1);
        assert!(!workspace.path().join("custom/skip.dll").exists());
        assert!(workspace.path().join("keep.dll").is_file());
    }
}
