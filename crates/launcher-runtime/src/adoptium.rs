//! Adoptium (Temurin) fallback runtime provisioning.
//!
//! The v3 API is queried only for a feature release the caller explicitly asks
//! for. The package is a ZIP with one top-level directory; it is downloaded
//! through the shared download manager, extracted with the same path/size/ratio
//! guards the archive layer uses, and registered as a managed runtime.
//!
//! Selection never chooses Adoptium by itself: Mojang is the primary source and
//! this path exists for systems where Mojang has no component for the required
//! major, or when a user asks for a vendor-specific build.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use launcher_cache::CacheNamespace;
use launcher_db::{RuntimeImageType, RuntimeSource};
use launcher_download::{DownloadManager, DownloadPriority, DownloadState, DownloadTask};
use launcher_storage::{RegisteredRuntime, RuntimeRegistration, RuntimeRegistry, runtime_path};
use launcher_utils::{
    ContentHash, HashAlgorithm, case_fold_key, hash_file, remove_dir_all_retry, safe_join,
    sanitize_file_name, validate_relative_path, verify_file,
};
use serde::Deserialize;

use crate::error::RuntimeError;
use crate::events::{InstallPhase, InstallProgress, ProgressSink};
use crate::http::HttpClient;
use crate::java::{normalize_arch_hint, normalize_os_hint, resolve_java_executable};
use crate::staging::StagingDir;

/// Default Adoptium v3 base URL.
pub const DEFAULT_ADOPTIUM_BASE: &str = "https://api.adoptium.net/v3";

/// One feature release as returned by `/assets/feature_releases`.
#[derive(Debug, Clone, Deserialize)]
pub struct AdoptiumRelease {
    /// Release name (`jdk-21.0.13.1+2`).
    pub release_name: String,
    /// Numeric version block.
    pub version_data: AdoptiumVersion,
    /// Platform binaries.
    #[serde(default)]
    pub binaries: Vec<AdoptiumBinary>,
}

/// Numeric version block.
#[derive(Debug, Clone, Deserialize)]
pub struct AdoptiumVersion {
    /// Feature release.
    pub major: u32,
    /// Interim release.
    #[serde(default)]
    pub minor: u32,
    /// Security/update release.
    #[serde(default)]
    pub security: u32,
    /// Patch release.
    #[serde(default)]
    pub patch: u32,
    /// Build number.
    #[serde(default)]
    pub build: u32,
    /// `21.0.13.1+2-LTS`.
    #[serde(default)]
    pub openjdk_version: Option<String>,
}

/// One platform binary.
#[derive(Debug, Clone, Deserialize)]
pub struct AdoptiumBinary {
    /// `x64`, `aarch64`, ...
    pub architecture: String,
    /// `windows`, `linux`, `mac`.
    pub os: String,
    /// `jdk`, `jre`, ...
    pub image_type: String,
    /// Archive metadata, when the release ships a package.
    #[serde(default)]
    pub package: Option<AdoptiumPackage>,
}

/// One downloadable package.
#[derive(Debug, Clone, Deserialize)]
pub struct AdoptiumPackage {
    /// File name.
    pub name: String,
    /// HTTPS URL.
    pub link: String,
    /// SHA-256 hex digest.
    pub checksum: String,
    /// Byte size.
    pub size: u64,
}

/// Client for the Adoptium v3 asset API.
#[derive(Debug, Clone)]
pub struct AdoptiumClient {
    http: HttpClient,
    base_url: String,
}

impl AdoptiumClient {
    /// Wrap an HTTP client and a base URL (`https://api.adoptium.net/v3`).
    pub(crate) fn new(http: HttpClient, base_url: impl Into<String>) -> Self {
        Self {
            http,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
        }
    }

