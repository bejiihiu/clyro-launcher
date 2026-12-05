//! System Java discovery.
//!
//! Discovery is deliberately conservative. It looks at `JAVA_HOME`, every `PATH`
//! entry, the conventional install directories for the host OS and the
//! launcher-managed runtimes root. It never falls back to a full disk scan, and
//! while scanning a root it follows a directory symlink only when the resolved
//! target is still inside that root.
//!
//! A home that looks broken (no `release`, probe fails, `bin/java` missing) is a
//! warning, not a discovery failure: one bad install must not hide the others.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use launcher_db::RuntimeSource;

use crate::java::{
    JavaProbe, JavaRuntime, ProcessJavaProbe, detect_without_exec, home_installed_at,
    resolve_java_executable, runtime_from_probe,
};

/// A candidate home that could not be turned into a runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryWarning {
    /// Directory that looked like a Java home.
    pub path: PathBuf,
    /// Why it was skipped.
    pub message: String,
}

/// Everything discovery found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscoveryReport {
    /// Usable runtimes, deduplicated by canonical home and full version.
    pub runtimes: Vec<JavaRuntime>,
    /// Non-fatal problems.
    pub warnings: Vec<DiscoveryWarning>,
    /// Managed runtimes root that was scanned, when one was configured.
    pub managed_root: Option<PathBuf>,
}

/// Inputs for one discovery run. Tests build this explicitly instead of
/// mutating process-global environment variables.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscoveryConfig {
    /// Value of `JAVA_HOME`, when set.
    pub java_home: Option<PathBuf>,
    /// Directories from `PATH`.
    pub path_dirs: Vec<PathBuf>,
    /// Install roots to walk.
    pub roots: Vec<PathBuf>,
    /// Launcher-managed runtimes root.
    pub managed_root: Option<PathBuf>,
    /// Directory levels to descend below each root.
    pub max_depth: usize,
}

impl DiscoveryConfig {
    /// Empty configuration with the default scan depth.
    pub fn new() -> Self {
        Self {
            java_home: None,
            path_dirs: Vec::new(),
            roots: Vec::new(),
            managed_root: None,
            max_depth: 3,
        }
    }

    /// Build from `JAVA_HOME`, `PATH` and the conventional OS roots.
    pub fn from_environment(managed_root: Option<PathBuf>) -> Self {
        Self {
            java_home: std::env::var_os("JAVA_HOME").map(PathBuf::from),
            path_dirs: std::env::var_os("PATH")
                .map(|path| std::env::split_paths(&path).collect())
                .unwrap_or_default(),
            roots: default_os_roots(),
            managed_root,
            max_depth: 3,
        }
    }

    /// Replace `JAVA_HOME`.
    #[must_use]
    pub fn with_java_home(mut self, home: impl Into<PathBuf>) -> Self {
        self.java_home = Some(home.into());
        self
    }

    /// Replace the `PATH` directories.
    #[must_use]
    pub fn with_path_dirs(mut self, dirs: impl IntoIterator<Item = PathBuf>) -> Self {
        self.path_dirs = dirs.into_iter().collect();
        self
    }

    /// Replace the install roots.
    #[must_use]
    pub fn with_roots(mut self, roots: impl IntoIterator<Item = PathBuf>) -> Self {
        self.roots = roots.into_iter().collect();
        self
    }

    /// Set the managed runtimes root.
    #[must_use]
    pub fn with_managed_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.managed_root = Some(root.into());
        self
    }

    /// Change the scan depth.
    #[must_use]
    pub const fn with_max_depth(mut self, depth: usize) -> Self {
        self.max_depth = depth;
        self
    }
}

/// Conventional install roots for the host OS.
pub fn default_os_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut push = |path: PathBuf| {
        if !roots.contains(&path) {
            roots.push(path);
        }
    };

    if cfg!(windows) {
        for variable in ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"] {
            if let Some(base) = std::env::var_os(variable) {
                let base = PathBuf::from(base);
                push(base.join("Java"));
                push(base.join("Eclipse Adoptium"));
                push(base.join("Zulu"));
                push(base.join("Microsoft"));
            }
        }
        for variable in ["LOCALAPPDATA", "USERPROFILE"] {
            if let Some(base) = std::env::var_os(variable) {
                let base = PathBuf::from(base);
                push(base.join("Programs").join("Eclipse Adoptium"));
                push(base.join(".jdks"));
            }
        }
    } else if cfg!(target_os = "macos") {
        push(PathBuf::from("/Library/Java/JavaVirtualMachines"));
        push(PathBuf::from("/System/Library/Java/JavaVirtualMachines"));
        if let Some(home) = std::env::var_os("HOME") {
            push(PathBuf::from(home).join("Library/Java/JavaVirtualMachines"));
        }
    } else {
        push(PathBuf::from("/usr/lib/jvm"));
        push(PathBuf::from("/usr/java"));
        push(PathBuf::from("/opt/java"));
        push(PathBuf::from("/opt"));
    }
    roots
}

