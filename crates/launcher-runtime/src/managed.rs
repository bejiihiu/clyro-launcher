//! Mojang's managed Java runtime manifest.
//!
//! `all.json` is keyed by platform and component, and each component points at
//! a per-platform manifest. That manifest lists every file, directory and (on
//! Unix) symlink of a JRE. The launcher installs the `raw` download for each
//! file; Mojang also publishes an `lzma` variant, which we deliberately do not
//! use because `raw` covers every file we install today. A manifest entry with
//! only `lzma` becomes a typed error instead of a silently missing file.
//!
//! Everything is staged under `<runtimes>/.staging` and moved into
//! `<runtimes>/<os>-<arch>/java-<major>` only after size and SHA-1 checks pass.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use launcher_cache::CacheNamespace;
use launcher_db::RuntimeImageType;
use launcher_download::{DownloadManager, DownloadPriority, DownloadState, DownloadTask};
use launcher_storage::{
    RegisteredRuntime, RuntimeRegistration, RuntimeRegistry, runtime_path, runtime_platform,
};
use launcher_utils::{
    ContentHash, HashAlgorithm, canonicalize_within, hash_file, hash_reader, safe_join,
    validate_relative_path, verify_file,
};
use serde::Deserialize;

use crate::error::RuntimeError;
use crate::events::{InstallPhase, InstallProgress, ProgressSink};
use crate::http::HttpClient;
use crate::java::{JavaVersion, normalize_arch_hint, normalize_os_hint};
use crate::staging::StagingDir;

/// Default `all.json` URL. The path embeds a content hash and has no discovery
/// endpoint, so callers may override it through [`crate::RuntimeManagerConfig`].
pub const DEFAULT_MOJANG_RUNTIME_INDEX: &str = "https://launchermeta.mojang.com/v1/products/java-runtime/2ec0cc96c44e5a76b9c8b7c39df7210883d12871/all.json";

/// Top-level `all.json`: platform -> component -> builds.
#[derive(Debug, Clone, Deserialize)]
pub struct MojangRuntimeIndex {
    /// Platform map (`windows-x64`, `linux`, `mac-os-arm64`, ...).
    #[serde(flatten)]
    pub platforms: BTreeMap<String, BTreeMap<String, Vec<MojangRuntimeComponent>>>,
}

impl MojangRuntimeIndex {
    /// Parse an `all.json` body.
    pub fn parse(bytes: &[u8]) -> Result<Self, RuntimeError> {
        serde_json::from_slice(bytes).map_err(|source| RuntimeError::Json {
            context: "mojang java runtime all.json".to_owned(),
            source,
        })
    }

    /// Map a normalized OS/architecture pair to the `all.json` platform key.
    pub fn platform_key(os: &str, arch: &str) -> Result<&'static str, RuntimeError> {
        let os = normalize_os_hint(os).ok_or_else(|| RuntimeError::UnsupportedPlatform {
            os: os.to_owned(),
            arch: arch.to_owned(),
        })?;
        let arch = normalize_arch_hint(arch).ok_or_else(|| RuntimeError::UnsupportedPlatform {
            os: os.clone(),
            arch: arch.to_owned(),
        })?;
        let key = match (os.as_str(), arch.as_str()) {
            ("windows", "x64") => "windows-x64",
            ("windows", "x86") => "windows-x86",
            ("windows", "arm64") => "windows-arm64",
            ("linux", "x64") => "linux",
            ("linux", "x86") => "linux-i386",
            ("macos", "x64") => "mac-os",
            ("macos", "arm64") => "mac-os-arm64",
            _ => {
                return Err(RuntimeError::UnsupportedPlatform {
                    os: os.clone(),
                    arch: arch.clone(),
                });
            }
        };
        Ok(key)
    }

    /// Pick the newest component for one Java major on a platform.
    ///
    /// `preferred` may name an exact component (`jre-legacy`, `java-runtime-delta`)
    /// and is honoured only when its version still matches the requested major.
    pub fn component_for_major(
        &self,
        platform: &str,
        major: u32,
        preferred: Option<&str>,
    ) -> Option<SelectedComponent> {
        let components = self.platforms.get(platform)?;
        if let Some(name) = preferred
            && let Some(builds) = components.get(name)
            && let Some(component) = builds.first()
            && component_major(component) == Some(major)
        {
            return Some(SelectedComponent {
                platform: platform.to_owned(),
                name: name.to_owned(),
                component: component.clone(),
            });
        }

        let mut best: Option<(JavaVersion, &str, &MojangRuntimeComponent)> = None;
        for (name, builds) in components {
            let Some(component) = builds.first() else {
                continue;
            };
            let Some(version) = component.version() else {
                continue;
            };
            if version.major != major || name.contains("snapshot") {
                continue;
            }
            let replace = best.as_ref().is_none_or(|(current, current_name, _)| {
                version.sort_key() > current.sort_key()
                    || (version.sort_key() == current.sort_key() && name.as_str() > *current_name)
            });
            if replace {
                best = Some((version, name, component));
            }
        }
        let (_, name, component) = best?;
        Some(SelectedComponent {
            platform: platform.to_owned(),
            name: name.to_owned(),
            component: component.clone(),
        })
    }
}