    /// Fetch the newest GA release for one feature, OS and architecture.
    pub async fn release(
        &self,
        feature: u32,
        os: &str,
        arch: &str,
    ) -> Result<AdoptiumRelease, RuntimeError> {
        let os = adoptium_os(os)?;
        let arch = adoptium_arch(arch)?;
        let url = format!(
            "{}/assets/feature_releases/{feature}/ga?architecture={arch}&image_type=jdk&os={os}&vendor=eclipse&page_size=1&page=0",
            self.base_url
        );
        let bytes = self.http.get_bytes(&url).await?;
        let releases: Vec<AdoptiumRelease> =
            serde_json::from_slice(&bytes).map_err(|source| RuntimeError::Json {
                context: "adoptium feature_releases".to_owned(),
                source,
            })?;
        releases
            .into_iter()
            .next()
            .ok_or_else(|| RuntimeError::NoCompatibleRuntime {
                reason: format!("adoptium has no java {feature} GA build for {os}/{arch}"),
            })
    }
}

fn adoptium_os(os: &str) -> Result<&'static str, RuntimeError> {
    let normalized = normalize_os_hint(os);
    match normalized.as_deref() {
        Some("windows") => Ok("windows"),
        Some("linux") => Ok("linux"),
        Some("macos") => Ok("mac"),
        _ => Err(RuntimeError::UnsupportedPlatform {
            os: normalized.unwrap_or_else(|| os.to_owned()),
            arch: String::new(),
        }),
    }
}

fn adoptium_arch(arch: &str) -> Result<&'static str, RuntimeError> {
    let normalized = normalize_arch_hint(arch);
    match normalized.as_deref() {
        Some("x64") => Ok("x64"),
        Some("x86") => Ok("x86"),
        Some("arm64") => Ok("aarch64"),
        _ => Err(RuntimeError::UnsupportedPlatform {
            os: String::new(),
            arch: normalized.unwrap_or_else(|| arch.to_owned()),
        }),
    }
}

impl AdoptiumRelease {
    /// Choose the JDK package for one platform.
    pub fn package_for(&self, os: &str, arch: &str) -> Result<&AdoptiumPackage, RuntimeError> {
        let os = adoptium_os(os)?;
        let arch = adoptium_arch(arch)?;
        self.binaries
            .iter()
            .filter(|binary| {
                binary.os.eq_ignore_ascii_case(os)
                    && binary.architecture.eq_ignore_ascii_case(arch)
                    && binary.image_type.eq_ignore_ascii_case("jdk")
            })
            .find_map(|binary| binary.package.as_ref())
            .ok_or_else(|| RuntimeError::NoCompatibleRuntime {
                reason: format!(
                    "adoptium release {} has no jdk package for {os}/{arch}",
                    self.release_name
                ),
            })
    }

    /// Version string to register (`21.0.13.1+2-LTS`, falling back to the release name).
    pub fn version_string(&self) -> String {
        self.version_data
            .openjdk_version
            .clone()
            .unwrap_or_else(|| self.release_name.trim_start_matches("jdk-").to_owned())
    }
}

/// Installer for an Adoptium JDK.
#[derive(Clone)]
pub struct AdoptiumInstaller {
    root: PathBuf,
    registry: RuntimeRegistry,
    downloads: DownloadManager,
    client: AdoptiumClient,
    staging: Option<CacheNamespace>,
}

impl AdoptiumInstaller {
    /// Build an installer over a runtimes root, registry, download manager and client.
    pub fn new(
        root: impl Into<PathBuf>,
        registry: RuntimeRegistry,
        downloads: DownloadManager,
        client: AdoptiumClient,
    ) -> Self {
        Self {
            root: root.into(),
            registry,
            downloads,
            client,
            staging: None,
        }
    }

    /// Use a `runtime-staging` cache namespace for install scratch.
    #[must_use]
    pub fn with_staging(mut self, staging: Option<CacheNamespace>) -> Self {
        self.staging = staging;
        self
    }

