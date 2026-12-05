//! Java runtimes, version strings and the probe fallback.
//!
//! Detection never spawns a process unless the caller asks for it: every JRE
//! and JDK ships a `release` file, so discovery reads that first and only
//! falls back to `java -XshowSettings:properties -version` when the file is
//! missing or unreadable. The probe sits behind [`JavaProbe`] so tests can
//! inject a double without running a real JVM.
//!
//! Version strings are parsed locally instead of through `semver`: Java itself
//! uses `8u302`, `1.8.0_302`, `17.0.2`, `21.0.1+12-LTS` and Mojang's
//! `25.0.5.1-1`. They all reduce to the same ordered tuple.

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;
use std::time::UNIX_EPOCH;

use launcher_db::{RuntimeImageType, RuntimeSource};
use launcher_storage::{normalize_arch, normalize_os};
use launcher_utils::now_unix;
use thiserror::Error;

use crate::error::RuntimeError;

/// A parsed Java version with an ordering that matches how JVMs age.
///
/// `security` is the update/security number (`302` in `8u302`, `2` in
/// `17.0.2`); `patch` is the fourth component Mojang uses (`1` in
/// `21.0.13.1`); `build` is the `+2` part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JavaVersion {
    /// Feature release (`8`, `17`, `21`).
    pub major: u32,
    /// Interim release, normally zero.
    pub minor: u32,
    /// Update/security release.
    pub security: u32,
    /// Fourth numeric component when present.
    pub patch: u32,
    /// Build number from `+N`, `-N` or `-bNN`.
    pub build: u32,
    /// True for `-ea`, `-pre`, `-rc` and similar suffixes.
    pub pre_release: bool,
    /// Original text, preserved for display and diagnostics.
    pub raw: String,
}

impl JavaVersion {
    /// Parse any of the version spellings Minecraft, Mojang and Adoptium use.
    pub fn parse(value: &str) -> Result<Self, RuntimeError> {
        let raw = value.trim();
        if raw.is_empty() {
            return Err(RuntimeError::InvalidVersion {
                value: value.to_owned(),
            });
        }

        let mut text = raw.to_owned();
        let mut pre_release = false;
        let mut build = 0;
        let lower = text.to_ascii_lowercase();

        // build/pre-release suffixes: `+12-LTS`, `-1`, `-b08`, `-ea`
        if let Some((head, tail)) = text
            .split_once('+')
            .map(|(head, tail)| (head.to_owned(), tail.to_owned()))
        {
            text = head;
            let tail_lower = tail.to_ascii_lowercase();
            build = leading_number(&tail_lower).unwrap_or(0);
            if is_prerelease(&tail_lower) {
                pre_release = true;
            }
        } else if let Some((head, tail)) = text
            .rsplit_once('-')
            .map(|(head, tail)| (head.to_owned(), tail.to_owned()))
        {
            let tail_lower = tail.to_ascii_lowercase();
            if let Some(number) = leading_number(&tail_lower) {
                text = head;
                build = number;
            } else if let Some(number) = tail_lower.strip_prefix('b').and_then(leading_number) {
                text = head;
                build = number;
            } else {
                text = head;
                pre_release = is_prerelease(&tail_lower) || !tail_lower.is_empty();
            }
        }

        // legacy `8u302` / `1.8.0_302`
        let mut update = None;
        if let Some((head, tail)) = text
            .split_once('_')
            .map(|(head, tail)| (head.to_owned(), tail.to_owned()))
        {
            update = Some(parse_number(&tail, value)?);
            text = head;
        }
        if let Some(index) = text.find(['u', 'U']) {
            let head = text[..index].to_owned();
            let tail = text[index + 1..].to_owned();
            if !tail.is_empty() {
                update = Some(parse_number(&tail, value)?);
                text = head;
            }
        }

        let mut parts = Vec::new();
        for part in text.split('.') {
            if part.is_empty() {
                return Err(RuntimeError::InvalidVersion {
                    value: value.to_owned(),
                });
            }
            parts.push(parse_number(part, value)?);
        }
        if parts.is_empty() {
            return Err(RuntimeError::InvalidVersion {
                value: value.to_owned(),
            });
        }

        let (major, minor, security, patch) = if parts.len() >= 2 && parts[0] == 1 {
            // `1.8.0_302`: the leading 1 is a namespace, not the feature release
            let major = parts[1];
            let minor = parts.get(2).copied().unwrap_or(0);
            let security = update.unwrap_or_else(|| parts.get(3).copied().unwrap_or(0));
            let patch = if update.is_some() {
                parts.get(3).copied().unwrap_or(0)
            } else {
                parts.get(4).copied().unwrap_or(0)
            };
            (major, minor, security, patch)
        } else {
            let major = parts[0];
            let minor = parts.get(1).copied().unwrap_or(0);
            let security = update.unwrap_or_else(|| parts.get(2).copied().unwrap_or(0));
            let patch = if update.is_some() {
                parts.get(2).copied().unwrap_or(0)
            } else {
                parts.get(3).copied().unwrap_or(0)
            };
            (major, minor, security, patch)
        };

        if major == 0 {
            return Err(RuntimeError::InvalidVersion {
                value: value.to_owned(),
            });
        }
        if lower.contains("snapshot") {
            pre_release = true;
        }

        Ok(Self {
            major,
            minor,
            security,
            patch,
            build,
            pre_release,
            raw: raw.to_owned(),
        })
    }