/// One selected component build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedComponent {
    /// Platform key in `all.json`.
    pub platform: String,
    /// Component name (`java-runtime-delta`).
    pub name: String,
    /// Build metadata.
    pub component: MojangRuntimeComponent,
}

impl SelectedComponent {
    /// Full version string reported by Mojang.
    pub fn version_name(&self) -> &str {
        &self.component.version.name
    }
}

/// One component build.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct MojangRuntimeComponent {
    /// Manifest file reference.
    pub manifest: ComponentManifestRef,
    /// Version block.
    pub version: MojangComponentVersion,
}

impl MojangRuntimeComponent {
    /// Parsed version, when the name is understandable.
    pub fn version(&self) -> Option<JavaVersion> {
        JavaVersion::parse(&self.version.name).ok()
    }
}

fn component_major(component: &MojangRuntimeComponent) -> Option<u32> {
    component.version().map(|version| version.major)
}

/// Reference to a component manifest.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ComponentManifestRef {
    /// SHA-1 of the manifest document.
    pub sha1: String,
    /// Size of the manifest document.
    pub size: u64,
    /// Manifest URL.
    pub url: String,
}

/// Mojang component version block.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct MojangComponentVersion {
    /// Full version string (`21.0.13.1-1`).
    pub name: String,
    /// Release timestamp, when present.
    #[serde(default)]
    pub released: Option<String>,
}

/// Per-component manifest: relative path -> entry.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ComponentManifest {
    /// Every entry in the runtime.
    pub files: BTreeMap<String, ManifestEntry>,
}

/// One manifest entry.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ManifestEntry {
    /// A regular file.
    File {
        /// Download variants.
        #[serde(default)]
        downloads: ManifestDownloads,
        /// Whether the file must be executable.
        #[serde(default)]
        executable: bool,
    },
    /// A directory.
    Directory,
    /// A Unix symlink.
    Link {
        /// Link target, relative to the link's parent.
        target: String,
    },
}

/// Raw and lzma downloads for one file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ManifestDownloads {
    /// Uncompressed download.
    #[serde(default)]
    pub raw: Option<ManifestDownload>,
    /// LZMA-compressed download.
    #[serde(default)]
    pub lzma: Option<ManifestDownload>,
}

/// One downloadable body.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ManifestDownload {
    /// SHA-1 of the body.
    pub sha1: String,
    /// Byte length.
    pub size: u64,
    /// Source URL.
    pub url: String,
}

/// Client for the Mojang runtime index and component manifests.
#[derive(Debug, Clone)]
pub struct MojangRuntimeClient {
    http: HttpClient,
    index_url: String,
}

impl MojangRuntimeClient {
    /// Wrap an HTTP client and an `all.json` URL.
    pub(crate) fn new(http: HttpClient, index_url: impl Into<String>) -> Self {
        Self {
            http,
            index_url: index_url.into(),
        }
    }