    /// Download, extract, verify and register a Temurin JDK.
    pub async fn install(
        &self,
        os: &str,
        arch: &str,
        feature: u32,
        sink: Option<ProgressSink<'_>>,
    ) -> Result<RegisteredRuntime, RuntimeError> {
        self.downloads.start()?;
        emit(sink, InstallProgress::new(InstallPhase::Manifest, 0, 0));
        let release = self.client.release(feature, os, arch).await?;
        tracing::debug!(
            feature,
            release = %release.release_name,
            "installing adoptium jdk"
        );
        let package = release.package_for(os, arch)?.clone();
        let checksum = ContentHash::new(HashAlgorithm::Sha256, &package.checksum)?;
        let os = normalize_os_hint(os).ok_or_else(|| RuntimeError::UnsupportedPlatform {
            os: os.to_owned(),
            arch: arch.to_owned(),
        })?;
        let arch = normalize_arch_hint(arch).ok_or_else(|| RuntimeError::UnsupportedPlatform {
            os: os.clone(),
            arch: arch.to_owned(),
        })?;
        let major = release.version_data.major;
        if major == 0 {
            return Err(RuntimeError::InvalidVersion {
                value: release.release_name.clone(),
            });
        }
        let platform = format!("{os}-{arch}");

        let staging = StagingDir::create(&self.root, self.staging.as_ref())?;
        let archive_name = sanitize_file_name(&package.name);
        let archive_path = staging.path().join(&archive_name);

        emit(
            sink,
            InstallProgress::new(InstallPhase::Downloading, 1, package.size),
        );
        let task = DownloadTask::new(&package.link, &archive_path)
            .with_expected_size(package.size)
            .with_expected_sha256(&checksum.hex)
            .with_priority(DownloadPriority::Critical);
        let id = self.downloads.enqueue(task).await?;
        let state = self.downloads.wait(&id).await?;
        if state != DownloadState::Completed {
            let detail = self
                .downloads
                .snapshot(&id)
                .await
                .and_then(|progress| progress.error)
                .unwrap_or_else(|| format!("download ended in state {}", state.as_str()));
            return Err(RuntimeError::DownloadFailed(detail));
        }

        emit(
            sink,
            InstallProgress {
                phase: InstallPhase::Downloading,
                files_done: 1,
                files_total: 1,
                bytes_done: package.size,
                bytes_total: package.size,
            },
        );
        emit(
            sink,
            InstallProgress::new(InstallPhase::Verifying, 1, package.size),
        );
        let metadata = std::fs::metadata(&archive_path)
            .map_err(|error| RuntimeError::io(&archive_path, error))?;
        if metadata.len() != package.size {
            return Err(RuntimeError::SizeMismatch {
                path: archive_path,
                expected: package.size,
                actual: metadata.len(),
            });
        }
        if !verify_file(&archive_path, &checksum)? {
            let actual = hash_file(HashAlgorithm::Sha256, &archive_path)?;
            return Err(RuntimeError::HashMismatch {
                path: archive_path,
                expected: checksum.hex,
                actual,
            });
        }

        let extract_root = staging.path().join("extract");
        std::fs::create_dir_all(&extract_root)
            .map_err(|error| RuntimeError::io(&extract_root, error))?;
        let report = extract_zip(&archive_path, &extract_root)?;
        emit(
            sink,
            InstallProgress {
                phase: InstallPhase::Extracting,
                files_done: report.files,
                files_total: report.files,
                bytes_done: report.bytes,
                bytes_total: report.bytes,
            },
        );

        let home = find_java_home(&extract_root).ok_or_else(|| RuntimeError::InvalidRuntime {
            path: extract_root.clone(),
            reason: "extracted archive has no bin/java".to_owned(),
        })?;
        resolve_java_executable(&home)?;

        emit(sink, InstallProgress::new(InstallPhase::Registering, 0, 0));
        let final_path = runtime_path(&self.root, &platform, major)?;
        staging.commit_subdir(&home, &final_path)?;

        let registration = RuntimeRegistration {
            vendor: "temurin".to_owned(),
            version: release.version_string(),
            major,
            arch,
            os,
            image_type: RuntimeImageType::Jdk,
            source: RuntimeSource::Managed,
            checksum: Some(checksum),
            files: None,
        };
        match self.registry.register(registration).await {
            Ok(runtime) => Ok(runtime),
            Err(error) => {
                let _ = remove_dir_all_retry(&final_path);
                Err(error.into())
            }
        }
    }
}

fn emit(sink: Option<ProgressSink<'_>>, progress: InstallProgress) {
    if let Some(sink) = sink {
        sink(progress);
    }
}