/// Discover runtimes with the production probe.
pub fn discover_system(managed_root: Option<PathBuf>) -> DiscoveryReport {
    let config = DiscoveryConfig::from_environment(managed_root);
    discover(&config, &ProcessJavaProbe)
}

/// Discover runtimes using the supplied probe.
pub fn discover(config: &DiscoveryConfig, probe: &dyn JavaProbe) -> DiscoveryReport {
    let mut report = DiscoveryReport {
        managed_root: config.managed_root.clone(),
        ..DiscoveryReport::default()
    };
    let managed_root = config
        .managed_root
        .as_deref()
        .and_then(|root| std::fs::canonicalize(root).ok());

    let mut seen: HashSet<(String, String)> = HashSet::new();

    // explicit JAVA_HOME first: the user's choice wins over a PATH duplicate
    if let Some(home) = config.java_home.as_deref()
        && let Some(runtime) =
            inspect_home(home, managed_root.as_deref(), probe, &mut report.warnings)
        && accept(&runtime, &mut seen)
    {
        report.runtimes.push(runtime);
    }

    for dir in &config.path_dirs {
        let Some(home) = path_home(dir) else {
            continue;
        };
        if let Some(runtime) =
            inspect_home(&home, managed_root.as_deref(), probe, &mut report.warnings)
            && accept(&runtime, &mut seen)
        {
            report.runtimes.push(runtime);
        }
    }

    for root in &config.roots {
        scan_root(
            root,
            config.max_depth,
            managed_root.as_deref(),
            probe,
            &mut report,
            &mut seen,
        );
    }

    report.runtimes.sort_by(|left, right| {
        left.major
            .cmp(&right.major)
            .then_with(|| left.full_version.cmp(&right.full_version))
            .then_with(|| left.home.cmp(&right.home))
    });
    report
}

/// Turn one `PATH` entry into a java home.
fn path_home(dir: &Path) -> Option<PathBuf> {
    if dir.join("bin").join(java_name()).is_file() {
        return Some(dir.to_path_buf());
    }
    if dir.file_name().is_some_and(|name| name == "bin")
        && let Some(parent) = dir.parent()
        && dir.join(java_name()).is_file()
    {
        return Some(parent.to_path_buf());
    }
    None
}

fn java_name() -> &'static str {
    if cfg!(windows) { "java.exe" } else { "java" }
}

fn accept(runtime: &JavaRuntime, seen: &mut HashSet<(String, String)>) -> bool {
    let home_key = runtime.home.to_string_lossy().to_lowercase();
    seen.insert((home_key, runtime.full_version.to_lowercase()))
}

fn scan_root(
    root: &Path,
    max_depth: usize,
    managed_root: Option<&Path>,
    probe: &dyn JavaProbe,
    report: &mut DiscoveryReport,
    seen: &mut HashSet<(String, String)>,
) {
    let canonical_root = match std::fs::canonicalize(root) {
        Ok(path) => path,
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                report.warnings.push(DiscoveryWarning {
                    path: root.to_path_buf(),
                    message: format!("cannot read install root: {error}"),
                });
            }
            return;
        }
    };
    if !canonical_root.is_dir() {
        return;
    }

    let mut visited = HashSet::new();
    walk(
        &canonical_root,
        &canonical_root,
        max_depth,
        managed_root,
        probe,
        report,
        seen,
        &mut visited,
    );
}