    /// Configured index URL.
    pub fn index_url(&self) -> &str {
        &self.index_url
    }

    /// Fetch and parse `all.json`.
    pub async fn index(&self) -> Result<MojangRuntimeIndex, RuntimeError> {
        let bytes = self.http.get_bytes(&self.index_url).await?;
        MojangRuntimeIndex::parse(&bytes)
    }

    /// Fetch one component manifest and verify its declared SHA-1 and size.
    pub async fn component_manifest(
        &self,
        reference: &ComponentManifestRef,
    ) -> Result<(ComponentManifest, ContentHash), RuntimeError> {
        let bytes = self.http.get_bytes(&reference.url).await?;
        if bytes.len() as u64 != reference.size {
            return Err(RuntimeError::SizeMismatch {
                path: PathBuf::from(&reference.url),
                expected: reference.size,
                actual: bytes.len() as u64,
            });
        }
        let actual = hash_reader(HashAlgorithm::Sha1, bytes.as_slice())
            .map_err(|error| RuntimeError::io(&reference.url, error))?;
        if !actual.eq_ignore_ascii_case(&reference.sha1) {
            return Err(RuntimeError::HashMismatch {
                path: PathBuf::from(&reference.url),
                expected: reference.sha1.clone(),
                actual,
            });
        }
        let manifest = serde_json::from_slice(&bytes).map_err(|source| RuntimeError::Json {
            context: "mojang java runtime component manifest".to_owned(),
            source,
        })?;
        let hash = ContentHash::new(HashAlgorithm::Sha1, actual)?;
        Ok((manifest, hash))
    }
}

/// Installer for a Mojang-managed JRE.
#[derive(Clone)]
pub struct ManagedInstaller {
    root: PathBuf,
    registry: RuntimeRegistry,
    downloads: DownloadManager,
    client: MojangRuntimeClient,
    staging: Option<CacheNamespace>,
}

/// One install request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedInstallRequest {
    /// Target OS.
    pub os: String,
    /// Target architecture.
    pub arch: String,
    /// Required Java major.
    pub major: u32,
    /// Optional component override (`java-runtime-delta`).
    pub component: Option<String>,
}

impl ManagedInstallRequest {
    /// Request for one major on one platform.
    pub fn new(os: impl Into<String>, arch: impl Into<String>, major: u32) -> Self {
        Self {
            os: os.into(),
            arch: arch.into(),
            major,
            component: None,
        }
    }

    /// Force an exact Mojang component.
    #[must_use]
    pub fn with_component(mut self, component: impl Into<String>) -> Self {
        self.component = Some(component.into());
        self
    }
}