/// Locate the shallowest directory containing `bin/java` (macOS bundles nest it).
pub fn find_java_home(root: &Path) -> Option<PathBuf> {
    let mut queue = std::collections::VecDeque::new();
    queue.push_back((root.to_path_buf(), 0usize));
    while let Some((directory, depth)) = queue.pop_front() {
        if resolve_java_executable(&directory).is_ok() {
            return Some(directory);
        }
        if depth >= 5 {
            continue;
        }
        let mut children: Vec<PathBuf> = match std::fs::read_dir(&directory) {
            Ok(entries) => entries
                .filter_map(Result::ok)
                .filter(|entry| {
                    entry
                        .file_type()
                        .map(|file_type| file_type.is_dir() && !file_type.is_symlink())
                        .unwrap_or(false)
                })
                .map(|entry| entry.path())
                .collect(),
            Err(_) => continue,
        };
        children.sort();
        for child in children {
            queue.push_back((child, depth + 1));
        }
    }
    None
}

/// Limits for one JDK extraction. JDK archives are much larger than native jars.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZipLimits {
    /// Maximum entries in the archive.
    pub max_entries: usize,
    /// Maximum uncompressed size of one entry.
    pub max_file_size: u64,
    /// Maximum total uncompressed size.
    pub max_total_bytes: u64,
    /// Maximum uncompressed-to-compressed ratio.
    pub max_ratio: u64,
}

impl Default for ZipLimits {
    fn default() -> Self {
        Self {
            max_entries: 200_000,
            max_file_size: 2 * 1024 * 1024 * 1024,
            max_total_bytes: 8 * 1024 * 1024 * 1024,
            max_ratio: 2_000,
        }
    }
}

/// What one extraction wrote.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExtractionReport {
    /// Files written.
    pub files: usize,
    /// Directories created.
    pub directories: usize,
    /// Uncompressed bytes written.
    pub bytes: u64,
}

/// Extract a JDK ZIP with traversal, symlink, duplicate, size and ratio guards.
pub fn extract_zip(
    archive_path: &Path,
    destination: &Path,
) -> Result<ExtractionReport, RuntimeError> {
    extract_zip_with(archive_path, destination, ZipLimits::default())
}