#[allow(clippy::too_many_arguments)]
fn walk(
    canonical_root: &Path,
    dir: &Path,
    depth: usize,
    managed_root: Option<&Path>,
    probe: &dyn JavaProbe,
    report: &mut DiscoveryReport,
    seen: &mut HashSet<(String, String)>,
    visited: &mut HashSet<PathBuf>,
) {
    if !visited.insert(dir.to_path_buf()) {
        return;
    }

    if resolve_java_executable(dir).is_ok() {
        if let Some(runtime) = inspect_home(dir, managed_root, probe, &mut report.warnings)
            && accept(&runtime, seen)
        {
            report.runtimes.push(runtime);
        }
        return;
    }

    if depth == 0 {
        return;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            report.warnings.push(DiscoveryWarning {
                path: dir.to_path_buf(),
                message: format!("cannot read directory: {error}"),
            });
            return;
        }
    };
    let mut children: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                report.warnings.push(DiscoveryWarning {
                    path: dir.to_path_buf(),
                    message: format!("cannot read directory entry: {error}"),
                });
                continue;
            }
        };
        let path = entry.path();
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(error) => {
                report.warnings.push(DiscoveryWarning {
                    path: path.clone(),
                    message: format!("cannot stat entry: {error}"),
                });
                continue;
            }
        };
        if file_type.is_symlink() {
            // follow only when the target stays inside the root we were given
            match std::fs::canonicalize(&path) {
                Ok(target) if target.starts_with(canonical_root) && target.is_dir() => {
                    children.push(target);
                }
                Ok(_) => {}
                Err(error) => report.warnings.push(DiscoveryWarning {
                    path: path.clone(),
                    message: format!("cannot resolve symlink: {error}"),
                }),
            }
        } else if file_type.is_dir() {
            children.push(path);
        }
    }
    children.sort();
    for child in children {
        walk(
            canonical_root,
            &child,
            depth - 1,
            managed_root,
            probe,
            report,
            seen,
            visited,
        );
    }
}

fn inspect_home(
    home: &Path,
    managed_root: Option<&Path>,
    probe: &dyn JavaProbe,
    warnings: &mut Vec<DiscoveryWarning>,
) -> Option<JavaRuntime> {
    let canonical_home = match std::fs::canonicalize(home) {
        Ok(path) => path,
        Err(error) => {
            push_warning(warnings, home, format!("cannot resolve java home: {error}"));
            return None;
        }
    };
    let source = match managed_root {
        Some(root) if canonical_home.starts_with(root) => RuntimeSource::Managed,
        _ => RuntimeSource::System,
    };
    let installed_at = home_installed_at(&canonical_home);

    match detect_without_exec(&canonical_home, source, installed_at) {
        Ok(runtime) => Some(runtime),
        Err(error) => {
            // no release file: try the probe before giving up
            let executable = match resolve_java_executable(&canonical_home) {
                Ok(executable) => executable,
                Err(inner) => {
                    push_warning(warnings, home, inner.to_string());
                    return None;
                }
            };
            let output = match probe.probe(&executable) {
                Ok(output) => output,
                Err(inner) => {
                    push_warning(warnings, home, format!("{error}; probe failed: {inner}"));
                    return None;
                }
            };
            match runtime_from_probe(&canonical_home, executable, &output, source, installed_at) {
                Ok(runtime) => Some(runtime),
                Err(inner) => {
                    push_warning(warnings, home, inner.to_string());
                    None
                }
            }
        }
    }
}