    /// Tuple used for "highest patch wins" comparisons.
    pub const fn sort_key(&self) -> (u32, u32, u32, u32, u32) {
        (
            self.major,
            self.minor,
            self.security,
            self.patch,
            self.build,
        )
    }
}

impl fmt::Display for JavaVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

impl FromStr for JavaVersion {
    type Err = RuntimeError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

fn parse_number(text: &str, whole: &str) -> Result<u32, RuntimeError> {
    text.trim()
        .parse::<u32>()
        .map_err(|_| RuntimeError::InvalidVersion {
            value: whole.to_owned(),
        })
}

fn leading_number(text: &str) -> Option<u32> {
    let digits: String = text.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

fn is_prerelease(text: &str) -> bool {
    ["ea", "pre", "rc", "beta", "alpha", "snapshot"]
        .iter()
        .any(|marker| text.contains(marker))
}

/// Fields read from a JDK `release` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseFile {
    /// Parsed `JAVA_VERSION`.
    pub version: JavaVersion,
    /// `IMPLEMENTOR`, when present.
    pub implementor: Option<String>,
    /// `OS_ARCH`, when present.
    pub os_arch: Option<String>,
    /// `OS_NAME`, when present.
    pub os_name: Option<String>,
}

/// Parse a `release` file. Unknown keys are ignored.
pub fn parse_release(text: &str) -> Result<ReleaseFile, RuntimeError> {
    let mut java_version = None;
    let mut implementor = None;
    let mut os_arch = None;
    let mut os_name = None;

    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim().trim_matches('"').trim();
        match key.trim() {
            "JAVA_VERSION" => java_version = Some(value.to_owned()),
            "IMPLEMENTOR" | "JAVA_VENDOR" => {
                if implementor.is_none() {
                    implementor = Some(value.to_owned());
                }
            }
            "OS_ARCH" => os_arch = Some(value.to_owned()),
            "OS_NAME" => os_name = Some(value.to_owned()),
            _ => {}
        }
    }

    let raw = java_version.ok_or_else(|| RuntimeError::InvalidRuntime {
        path: PathBuf::from("release"),
        reason: "release file has no JAVA_VERSION".to_owned(),
    })?;
    Ok(ReleaseFile {
        version: JavaVersion::parse(&raw)?,
        implementor,
        os_arch,
        os_name,
    })
}

/// One Java installation owned by the launcher, the system or the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JavaRuntime {
    /// Absolute path to `bin/java` or `bin/java.exe`.
    pub path: PathBuf,
    /// Absolute java home directory.
    pub home: PathBuf,
    /// Feature release used for compatibility checks.
    pub major: u32,
    /// Full version string (`21.0.13.1-1`).
    pub full_version: String,
    /// Vendor slug (`temurin`, `zulu`, `mojang`, `oracle`, ...).
    pub vendor: String,
    /// Normalized architecture (`x64`, `x86`, `arm64`).
    pub arch: String,
    /// Normalized OS (`windows`, `linux`, `macos`).
    pub os: String,
    /// Where the runtime came from.
    pub source: RuntimeSource,
    /// Unix seconds of installation or discovery.
    pub installed_at: i64,
}

impl JavaRuntime {
    /// Parsed full version, or `None` when the stored string is unusable.
    pub fn version(&self) -> Option<JavaVersion> {
        JavaVersion::parse(&self.full_version).ok()
    }

    /// Whether this home contains `bin/javac`, which makes it a JDK.
    pub fn image_type(&self) -> RuntimeImageType {
        if javac_path(&self.home).is_some() {
            RuntimeImageType::Jdk
        } else {
            RuntimeImageType::Jre
        }
    }
}