impl ManagedInstaller {
    /// Build an installer over a runtimes root, registry, download manager and client.
    pub fn new(
        root: impl Into<PathBuf>,
        registry: RuntimeRegistry,
        downloads: DownloadManager,
        client: MojangRuntimeClient,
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

    /// Fetch, stage, verify and register one managed runtime.
    pub async fn install(
        &self,
        request: &ManagedInstallRequest,
        sink: Option<ProgressSink<'_>>,
    ) -> Result<RegisteredRuntime, RuntimeError> {
        self.downloads.start()?;
        emit(sink, InstallProgress::new(InstallPhase::Manifest, 0, 0));

        let index = self.client.index().await?;
        let platform = MojangRuntimeIndex::platform_key(&request.os, &request.arch)?;
        let selected = index
            .component_for_major(platform, request.major, request.component.as_deref())
            .ok_or_else(|| RuntimeError::NoManagedComponent {
                platform: platform.to_owned(),
                major: request.major,
            })?;
        let (manifest, manifest_hash) = self
            .client
            .component_manifest(&selected.component.manifest)
            .await?;

        let plan = InstallPlan::build(&manifest)?;
        tracing::debug!(
            platform,
            component = %selected.name,
            version = selected.version_name(),
            files = plan.files.len(),
            bytes = plan.total_bytes,
            "installing mojang java runtime"
        );
        let staging = StagingDir::create(&self.root, self.staging.as_ref())?;
        for directory in &plan.directories {
            let path = safe_join(staging.path(), directory)?;
            std::fs::create_dir_all(&path).map_err(|error| RuntimeError::io(&path, error))?;
        }

        emit(
            sink,
            InstallProgress::new(
                InstallPhase::Downloading,
                plan.files.len(),
                plan.total_bytes,
            ),
        );

        let mut tasks = Vec::with_capacity(plan.files.len());
        for file in &plan.files {
            let destination = safe_join(staging.path(), &file.relative)?;
            if let Some(parent) = destination.parent() {
                std::fs::create_dir_all(parent).map_err(|error| RuntimeError::io(parent, error))?;
            }
            let task = DownloadTask::new(&file.download.url, &destination)
                .with_expected_size(file.download.size)
                .with_expected_sha1(&file.download.sha1)
                .with_priority(DownloadPriority::Critical);
            tasks.push((file, self.downloads.enqueue(task).await?));
        }

        let mut bytes_done = 0u64;
        for (files_done, (file, task)) in tasks.iter().enumerate() {
            let state = self.downloads.wait(task).await?;
            if state != DownloadState::Completed {
                let detail = self
                    .downloads
                    .snapshot(task)
                    .await
                    .and_then(|progress| progress.error)
                    .unwrap_or_else(|| format!("download ended in state {}", state.as_str()));
                return Err(RuntimeError::DownloadFailed(format!(
                    "`{}`: {detail}",
                    file.relative
                )));
            }
            bytes_done = bytes_done.saturating_add(file.download.size);
            emit(
                sink,
                InstallProgress {
                    phase: InstallPhase::Downloading,
                    files_done: files_done + 1,
                    files_total: plan.files.len(),
                    bytes_done,
                    bytes_total: plan.total_bytes,
                },
            );
        }

        emit(
            sink,
            InstallProgress::new(InstallPhase::Verifying, plan.files.len(), plan.total_bytes),
        );
        let mut verified_bytes = 0u64;
        for (index, file) in plan.files.iter().enumerate() {
            let path = safe_join(staging.path(), &file.relative)?;
            verify_download(&path, &file.download)?;
            verified_bytes = verified_bytes.saturating_add(file.download.size);
            emit(
                sink,
                InstallProgress {
                    phase: InstallPhase::Verifying,
                    files_done: index + 1,
                    files_total: plan.files.len(),
                    bytes_done: verified_bytes,
                    bytes_total: plan.total_bytes,
                },
            );
        }

        for file in &plan.files {
            if file.executable {
                let path = safe_join(staging.path(), &file.relative)?;
                make_executable(&path)?;
            }
        }
        for link in &plan.links {
            create_link(staging.path(), &link.relative, &link.target)?;
        }

        emit(sink, InstallProgress::new(InstallPhase::Registering, 0, 0));
        let storage_platform = storage_platform(&request.os, &request.arch)?;
        let final_path = runtime_path(&self.root, &storage_platform, request.major)?;
        staging.commit(&final_path)?;

        let image_type = detect_image_type(&final_path);
        let registration = RuntimeRegistration {
            vendor: "mojang".to_owned(),
            version: selected.version_name().to_owned(),
            major: request.major,
            arch: request.arch.clone(),
            os: request.os.clone(),
            image_type,
            source: launcher_db::RuntimeSource::Managed,
            checksum: Some(manifest_hash),
            files: None,
        };
        match self.registry.register(registration).await {
            Ok(runtime) => Ok(runtime),
            Err(error) => {
                let _ = launcher_utils::remove_dir_all_retry(&final_path);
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

/// Storage directory name (`<os>-<arch>`), which is not the Mojang platform key.
fn storage_platform(os: &str, arch: &str) -> Result<String, RuntimeError> {
    let Some(os) = normalize_os_hint(os) else {
        return Err(RuntimeError::UnsupportedPlatform {
            os: os.to_owned(),
            arch: arch.to_owned(),
        });
    };
    let Some(arch) = normalize_arch_hint(arch) else {
        return Err(RuntimeError::UnsupportedPlatform {
            os,
            arch: arch.to_owned(),
        });
    };
    runtime_platform(&os, &arch).map_err(Into::into)
}

#[derive(Debug)]
struct FilePlan {
    relative: String,
    download: ManifestDownload,
    executable: bool,
}

#[derive(Debug)]
struct LinkPlan {
    relative: String,
    target: String,
}

#[derive(Debug)]
struct InstallPlan {
    directories: Vec<String>,
    files: Vec<FilePlan>,
    links: Vec<LinkPlan>,
    total_bytes: u64,
}

impl InstallPlan {
    fn build(manifest: &ComponentManifest) -> Result<Self, RuntimeError> {
        let mut plan = Self {
            directories: Vec::new(),
            files: Vec::new(),
            links: Vec::new(),
            total_bytes: 0,
        };
        for (relative, entry) in &manifest.files {
            validate_relative_path(Path::new(relative)).map_err(|error| {
                RuntimeError::InvalidRuntime {
                    path: PathBuf::from(relative),
                    reason: format!("hostile manifest path: {error}"),
                }
            })?;
            match entry {
                ManifestEntry::Directory => plan.directories.push(relative.clone()),
                ManifestEntry::Link { target } => {
                    validate_link_target(relative, target)?;
                    plan.links.push(LinkPlan {
                        relative: relative.clone(),
                        target: target.clone(),
                    });
                }
                ManifestEntry::File {
                    downloads,
                    executable,
                } => {
                    let Some(download) = downloads.raw.as_ref() else {
                        if downloads.lzma.is_some() {
                            return Err(RuntimeError::LzmaOnlyEntry {
                                path: relative.clone(),
                            });
                        }
                        return Err(RuntimeError::MissingDownload {
                            path: relative.clone(),
                        });
                    };
                    plan.total_bytes = plan.total_bytes.saturating_add(download.size);
                    plan.files.push(FilePlan {
                        relative: relative.clone(),
                        download: download.clone(),
                        executable: *executable,
                    });
                }
            }
        }
        Ok(plan)
    }
}

fn verify_download(path: &Path, download: &ManifestDownload) -> Result<(), RuntimeError> {
    let metadata = std::fs::metadata(path).map_err(|error| RuntimeError::io(path, error))?;
    if metadata.len() != download.size {
        return Err(RuntimeError::SizeMismatch {
            path: path.to_path_buf(),
            expected: download.size,
            actual: metadata.len(),
        });
    }
    let expected = ContentHash::new(HashAlgorithm::Sha1, &download.sha1)?;
    if !verify_file(path, &expected)? {
        let actual = hash_file(HashAlgorithm::Sha1, path)?;
        return Err(RuntimeError::HashMismatch {
            path: path.to_path_buf(),
            expected: download.sha1.clone(),
            actual,
        });
    }
    Ok(())
}

#[cfg(unix)]
fn make_executable(path: &Path) -> Result<(), RuntimeError> {
    use std::os::unix::fs::PermissionsExt;
    let metadata = std::fs::metadata(path).map_err(|error| RuntimeError::io(path, error))?;
    let mut permissions = metadata.permissions();
    permissions.set_mode(permissions.mode() | 0o111);
    std::fs::set_permissions(path, permissions).map_err(|error| RuntimeError::io(path, error))
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) -> Result<(), RuntimeError> {
    // Windows has no executable bit; the file extension decides
    Ok(())
}

fn validate_link_target(relative: &str, target: &str) -> Result<(), RuntimeError> {
    if target.is_empty()
        || target.starts_with('/')
        || target.starts_with('\\')
        || target.contains(':')
    {
        return Err(RuntimeError::InvalidRuntime {
            path: PathBuf::from(relative),
            reason: format!("link target `{target}` is absolute"),
        });
    }
    resolve_link_target(relative, target).map(|_| ())
}

/// Resolve a relative link target against the link's parent, refusing escapes.
fn resolve_link_target(relative: &str, target: &str) -> Result<PathBuf, RuntimeError> {
    if target.starts_with('/') || target.starts_with('\\') || target.contains(':') {
        return Err(RuntimeError::InvalidRuntime {
            path: PathBuf::from(relative),
            reason: format!("link target `{target}` is absolute"),
        });
    }
    let mut stack: Vec<String> = Vec::new();
    if let Some(parent) = Path::new(relative).parent() {
        for component in parent.components() {
            if let std::path::Component::Normal(part) = component {
                stack.push(part.to_string_lossy().into_owned());
            }
        }
    }
    for component in target.split(['/', '\\']) {
        match component {
            "" | "." => continue,
            ".." => {
                if stack.pop().is_none() {
                    return Err(RuntimeError::InvalidRuntime {
                        path: PathBuf::from(relative),
                        reason: format!("link target `{target}` escapes the java home"),
                    });
                }
            }
            other => {
                validate_relative_path(Path::new(other)).map_err(|error| {
                    RuntimeError::InvalidRuntime {
                        path: PathBuf::from(relative),
                        reason: format!("link target component `{other}`: {error}"),
                    }
                })?;
                stack.push(other.to_owned());
            }
        }
    }
    if stack.is_empty() {
        return Err(RuntimeError::InvalidRuntime {
            path: PathBuf::from(relative),
            reason: format!("link target `{target}` is empty"),
        });
    }
    Ok(stack.iter().collect())
}

fn create_link(staging: &Path, relative: &str, target: &str) -> Result<(), RuntimeError> {
    let link_path = safe_join(staging, relative)?;
    let resolved_relative = resolve_link_target(relative, target)?;
    let resolved = safe_join(staging, &resolved_relative)?;
    let metadata =
        std::fs::metadata(&resolved).map_err(|error| RuntimeError::io(&resolved, error))?;
    if !metadata.is_file() {
        return Err(RuntimeError::InvalidRuntime {
            path: resolved,
            reason: "link target is not a regular file".to_owned(),
        });
    }
    canonicalize_within(staging, &resolved)?;
    if let Some(parent) = link_path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| RuntimeError::io(parent, error))?;
    }

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, &link_path)
            .map_err(|error| RuntimeError::io(&link_path, error))?;
    }
    #[cfg(not(unix))]
    {
        // Windows manifests contain no links; copying keeps a hostile one harmless
        std::fs::copy(&resolved, &link_path)
            .map_err(|error| RuntimeError::io(&link_path, error))?;
    }
    Ok(())
}

fn detect_image_type(home: &Path) -> RuntimeImageType {
    let names: [&str; 2] = if cfg!(windows) {
        ["javac.exe", "javac"]
    } else {
        ["javac", "javac.exe"]
    };
    if names
        .iter()
        .any(|name| home.join("bin").join(name).is_file())
    {
        RuntimeImageType::Jdk
    } else {
        RuntimeImageType::Jre
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::HttpSettings;
    use launcher_db::Database;
    use launcher_utils::hash_reader;

    use crate::tests_support::TestServer;

    fn sha1(bytes: &[u8]) -> String {
        hash_reader(HashAlgorithm::Sha1, bytes).expect("sha1")
    }

    async fn installer_for(
        root: PathBuf,
        index_url: String,
    ) -> (ManagedInstaller, Database, Database) {
        let registry_db = Database::open_in_memory().expect("registry db");
        let registry = RuntimeRegistry::new(registry_db.clone(), &root).expect("registry");
        let download_db = Database::open_in_memory().expect("download db");
        let downloads = DownloadManager::open(Default::default(), download_db.clone())
            .await
            .expect("downloads");
        let http = HttpClient::new(HttpSettings::default()).expect("http");
        let client = MojangRuntimeClient::new(http, index_url);
        (
            ManagedInstaller::new(root, registry, downloads, client),
            registry_db,
            download_db,
        )
    }

    #[tokio::test]
    async fn installs_files_directories_and_executables_from_a_local_manifest() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("runtimes");

        let java_bytes = b"#!/bin/sh\nexit 0\n".to_vec();
        let module_bytes = b"modules".to_vec();
        let release_bytes = b"JAVA_VERSION=\"17.0.9\"\n".to_vec();

        let files = serde_json::json!({
            "files": {
                "bin": {"type": "directory"},
                "lib": {"type": "directory"},
                "bin/java": {
                    "type": "file",
                    "executable": true,
                    "downloads": {"raw": {
                        "sha1": sha1(&java_bytes),
                        "size": java_bytes.len(),
                        "url": "PLACEHOLDER_JAVA"
                    }}
                },
                "lib/modules": {
                    "type": "file",
                    "downloads": {"raw": {
                        "sha1": sha1(&module_bytes),
                        "size": module_bytes.len(),
                        "url": "PLACEHOLDER_MODULES"
                    }}
                },
                "release": {
                    "type": "file",
                    "downloads": {"raw": {
                        "sha1": sha1(&release_bytes),
                        "size": release_bytes.len(),
                        "url": "PLACEHOLDER_RELEASE"
                    }}
                }
            }
        });
        let component_body = serde_json::to_vec(&files).expect("json");

        let server = TestServer::start().await;
        let manifest_url = server.url("/component.json");
        let component_body = String::from_utf8(component_body)
            .expect("utf8")
            .replace("PLACEHOLDER_JAVA", &server.url("/bin/java"))
            .replace("PLACEHOLDER_MODULES", &server.url("/lib/modules"))
            .replace("PLACEHOLDER_RELEASE", &server.url("/release"));
        // rewriting URLs changed the bytes, so rehash the final document
        let component_body = component_body.into_bytes();
        let component_sha1 = sha1(&component_body);
        let component_size = component_body.len();

        server.add("/component.json", component_body.clone());
        server.add("/bin/java", java_bytes.clone());
        server.add("/lib/modules", module_bytes.clone());
        server.add("/release", release_bytes.clone());

        let index = serde_json::json!({
            "windows-x64": {
                "java-runtime-gamma": [{
                    "manifest": {"sha1": component_sha1, "size": component_size, "url": manifest_url},
                    "version": {"name": "17.0.9", "released": "2026-01-01T00:00:00+00:00"}
                }]
            }
        });
        server.add("/all.json", serde_json::to_vec(&index).expect("index"));

        let (installer, registry_db, _download_db) =
            installer_for(root.clone(), server.url("/all.json")).await;
        let registered = installer
            .install(&ManagedInstallRequest::new("windows", "x64", 17), None)
            .await
            .expect("install");

        let home = std::path::Path::new(&registered.record.path);
        assert!(home.join("bin/java").is_file());
        assert!(home.join("lib/modules").is_file());
        assert!(home.join("release").is_file());
        assert_eq!(registered.record.major, 17);
        assert_eq!(
            registered.record.source,
            launcher_db::RuntimeSource::Managed
        );
        assert_eq!(registry_db.runtimes().count().await.expect("count"), 1);
    }

    #[tokio::test]
    async fn a_hash_mismatch_leaves_no_runtime_behind() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("runtimes");

        let java_bytes = b"corrupted".to_vec();
        let files = serde_json::json!({
            "files": {
                "bin": {"type": "directory"},
                "bin/java": {
                    "type": "file",
                    "executable": true,
                    "downloads": {"raw": {
                        "sha1": sha1(b"different"),
                        "size": java_bytes.len(),
                        "url": "PLACEHOLDER_JAVA"
                    }}
                }
            }
        });
        let server = TestServer::start().await;
        let body = String::from_utf8(serde_json::to_vec(&files).expect("json"))
            .expect("utf8")
            .replace("PLACEHOLDER_JAVA", &server.url("/bin/java"))
            .into_bytes();
        server.add("/component.json", body.clone());
        server.add("/bin/java", java_bytes);
        let index = serde_json::json!({
            "windows-x64": {
                "java-runtime-gamma": [{
                    "manifest": {
                        "sha1": sha1(&body),
                        "size": body.len(),
                        "url": server.url("/component.json")
                    },
                    "version": {"name": "17.0.9"}
                }]
            }
        });
        server.add("/all.json", serde_json::to_vec(&index).expect("index"));

        let (installer, registry_db, _download_db) =
            installer_for(root.clone(), server.url("/all.json")).await;
        let error = installer
            .install(&ManagedInstallRequest::new("windows", "x64", 17), None)
            .await
            .expect_err("mismatch");
        assert!(matches!(
            error,
            RuntimeError::DownloadFailed(_) | RuntimeError::HashMismatch { .. }
        ));
        assert!(!root.join("windows-x64").join("java-17").exists());
        assert_eq!(registry_db.runtimes().count().await.expect("count"), 0);
    }