fn push_warning(warnings: &mut Vec<DiscoveryWarning>, path: &Path, message: String) {
    warnings.push(DiscoveryWarning {
        path: path.to_path_buf(),
        message,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::java::{ProbeError, ProbeOutput};

    struct CannedProbe {
        output: ProbeOutput,
    }

    impl JavaProbe for CannedProbe {
        fn probe(&self, _executable: &Path) -> Result<ProbeOutput, ProbeError> {
            Ok(self.output.clone())
        }
    }

    struct FailingProbe;

    impl JavaProbe for FailingProbe {
        fn probe(&self, executable: &Path) -> Result<ProbeOutput, ProbeError> {
            Err(ProbeError::Spawn {
                path: executable.to_path_buf(),
                message: "not installed".to_owned(),
            })
        }
    }

    fn fake_home(root: &Path, name: &str, version: Option<&str>) -> PathBuf {
        let home = root.join(name);
        std::fs::create_dir_all(home.join("bin")).expect("bin");
        let java = home.join("bin").join(java_name());
        std::fs::write(&java, b"fake java").expect("java");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&java).expect("meta").permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&java, permissions).expect("chmod");
        }
        if let Some(version) = version {
            std::fs::write(
                home.join("release"),
                format!(
                    "IMPLEMENTOR=\"Eclipse Adoptium\"\nJAVA_VERSION=\"{version}\"\nOS_ARCH=\"x86_64\"\n"
                ),
            )
            .expect("release");
        }
        home
    }

    #[test]
    fn discovers_roots_and_java_home_without_running_java() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("jvms");
        let a = std::fs::canonicalize(fake_home(&root, "jdk-17", Some("17.0.13.1+2")))
            .expect("canonical a");
        let b = std::fs::canonicalize(fake_home(&root, "jdk-21", Some("21.0.13.1+2")))
            .expect("canonical b");
        let extra = std::fs::canonicalize(fake_home(
            &dir.path().join("extras"),
            "jdk-8",
            Some("8u302"),
        ))
        .expect("canonical extra");

        let config = DiscoveryConfig::new()
            .with_java_home(&extra)
            .with_roots([root])
            .with_max_depth(2);
        let report = discover(&config, &FailingProbe);
        let homes: Vec<_> = report
            .runtimes
            .iter()
            .map(|runtime| &runtime.home)
            .collect();
        assert!(homes.contains(&&a), "{homes:?}");
        assert!(homes.contains(&&b), "{homes:?}");
        assert!(homes.contains(&&extra), "{homes:?}");
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    }

    #[test]
    fn probe_is_the_fallback_when_release_is_missing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("jvms");
        fake_home(&root, "jdk-21", None);
        let probe = CannedProbe {
            output: ProbeOutput {
                stdout: String::new(),
                stderr: "    java.version = 21.0.2\n    java.vendor = Eclipse Adoptium\n    os.arch = x86_64\n".to_owned(),
                status: Some(0),
            },
        };
        let report = discover(&DiscoveryConfig::new().with_roots([root]), &probe);
        assert_eq!(report.runtimes.len(), 1);
        assert_eq!(report.runtimes[0].major, 21);
        assert_eq!(report.runtimes[0].vendor, "temurin");
    }

    #[test]
    fn broken_homes_are_warnings_and_do_not_hide_good_ones() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("jvms");
        fake_home(&root, "broken", None);
        fake_home(&root, "good", Some("17.0.2"));
        let report = discover(&DiscoveryConfig::new().with_roots([root]), &FailingProbe);
        assert_eq!(report.runtimes.len(), 1);
        assert_eq!(report.runtimes[0].major, 17);
        assert_eq!(report.warnings.len(), 1);
        assert!(report.warnings[0].message.contains("probe failed"));
    }

    #[test]
    fn deduplicates_the_same_home_reached_twice() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("jvms");
        let home = fake_home(&root, "jdk-21", Some("21.0.13.1+2"));
        let config = DiscoveryConfig::new()
            .with_java_home(&home)
            .with_roots([root.clone(), root])
            .with_max_depth(2);
        let report = discover(&config, &FailingProbe);
        assert_eq!(report.runtimes.len(), 1);
    }

    #[test]
    fn managed_root_marks_runtimes_as_managed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("runtimes");
        fake_home(&root.join("windows-x64"), "java-21", Some("21.0.13.1-1"));
        let report = discover(
            &DiscoveryConfig::new()
                .with_managed_root(&root)
                .with_roots([root.clone()])
                .with_max_depth(3),
            &FailingProbe,
        );
        assert_eq!(report.runtimes.len(), 1);
        assert_eq!(report.runtimes[0].source, RuntimeSource::Managed);
    }

    #[cfg(unix)]
    #[test]
    fn follows_symlinks_only_inside_the_root() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("jvms");
        std::fs::create_dir_all(&root).expect("root");
        let inside = fake_home(&root.join("store"), "jdk-17", Some("17.0.2"));
        let outside = fake_home(&dir.path().join("outside"), "jdk-21", Some("21.0.2"));
        symlink(
            inside.strip_prefix(&root).expect("inside stays under root"),
            root.join("inside-link"),
        )
        .expect("inside link");
        symlink(&outside, root.join("outside-link")).expect("outside link");

        let report = discover(&DiscoveryConfig::new().with_roots([root]), &FailingProbe);
        let majors: Vec<u32> = report.runtimes.iter().map(|r| r.major).collect();
        assert!(majors.contains(&17), "{majors:?}");
        assert!(
            !majors.contains(&21),
            "symlink escape was followed: {majors:?}"
        );
    }
}
