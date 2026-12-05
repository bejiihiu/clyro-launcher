//! Java runtime management: detection, discovery, provisioning and selection.
//!
//! The crate answers one question for the launch engine: which JVM should run
//! this instance, and where does it come from? It never writes into a system
//! JDK, never trusts a downloaded archive without checking its hash, and never
//! shows a partially installed runtime to the database.
//!
//! # Sources
//!
//! - **Managed** - installed from Mojang's `all.json` (primary) or Adoptium
//!   Temurin (explicit fallback) under `<runtimes>/<os>-<arch>/java-<major>`.
//! - **System** - discovered from `JAVA_HOME`, `PATH`, Program Files, `/usr/lib/jvm`,
//!   `/Library/Java/JavaVirtualMachines` and their macOS/Linux siblings.
//! - **Custom** - a runtime id the user picked explicitly.
//!
//! # Detection
//!
//! Every JRE ships a `release` file, so discovery reads that first and only
//! probes with `java -XshowSettings:properties -version` when the file is
//! missing. [`JavaProbe`] is the process boundary; tests inject a double.
//!
//! # Safety
//!
//! Installs land in `<runtimes>/.staging/<uuid>` and move into place only after
//! size and SHA-1/SHA-256 checks pass. Adoptium ZIPs go through the same path,
//! size, ratio, duplicate and symlink guards as the archive layer. Mojang
//! symlink entries are re-created only when the target stays inside the home.
//!
//! # Example
//!
//! ```no_run
//! use std::sync::Arc;
//! use launcher_db::Database;
//! use launcher_download::{DownloadManager, DownloadManagerConfig};
//! use launcher_runtime::{RuntimeManager, RuntimeManagerConfig, RuntimeRequirement};
//!
//! # async fn run(storage: Arc<dyn launcher_storage::StorageManager>) -> Result<(), Box<dyn std::error::Error>> {
//! let database = Database::open("launcher.db")?;
//! let downloads = DownloadManager::open(DownloadManagerConfig::default(), database.clone()).await?;
//! let manager = RuntimeManager::open(storage, database, downloads, RuntimeManagerConfig::default()).await?;
//! let report = manager.discover().await?;
//! let selection = manager
//!     .select_for(&RuntimeRequirement::new(21, "windows", "x64"))
//!     .await?;
//! println!("{}", selection.explanation);
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod adoptium;
pub mod compat;
pub mod discover;
pub mod error;
pub mod events;
mod http;
pub mod java;
pub mod managed;
pub mod manager;
mod staging;

#[cfg(test)]
mod tests_support;

pub use adoptium::{
    AdoptiumBinary, AdoptiumInstaller, AdoptiumPackage, AdoptiumRelease, AdoptiumVersion,
    DEFAULT_ADOPTIUM_BASE, ExtractionReport, ZipLimits, extract_zip, extract_zip_with,
    find_java_home,
};
pub use compat::{
    RuntimeRequirement, RuntimeSelection, RuntimeStrategy, SelectionCandidate, select,
};
pub use discover::{
    DiscoveryConfig, DiscoveryReport, DiscoveryWarning, default_os_roots, discover, discover_system,
};
pub use error::RuntimeError;
pub use events::{InstallPhase, InstallProgress, ProgressSink, RuntimeEvent};
pub use http::HttpSettings;
pub use java::{
    JavaProbe, JavaRuntime, JavaVersion, ProbeError, ProbeOutput, ProbeProperties,
    ProcessJavaProbe, ReleaseFile, detect_without_exec, home_installed_at, host_arch, host_os,
    normalize_arch_hint, normalize_os_hint, parse_release, parse_show_settings,
    resolve_java_executable, runtime_from_probe, vendor_slug,
};
pub use managed::{
    ComponentManifest, ComponentManifestRef, DEFAULT_MOJANG_RUNTIME_INDEX, ManagedInstallRequest,
    ManagedInstaller, ManifestDownload, ManifestDownloads, ManifestEntry, MojangComponentVersion,
    MojangRuntimeComponent, MojangRuntimeIndex, SelectedComponent,
};
pub use manager::{
    DedupeReport, DuplicateGroup, RuntimeCheck, RuntimeManager, RuntimeManagerConfig,
};