    #[test]
    fn selection_reads_the_major_from_the_component_version() {
        let index = MojangRuntimeIndex::parse(
            serde_json::json!({
                "windows-x64": {
                    "jre-legacy": [{
                        "manifest": {"sha1": "a", "size": 1, "url": "https://example.com"},
                        "version": {"name": "8u51-cacert462b08"}
                    }],
                    "java-runtime-gamma": [{
                        "manifest": {"sha1": "b", "size": 1, "url": "https://example.com"},
                        "version": {"name": "17.0.21.1-1"}
                    }],
                    "java-runtime-delta": [{
                        "manifest": {"sha1": "c", "size": 1, "url": "https://example.com"},
                        "version": {"name": "21.0.13.1-1"}
                    }],
                    "java-runtime-gamma-snapshot": [{
                        "manifest": {"sha1": "d", "size": 1, "url": "https://example.com"},
                        "version": {"name": "17.0.21.1-1"}
                    }]
                }
            })
            .to_string()
            .as_bytes(),
        )
        .expect("index");

        let eight = index
            .component_for_major("windows-x64", 8, None)
            .expect("java 8");
        assert_eq!(eight.name, "jre-legacy");
        let seventeen = index
            .component_for_major("windows-x64", 17, None)
            .expect("java 17");
        assert_eq!(seventeen.name, "java-runtime-gamma");
        let forced = index
            .component_for_major("windows-x64", 8, Some("jre-legacy"))
            .expect("forced");
        assert_eq!(forced.name, "jre-legacy");
        assert!(index.component_for_major("windows-x64", 11, None).is_none());
    }