/// Extract with explicit limits.
pub fn extract_zip_with(
    archive_path: &Path,
    destination: &Path,
    limits: ZipLimits,
) -> Result<ExtractionReport, RuntimeError> {
    let file =
        std::fs::File::open(archive_path).map_err(|error| RuntimeError::io(archive_path, error))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|error| RuntimeError::Archive {
        path: archive_path.to_path_buf(),
        reason: format!("not a readable zip: {error}"),
    })?;
    if archive.len() > limits.max_entries {
        return Err(RuntimeError::Archive {
            path: archive_path.to_path_buf(),
            reason: format!(
                "{} entries over the {}-entry limit",
                archive.len(),
                limits.max_entries
            ),
        });
    }

    let mut seen: HashSet<String> = HashSet::new();
    let mut report = ExtractionReport::default();
    for index in 0..archive.len() {
        let mut entry = archive
            .by_index(index)
            .map_err(|error| RuntimeError::Archive {
                path: archive_path.to_path_buf(),
                reason: format!("entry {index}: {error}"),
            })?;
        let name = entry.name().map_err(|error| RuntimeError::Archive {
            path: archive_path.to_path_buf(),
            reason: format!("entry {index} has an invalid name: {error}"),
        })?;
        let name = name.to_string();
        if entry.is_dir() {
            report.directories += 1;
            continue;
        }
        if name.ends_with('/') {
            continue;
        }
        if entry.is_symlink() || entry.encrypted() {
            return Err(RuntimeError::Archive {
                path: archive_path.to_path_buf(),
                reason: format!("entry `{name}` is a symlink or encrypted"),
            });
        }
        validate_relative_path(Path::new(&name)).map_err(|error| RuntimeError::Archive {
            path: archive_path.to_path_buf(),
            reason: format!("entry `{name}` is unsafe: {error}"),
        })?;
        let key = case_fold_key(Path::new(&name)).map_err(|error| RuntimeError::Archive {
            path: archive_path.to_path_buf(),
            reason: format!("entry `{name}` is unsafe: {error}"),
        })?;
        if !seen.insert(key) {
            return Err(RuntimeError::Archive {
                path: archive_path.to_path_buf(),
                reason: format!("duplicate entry `{name}`"),
            });
        }

        let size = entry.size();
        if size > limits.max_file_size {
            return Err(RuntimeError::Archive {
                path: archive_path.to_path_buf(),
                reason: format!("entry `{name}` is {size} bytes, over the per-file limit"),
            });
        }
        report.bytes = report.bytes.saturating_add(size);
        if report.bytes > limits.max_total_bytes {
            return Err(RuntimeError::Archive {
                path: archive_path.to_path_buf(),
                reason: "archive expands past the total-size limit".to_owned(),
            });
        }
        let compressed = entry.compressed_size();
        if compressed > 0 && size > compressed.saturating_mul(limits.max_ratio) {
            return Err(RuntimeError::Archive {
                path: archive_path.to_path_buf(),
                reason: format!("entry `{name}` looks like a zip bomb"),
            });
        }

        let output = safe_join(destination, Path::new(&name))?;
        if let Some(parent) = output.parent() {
            std::fs::create_dir_all(parent).map_err(|error| RuntimeError::io(parent, error))?;
        }
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&output)
            .map_err(|error| RuntimeError::io(&output, error))?;
        std::io::copy(&mut entry, &mut file).map_err(|error| RuntimeError::io(&output, error))?;
        file.sync_all()
            .map_err(|error| RuntimeError::io(&output, error))?;
        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&output)
                .map_err(|error| RuntimeError::io(&output, error))?
                .permissions();
            permissions.set_mode(mode & 0o777);
            std::fs::set_permissions(&output, permissions)
                .map_err(|error| RuntimeError::io(&output, error))?;
        }
        report.files += 1;
    }
    Ok(report)
}