/// Absolute path to the java launcher inside a home.
///
/// Existence and the Unix executable bit are both checked; a plain file named
/// `java` is not enough to run Minecraft.
pub fn resolve_java_executable(home: impl AsRef<Path>) -> Result<PathBuf, RuntimeError> {
    let home = home.as_ref();
    let bin = home.join("bin");
    let candidates: [&str; 2] = if cfg!(windows) {
        ["java.exe", "java"]
    } else {
        ["java", "java.exe"]
    };
    for name in candidates {
        let path = bin.join(name);
        let metadata = match std::fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(RuntimeError::io(&path, error)),
        };
        if !metadata.is_file() {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o111 == 0 {
                return Err(RuntimeError::NotExecutable { path });
            }
        }
        return Ok(path);
    }
    Err(RuntimeError::InvalidRuntime {
        path: home.to_path_buf(),
        reason: "no bin/java or bin/java.exe".to_owned(),
    })
}

fn javac_path(home: &Path) -> Option<PathBuf> {
    let bin = home.join("bin");
    let names: [&str; 2] = if cfg!(windows) {
        ["javac.exe", "javac"]
    } else {
        ["javac", "javac.exe"]
    };
    names
        .iter()
        .map(|name| bin.join(name))
        .find(|path| path.is_file())
}

/// Detect a runtime from `release` or `java.version` without executing anything.
pub fn detect_without_exec(
    home: impl AsRef<Path>,
    source: RuntimeSource,
    installed_at: i64,
) -> Result<JavaRuntime, RuntimeError> {
    let home = home.as_ref();
    let executable = resolve_java_executable(home)?;

    let release_path = home.join("release");
    if release_path.is_file() {
        let text = std::fs::read_to_string(&release_path)
            .map_err(|error| RuntimeError::io(&release_path, error))?;
        let release = parse_release(&text)?;
        return Ok(runtime_from_parts(
            home,
            executable,
            release.version,
            release
                .implementor
                .as_deref()
                .map(vendor_slug)
                .unwrap_or_else(|| "unknown".to_owned()),
            release.os_arch.as_deref().and_then(normalize_arch_hint),
            release.os_name.as_deref().and_then(normalize_os_hint),
            source,
            installed_at,
        ));
    }

    let version_path = home.join("java.version");
    if version_path.is_file() {
        let text = std::fs::read_to_string(&version_path)
            .map_err(|error| RuntimeError::io(&version_path, error))?;
        let version = JavaVersion::parse(text.trim())?;
        return Ok(runtime_from_parts(
            home,
            executable,
            version,
            "unknown".to_owned(),
            None,
            None,
            source,
            installed_at,
        ));
    }

    Err(RuntimeError::InvalidRuntime {
        path: home.to_path_buf(),
        reason: "neither release nor java.version exists".to_owned(),
    })
}

#[allow(clippy::too_many_arguments)]
fn runtime_from_parts(
    home: &Path,
    executable: PathBuf,
    version: JavaVersion,
    vendor: String,
    arch: Option<String>,
    os: Option<String>,
    source: RuntimeSource,
    installed_at: i64,
) -> JavaRuntime {
    JavaRuntime {
        path: executable,
        home: home.to_path_buf(),
        major: version.major,
        full_version: version.raw,
        vendor,
        arch: arch.unwrap_or_else(host_arch),
        os: os.unwrap_or_else(host_os),
        source,
        installed_at,
    }
}

/// Raw output of a probe process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeOutput {
    /// Captured stdout.
    pub stdout: String,
    /// Captured stderr. `java -XshowSettings` writes its properties here.
    pub stderr: String,
    /// Exit code, when the platform reports one.
    pub status: Option<i32>,
}

/// A probe process failed to start or was killed.
#[derive(Debug, Error)]
pub enum ProbeError {
    /// The binary could not be executed.
    #[error("could not run `{path}`: {message}")]
    Spawn {
        /// Binary path.
        path: PathBuf,
        /// Operating-system error.
        message: String,
    },
}

/// Boundary around process execution so tests never start a JVM.
pub trait JavaProbe: Send + Sync {
    /// Run `java -XshowSettings:properties -version` for one executable.
    fn probe(&self, executable: &Path) -> Result<ProbeOutput, ProbeError>;
}

/// Production probe using `std::process::Command`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProcessJavaProbe;

impl JavaProbe for ProcessJavaProbe {
    fn probe(&self, executable: &Path) -> Result<ProbeOutput, ProbeError> {
        let output = Command::new(executable)
            .arg("-XshowSettings:properties")
            .arg("-version")
            .output()
            .map_err(|error| ProbeError::Spawn {
                path: executable.to_path_buf(),
                message: error.to_string(),
            })?;
        Ok(ProbeOutput {
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            status: output.status.code(),
        })
    }
}

