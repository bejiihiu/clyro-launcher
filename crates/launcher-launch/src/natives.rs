//! Per-launch native directories.
//!
//! Two launches must never share a mutable native directory: the JVM maps
//! `.dll`/`.so` files from it and Windows will not let us replace a mapped
//! file. The storage crate already owns the directory lifecycle
//! ([`NativeWorkspace`]); this module wraps it in a cheap cloneable
//! [`NativeGuard`] so the plan and the process record can both hold it while
//! the last drop (or the process-exit path) removes the tree.
//!
//! Native jars are hostile input. Extraction goes through
//! [`NativeWorkspace::extract`], which rejects traversal, absolute paths,
//! symlinks, encrypted entries, duplicates and oversized files.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use launcher_core::InstanceId;
use launcher_resolver::ResolvedDependencies;
use launcher_storage::{
    NATIVE_EXTENSIONS, NativeExtractionReport, NativeJarSpec, NativeLimits, NativeWorkspace,
};
use launcher_utils::{remove_dir_all_retry, safe_join};

use crate::error::LaunchError;

/// Label used for the launch workspace inside the natives category.
pub const LAUNCH_NATIVE_LABEL: &str = "launch";

/// A cloneable handle to one per-launch native directory.
///
/// Dropping the last clone removes the directory. [`cleanup`] removes it
/// eagerly after the child exits while other clones may still be alive; the
/// later drop is a harmless no-op.
///
/// [`cleanup`]: NativeGuard::cleanup
#[derive(Debug, Clone)]
pub struct NativeGuard {
    workspace: Arc<NativeWorkspace>,
}

impl NativeGuard {
    /// Wrap a workspace that storage already prepared.
    pub fn from_workspace(workspace: NativeWorkspace) -> Self {
        Self {
            workspace: Arc::new(workspace),
        }
    }

    /// Absolute directory the JVM should load natives from.
    pub fn path(&self) -> &Path {
        self.workspace.path()
    }

    /// Remove the directory now. Safe to call more than once.
    pub fn cleanup(&self) -> Result<(), LaunchError> {
        remove_dir_all_retry(self.workspace.path())
            .map_err(|error| LaunchError::io(self.workspace.path(), std::io::Error::other(error)))
    }
}

/// Create a fresh workspace and extract every native jar into it.
pub fn prepare(
    natives_root: impl AsRef<Path>,
    instance: &InstanceId,
    label: &str,
    jars: &[NativeJarSpec],
    limits: NativeLimits,
) -> Result<(NativeGuard, NativeExtractionReport), LaunchError> {
    let workspace = NativeWorkspace::create(natives_root, instance, label)?;
    let report = workspace.extract(jars, limits)?;
    Ok((NativeGuard::from_workspace(workspace), report))
}

/// Prepare natives from a resolved dependency set.
pub fn prepare_from_resolved(
    natives_root: impl AsRef<Path>,
    instance: &InstanceId,
    label: &str,
    libraries_root: impl AsRef<Path>,
    dependencies: &ResolvedDependencies,
    limits: NativeLimits,
) -> Result<(NativeGuard, NativeExtractionReport), LaunchError> {
    let jars = jars_from_resolved(libraries_root, dependencies)?;
    prepare(natives_root, instance, label, &jars, limits)
}

/// Turn resolved native artifacts into extraction requests.
///
/// Native jars live in the same Maven tree as launch libraries, so their
/// `ResolvedArtifact::path` is joined to the libraries root with the shared
/// path gate. Duplicate destinations are removed by case-aware key.
pub fn jars_from_resolved(
    libraries_root: impl AsRef<Path>,
    dependencies: &ResolvedDependencies,
) -> Result<Vec<NativeJarSpec>, LaunchError> {
    let root = libraries_root.as_ref();
    if root.as_os_str().is_empty() || !root.is_absolute() {
        return Err(LaunchError::NotAbsolute {
            field: "natives.librariesRoot",
            path: root.display().to_string(),
        });
    }

    let mut jars = Vec::with_capacity(dependencies.natives.len());
    let mut seen = std::collections::HashSet::new();
    for artifact in &dependencies.natives {
        let relative = Path::new(&artifact.path);
        let path = safe_join(root, relative).map_err(|error| LaunchError::InvalidField {
            field: "natives.path",
            reason: format!("`{}` is not a safe library path: {error}", artifact.path),
        })?;
        if !path.is_file() {
            return Err(LaunchError::MissingFile { path });
        }
        let key = path
            .to_string_lossy()
            .replace('\\', "/")
            .to_ascii_lowercase();
        if !seen.insert(key) {
            continue;
        }

        let mut spec = NativeJarSpec::new(path);
        if let Some(native) = &artifact.native {
            for exclude in &native.exclude {
                spec = spec.exclude(exclude.clone());
            }
        }
        jars.push(spec);
    }
    Ok(jars)
}

/// Native extensions the storage extractor accepts.
///
/// Exposed so callers can explain an empty extraction without re-implementing
/// the list.
pub const fn accepted_extensions() -> &'static [&'static str] {
    NATIVE_EXTENSIONS
}

/// Build the `-Djava.library.path=` value for one directory.
pub fn library_path_argument(directory: impl AsRef<Path>) -> String {
    format!(
        "-Djava.library.path={}",
        directory.as_ref().to_string_lossy()
    )
}

/// Absolute path of the native directory a guard owns.
pub fn guard_path(guard: &NativeGuard) -> PathBuf {
    guard.path().to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};
    use zip::write::SimpleFileOptions;

    fn zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, bytes) in entries {
            writer
                .start_file(*name, SimpleFileOptions::default())
                .expect("start file");
            writer.write_all(bytes).expect("write");
        }
        writer.finish().expect("finish").into_inner()
    }

    fn instance() -> InstanceId {
        InstanceId::parse("survival").expect("instance")
    }

    #[test]
    fn prepare_extracts_native_files_and_cleans_up() {
        let dir = tempfile::tempdir().expect("tempdir");
        let jar_path = dir.path().join("native.jar");
        std::fs::write(
            &jar_path,
            zip_bytes(&[("lwjgl.dll", b"dll"), ("license.txt", b"no")]),
        )
        .expect("jar");

        let (guard, report) = prepare(
            dir.path().join("natives"),
            &instance(),
            LAUNCH_NATIVE_LABEL,
            &[NativeJarSpec::new(jar_path)],
            NativeLimits::default(),
        )
        .expect("prepare");
        assert_eq!(report.extracted.len(), 1);
        assert!(guard.path().join("lwjgl.dll").is_file());
        let path = guard.path().to_path_buf();

        guard.cleanup().expect("cleanup");
        assert!(!path.exists());
    }

    #[test]
    fn guards_share_one_directory_until_the_last_drop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace = NativeWorkspace::create(dir.path().join("natives"), &instance(), "launch")
            .expect("workspace");
        let first = NativeGuard::from_workspace(workspace);
        let second = first.clone();
        let path = first.path().to_path_buf();
        drop(first);
        assert!(path.is_dir());
        drop(second);
        assert!(!path.exists());
    }

    #[test]
    fn library_path_argument_points_at_the_guard() {
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace = NativeWorkspace::create(dir.path().join("natives"), &instance(), "launch")
            .expect("workspace");
        let guard = NativeGuard::from_workspace(workspace);
        let argument = library_path_argument(guard.path());
        assert!(argument.starts_with("-Djava.library.path="));
        assert!(argument.ends_with(&*guard.path().to_string_lossy()));
    }
}