/// Build a ZIP in memory. Test-only helper shared with adoptium tests.
#[cfg(test)]
pub(crate) fn zip_fixture(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
    use std::io::Write;

    use zip::write::SimpleFileOptions;

    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, body, mode) in entries {
        let options = SimpleFileOptions::default().unix_permissions(*mode);
        writer.start_file(*name, options).expect("zip entry");
        writer.write_all(body).expect("zip body");
    }
    writer.finish().expect("finish zip").into_inner()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::HttpSettings;
    use crate::tests_support::TestServer;
    use launcher_db::Database;
    use launcher_utils::hash_reader;

    fn release_json(zip_url: &str, zip: &[u8]) -> Vec<u8> {
        let checksum = hash_reader(HashAlgorithm::Sha256, zip).expect("sha256");
        serde_json::to_vec(&serde_json::json!([{
            "release_name": "jdk-21.0.13.1+2",
            "version_data": {
                "major": 21,
                "minor": 0,
                "security": 13,
                "patch": 1,
                "build": 2,
                "openjdk_version": "21.0.13.1+2-LTS"
            },
            "binaries": [{
                "architecture": "x64",
                "os": "windows",
                "image_type": "jdk",
                "package": {
                    "name": "OpenJDK21U-jdk_x64_windows_hotspot_21.0.13.1_2.zip",
                    "link": zip_url,
                    "checksum": checksum,
                    "size": zip.len()
                }
            }]
        }]))
        .expect("json")
    }

    async fn installer_for(root: PathBuf, base_url: String) -> (AdoptiumInstaller, Database) {
        let registry_db = Database::open_in_memory().expect("db");
        let registry = RuntimeRegistry::new(registry_db.clone(), &root).expect("registry");
        let download_db = Database::open_in_memory().expect("download db");
        let downloads = DownloadManager::open(Default::default(), download_db)
            .await
            .expect("downloads");
        let http = HttpClient::new(HttpSettings::default()).expect("http");
        (
            AdoptiumInstaller::new(
                root,
                registry,
                downloads,
                AdoptiumClient::new(http, base_url),
            ),
            registry_db,
        )
    }

    #[test]
    fn parses_the_v3_release_shape() {
        let body = serde_json::json!([{
            "release_name": "jdk-21.0.13.1+2",
            "version_data": {"major": 21, "minor": 0, "security": 13, "patch": 1, "build": 2,
                             "openjdk_version": "21.0.13.1+2-LTS"},
            "binaries": [
                {"architecture": "x64", "os": "windows", "image_type": "jdk",
                 "package": {"name": "a.zip", "link": "https://example.com/a.zip",
                             "checksum": "a".repeat(64), "size": 10}},
                {"architecture": "aarch64", "os": "linux", "image_type": "jdk",
                 "package": {"name": "b.zip", "link": "https://example.com/b.zip",
                             "checksum": "b".repeat(64), "size": 20}}
            ]
        }]);
        let releases: Vec<AdoptiumRelease> = serde_json::from_value(body).expect("release");
        let release = &releases[0];
        assert_eq!(release.version_string(), "21.0.13.1+2-LTS");
        assert_eq!(
            release.package_for("windows", "x64").expect("pkg").name,
            "a.zip"
        );
        assert!(release.package_for("windows", "arm64").is_err());
    }

    #[tokio::test]
    async fn installs_a_jdk_zip_from_a_local_api() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("runtimes");
        let zip = zip_fixture(&[
            ("jdk-21.0.13.1+2/bin/java", b"#!/bin/sh\nexit 0\n", 0o755),
            ("jdk-21.0.13.1+2/bin/javac", b"#!/bin/sh\nexit 0\n", 0o755),
            (
                "jdk-21.0.13.1+2/release",
                b"JAVA_VERSION=\"21.0.13.1\"\n",
                0o644,
            ),
        ]);
        let server = TestServer::start().await;
        server.add("/jdk.zip", zip.clone());
        server.add(
            "/assets/feature_releases/21/ga",
            release_json(&server.url("/jdk.zip"), &zip),
        );

        let (installer, registry_db) = installer_for(root.clone(), server.url("")).await;
        let registered = installer
            .install("windows", "x64", 21, None)
            .await
            .expect("install");
        let home = Path::new(&registered.record.path);
        assert!(home.join("bin/java").is_file());
        assert!(home.join("bin/javac").is_file());
        assert!(home.join("release").is_file());
        assert_eq!(registered.record.vendor, "temurin");
        assert_eq!(registered.record.major, 21);
        assert_eq!(registered.record.image_type, RuntimeImageType::Jdk);
        assert_eq!(registry_db.runtimes().count().await.expect("count"), 1);
    }

    #[tokio::test]
    async fn hostile_zip_entries_abort_the_install() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("runtimes");
        let zip = zip_fixture(&[
            ("jdk-21/bin/java", b"#!/bin/sh\nexit 0\n", 0o755),
            ("../evil.txt", b"nope", 0o644),
        ]);
        let server = TestServer::start().await;
        server.add("/jdk.zip", zip.clone());
        server.add(
            "/assets/feature_releases/21/ga",
            release_json(&server.url("/jdk.zip"), &zip),
        );

        let (installer, registry_db) = installer_for(root.clone(), server.url("")).await;
        let error = installer
            .install("windows", "x64", 21, None)
            .await
            .expect_err("hostile zip");
        assert!(matches!(error, RuntimeError::Archive { .. }));
        assert!(!root.join("windows-x64/java-21").exists());
        assert_eq!(registry_db.runtimes().count().await.expect("count"), 0);
    }

    #[test]
    fn zip_limits_reject_bombs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let zip = zip_fixture(&[("big.txt", &[b'a'; 16 * 1024], 0o644)]);
        let archive = dir.path().join("a.zip");
        std::fs::write(&archive, &zip).expect("write");
        let limits = ZipLimits {
            max_total_bytes: 16,
            ..ZipLimits::default()
        };
        let error = extract_zip_with(&archive, &dir.path().join("out"), limits).expect_err("limit");
        assert!(matches!(error, RuntimeError::Archive { .. }));
    }
}