/// Properties extracted from `-XshowSettings:properties` output.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProbeProperties {
    /// `java.version`.
    pub version: Option<String>,
    /// `java.vendor`.
    pub vendor: Option<String>,
    /// `os.arch`.
    pub arch: Option<String>,
    /// `java.home`.
    pub home: Option<String>,
}

/// Parse the `key = value` block a JVM prints for `-XshowSettings:properties`.
pub fn parse_show_settings(text: &str) -> ProbeProperties {
    let mut properties = ProbeProperties::default();
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "java.version" => properties.version = Some(value.to_owned()),
            "java.vendor" => properties.vendor = Some(value.to_owned()),
            "os.arch" => properties.arch = Some(value.to_owned()),
            "java.home" => properties.home = Some(value.to_owned()),
            _ => {}
        }
    }
    properties
}

/// Build a runtime from probe output. `home` is the directory the caller
/// started from; a `java.home` property is allowed to confirm it, not replace it.
pub fn runtime_from_probe(
    home: impl AsRef<Path>,
    executable: PathBuf,
    output: &ProbeOutput,
    source: RuntimeSource,
    installed_at: i64,
) -> Result<JavaRuntime, RuntimeError> {
    let text = format!("{}\n{}", output.stderr, output.stdout);
    let properties = parse_show_settings(&text);
    let raw = properties
        .version
        .ok_or_else(|| RuntimeError::InvalidRuntime {
            path: home.as_ref().to_path_buf(),
            reason: "probe output has no java.version".to_owned(),
        })?;
    let version = JavaVersion::parse(&raw)?;
    let vendor = properties
        .vendor
        .as_deref()
        .map(vendor_slug)
        .unwrap_or_else(|| "unknown".to_owned());
    Ok(runtime_from_parts(
        home.as_ref(),
        executable,
        version,
        vendor,
        properties.arch.as_deref().and_then(normalize_arch_hint),
        None,
        source,
        installed_at,
    ))
}

/// Turn a vendor name into a stable lowercase slug.
pub fn vendor_slug(name: &str) -> String {
    let lower = name.trim().to_ascii_lowercase();
    let known = [
        ("adoptium", "temurin"),
        ("temurin", "temurin"),
        ("azul", "zulu"),
        ("zulu", "zulu"),
        ("oracle", "oracle"),
        ("microsoft", "microsoft"),
        ("amazon", "corretto"),
        ("corretto", "corretto"),
        ("sap", "sap"),
        ("bellsoft", "liberica"),
        ("liberica", "liberica"),
        ("graalvm", "graalvm"),
        ("openjdk", "openjdk"),
        ("mojang", "mojang"),
    ];
    for (needle, slug) in known {
        if lower.contains(needle) {
            return slug.to_owned();
        }
    }
    let first = lower
        .split([' ', ',', '(', ')'])
        .find(|part| !part.is_empty())
        .unwrap_or("unknown");
    first.to_owned()
}

/// Host OS in the launcher's normalized spelling.
pub fn host_os() -> String {
    if cfg!(windows) {
        "windows".to_owned()
    } else if cfg!(target_os = "macos") {
        "macos".to_owned()
    } else {
        "linux".to_owned()
    }
}

/// Host architecture in the launcher's normalized spelling.
pub fn host_arch() -> String {
    normalize_arch(std::env::consts::ARCH)
        .unwrap_or("x64")
        .to_owned()
}

/// Best-effort installation timestamp: `release` mtime, then `bin/java` mtime.
pub fn home_installed_at(home: &Path) -> i64 {
    let candidates = [home.join("release"), home.join("bin").join("java")];
    for path in candidates {
        if let Ok(metadata) = std::fs::metadata(&path)
            && let Ok(modified) = metadata.modified()
            && let Ok(duration) = modified.duration_since(UNIX_EPOCH)
        {
            return duration.as_secs().min(i64::MAX as u64) as i64;
        }
    }
    now_unix()
}

/// Normalize an architecture string from a `release` file to `x64`/`x86`/`arm64`.
pub fn normalize_arch_hint(value: &str) -> Option<String> {
    normalize_arch(value).map(str::to_owned)
}