    #[test]
    fn hostile_manifest_paths_and_lzma_only_entries_are_rejected() {
        let manifest: ComponentManifest = serde_json::from_value(serde_json::json!({
            "files": {
                "../escape": {"type": "directory"},
                "bin/java": {
                    "type": "file",
                    "downloads": {"lzma": {"sha1": "a".repeat(40), "size": 1, "url": "https://example.com"}}
                }
            }
        }))
        .expect("manifest");
        let error = InstallPlan::build(&manifest).expect_err("hostile path");
        assert!(matches!(error, RuntimeError::InvalidRuntime { .. }));

        let manifest: ComponentManifest = serde_json::from_value(serde_json::json!({
            "files": {
                "bin/java": {
                    "type": "file",
                    "downloads": {"lzma": {"sha1": "a".repeat(40), "size": 1, "url": "https://example.com"}}
                }
            }
        }))
        .expect("manifest");
        let error = InstallPlan::build(&manifest).expect_err("lzma only");
        assert!(matches!(error, RuntimeError::LzmaOnlyEntry { .. }));
    }

    #[test]
    fn storage_platform_uses_os_arch_not_mojang_keys() {
        assert_eq!(
            storage_platform("linux", "x64").expect("linux"),
            "linux-x64"
        );
        assert_eq!(
            storage_platform("macos", "arm64").expect("macos"),
            "macos-arm64"
        );
        assert_eq!(
            storage_platform("windows", "x86_64").expect("windows"),
            "windows-x64"
        );
    }

    #[test]
    fn link_targets_cannot_escape_the_home() {
        assert!(resolve_link_target("legal/a/license", "../b/license").is_ok());
        assert!(resolve_link_target("legal/a/license", "../../../escape").is_err());
        assert!(resolve_link_target("release", "/etc/passwd").is_err());
    }
}