/// Normalize an OS name from a `release` file to the launcher spelling.
pub fn normalize_os_hint(value: &str) -> Option<String> {
    let lower = value.to_ascii_lowercase();
    if lower.contains("windows") || lower.contains("win") {
        return Some("windows".to_owned());
    }
    if lower.contains("mac") || lower.contains("darwin") || lower.contains("os x") {
        return Some("macos".to_owned());
    }
    if lower.contains("linux") {
        return Some("linux".to_owned());
    }
    normalize_os(&lower).map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_legacy_feature_versions() {
        let version = JavaVersion::parse("8u302").expect("8u302");
        assert_eq!(version.major, 8);
        assert_eq!(version.security, 302);

        let version = JavaVersion::parse("1.8.0_302").expect("1.8.0_302");
        assert_eq!(version.major, 8);
        assert_eq!(version.security, 302);

        let version = JavaVersion::parse("1.8.0_302-b08").expect("build suffix");
        assert_eq!(version.major, 8);
        assert_eq!(version.security, 302);
        assert_eq!(version.build, 8);
    }

    #[test]
    fn parses_modern_versions_and_orders_them() {
        let old = JavaVersion::parse("21.0.1+12-LTS").expect("21.0.1");
        let new = JavaVersion::parse("21.0.13.1+2").expect("21.0.13.1");
        assert_eq!(old.major, 21);
        assert_eq!(old.security, 1);
        assert_eq!(old.build, 12);
        assert_eq!(new.patch, 1);
        assert!(new.sort_key() > old.sort_key());

        let mojang = JavaVersion::parse("25.0.5.1-1").expect("mojang");
        assert_eq!(mojang.major, 25);
        assert_eq!(mojang.security, 5);
        assert_eq!(mojang.patch, 1);
        assert_eq!(mojang.build, 1);
    }

    #[test]
    fn flags_early_access_builds() {
        let version = JavaVersion::parse("21-ea").expect("21-ea");
        assert_eq!(version.major, 21);
        assert!(version.pre_release);
        let version = JavaVersion::parse("17.0.2+8-rc").expect("rc");
        assert!(version.pre_release);
    }

    #[test]
    fn rejects_garbage_versions() {
        for value in ["", "abc", "17.x", "0.1", "1.8.x_302"] {
            assert!(
                JavaVersion::parse(value).is_err(),
                "`{value}` should not parse"
            );
        }
    }

    #[test]
    fn release_file_is_read_without_exec() {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path();
        std::fs::create_dir_all(home.join("bin")).expect("bin");
        let java = home
            .join("bin")
            .join(if cfg!(windows) { "java.exe" } else { "java" });
        std::fs::write(&java, b"fake").expect("java");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&java).expect("meta").permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&java, permissions).expect("chmod");
        }
        std::fs::write(
            home.join("release"),
            "IMPLEMENTOR=\"Eclipse Adoptium\"\nJAVA_VERSION=\"21.0.13.1+2\"\nOS_ARCH=\"x86_64\"\n",
        )
        .expect("release");

        let runtime = detect_without_exec(home, RuntimeSource::System, 42).expect("detect");
        assert_eq!(runtime.major, 21);
        assert_eq!(runtime.vendor, "temurin");
        assert_eq!(runtime.arch, "x64");
        assert_eq!(runtime.installed_at, 42);
        assert_eq!(runtime.path, java);
    }

    #[test]
    fn probe_output_parses_show_settings() {
        let text = r#"
    java.home = /opt/java/21
    java.vendor = Eclipse Adoptium
    java.version = 21.0.2
    os.arch = aarch64
"#;
        let properties = parse_show_settings(text);
        assert_eq!(properties.version.as_deref(), Some("21.0.2"));
        assert_eq!(properties.vendor.as_deref(), Some("Eclipse Adoptium"));
        assert_eq!(properties.arch.as_deref(), Some("aarch64"));
        assert_eq!(properties.home.as_deref(), Some("/opt/java/21"));

        let output = ProbeOutput {
            stdout: String::new(),
            stderr: text.to_owned(),
            status: Some(0),
        };
        let runtime = runtime_from_probe(
            "/opt/java/21",
            PathBuf::from("/opt/java/21/bin/java"),
            &output,
            RuntimeSource::System,
            7,
        )
        .expect("probe runtime");
        assert_eq!(runtime.major, 21);
        assert_eq!(runtime.vendor, "temurin");
        assert_eq!(runtime.arch, "arm64");
    }

    #[test]
    fn vendor_names_become_stable_slugs() {
        assert_eq!(vendor_slug("Eclipse Adoptium"), "temurin");
        assert_eq!(vendor_slug("Azul Systems, Inc."), "zulu");
        assert_eq!(vendor_slug("Oracle Corporation"), "oracle");
        assert_eq!(vendor_slug("Some Unknown Vendor"), "some");
    }
}
