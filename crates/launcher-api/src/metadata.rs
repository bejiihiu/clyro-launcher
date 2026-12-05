//! Version, loader and Java runtime catalogs.

use std::path::PathBuf;

use launcher_core::LoaderId;
use launcher_db::RuntimeSource;
use launcher_metadata::{LoaderVersion, VersionId, VersionSummary};
use launcher_runtime::{
    JavaRuntime, RuntimeCheck, RuntimeRequirement, RuntimeSelection, host_arch, host_os,
};
use launcher_utils::OperationId;
use serde::{Deserialize, Serialize};

use crate::error::{ApiError, ApiErrorCode};
use crate::events::{LauncherEvent, MetadataResource};
use crate::launcher::Launcher;

/// One loader release row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoaderVersionInfo {
    /// Version string the loader provider uses.
    pub version: String,
    /// Maven coordinate.
    pub maven: String,
    /// `stable`, `unstable` or `unknown` when the provider omits the flag.
    pub channel: String,
    /// Build number, when published.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<u32>,
    /// Artifact size, when published.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

impl From<LoaderVersion> for LoaderVersionInfo {
    fn from(value: LoaderVersion) -> Self {
        Self {
            version: value.version,
            maven: value.maven,
            channel: value.channel.as_str().to_owned(),
            build: value.build,
            size: value.file_size,
        }
    }
}

/// Loader game versions and the releases the provider lists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoaderCatalog {
    /// Supported Minecraft versions.
    pub game_versions: Vec<String>,
    /// Loader releases.
    pub versions: Vec<LoaderVersionInfo>,
}

/// Which runtime installer to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JavaVendor {
    /// Mojang's managed JRE.
    Managed,
    /// Adoptium Temurin.
    Adoptium,
}

/// Request to install a Java runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JavaInstallRequest {
    /// Java major.
    pub major: u16,
    /// Installer family.
    #[serde(default = "default_vendor")]
    pub vendor: JavaVendor,
    /// Mojang component name, when the caller already knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub component: Option<String>,
}

const fn default_vendor() -> JavaVendor {
    JavaVendor::Managed
}

/// Stable Java runtime view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JavaRuntimeInfo {
    /// Database id when the runtime is registered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Absolute `bin/java`.
    pub path: PathBuf,
    /// Absolute home.
    pub home: PathBuf,
    /// Java major.
    pub major: u32,
    /// Full version.
    pub full_version: String,
    /// Vendor.
    pub vendor: String,
    /// Architecture.
    pub arch: String,
    /// OS.
    pub os: String,
    /// `managed`, `system` or `custom`.
    pub source: String,
    /// Unix seconds of installation or discovery.
    pub installed_at: i64,
}

impl JavaRuntimeInfo {
    /// Project a detected runtime without a database id.
    pub fn from_runtime(runtime: JavaRuntime) -> Self {
        Self {
            id: None,
            path: runtime.path,
            home: runtime.home,
            major: runtime.major,
            full_version: runtime.full_version,
            vendor: runtime.vendor,
            arch: runtime.arch,
            os: runtime.os,
            source: source_label(runtime.source),
            installed_at: runtime.installed_at,
        }
    }
}

/// Selection answer for the UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JavaSelectionInfo {
    /// Runtime id.
    pub id: String,
    /// Selected runtime.
    pub runtime: JavaRuntimeInfo,
    /// Strategy label.
    pub strategy: String,
    /// Why this runtime won.
    pub explanation: String,
}

impl From<RuntimeSelection> for JavaSelectionInfo {
    fn from(value: RuntimeSelection) -> Self {
        Self {
            id: value.id,
            runtime: JavaRuntimeInfo::from_runtime(value.runtime),
            strategy: value.strategy.as_str().to_owned(),
            explanation: value.explanation,
        }
    }
}

/// Result of verifying one runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JavaCheckInfo {
    /// Runtime id.
    pub runtime_id: String,
    /// Still usable.
    pub healthy: bool,
    /// Java binary, when found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub java_binary: Option<PathBuf>,
    /// Human detail.
    pub detail: String,
}

impl From<RuntimeCheck> for JavaCheckInfo {
    fn from(value: RuntimeCheck) -> Self {
        Self {
            runtime_id: value.runtime_id,
            healthy: value.healthy,
            java_binary: value.java_binary,
            detail: value.detail,
        }
    }
}

impl Launcher {
    /// Minecraft version manifest rows.
    pub async fn minecraft_versions(&self) -> Result<Vec<VersionSummary>, ApiError> {
        let versions = self.inner.metadata.mojang.summaries().await?;
        let operation = OperationId::new();
        self.emit(LauncherEvent::Metadata {
            operation,
            resource: MetadataResource::MinecraftVersions,
            count: versions.len(),
        });
        Ok(versions)
    }

    /// Full Mojang manifest, including per-version URLs.
    pub async fn minecraft_manifest(&self) -> Result<launcher_metadata::VersionManifest, ApiError> {
        Ok(self.inner.metadata.mojang.manifest().await?)
    }

    /// One Minecraft version document.
    pub async fn minecraft_version(
        &self,
        id: &str,
    ) -> Result<launcher_metadata::VersionJson, ApiError> {
        let id = VersionId::new(id)?;
        Ok(self.inner.metadata.mojang.version(&id).await?)
    }

    /// Game versions a loader supports.
    pub async fn loader_game_versions(&self, loader: &LoaderId) -> Result<Vec<String>, ApiError> {
        let versions = match loader {
            LoaderId::Fabric => self
                .inner
                .metadata
                .fabric
                .game_versions()
                .await?
                .into_iter()
                .map(|entry| entry.version)
                .collect(),
            LoaderId::Quilt => self
                .inner
                .metadata
                .quilt
                .game_versions()
                .await?
                .into_iter()
                .map(|entry| entry.version)
                .collect(),
            LoaderId::Forge => {
                let metadata = self.inner.metadata.forge.maven_metadata().await?;
                let mut seen = std::collections::BTreeSet::new();
                metadata
                    .versions
                    .into_iter()
                    .filter_map(|version| {
                        launcher_metadata::forge_game_version(&version)
                            .map(str::to_owned)
                            .filter(|game| seen.insert(game.clone()))
                    })
                    .collect()
            }
            LoaderId::NeoForge => self.inner.metadata.neoforge.game_versions().await?,
            LoaderId::Vanilla | LoaderId::Custom(_) => {
                return Err(ApiError::new(
                    ApiErrorCode::Unsupported,
                    format!("loader `{loader}` has no metadata catalog"),
                ));
            }
        };
        Ok(versions)
    }

    /// Loader releases for one game version.
    pub async fn loader_versions(
        &self,
        loader: &LoaderId,
        game: &str,
    ) -> Result<Vec<LoaderVersionInfo>, ApiError> {
        let versions: Vec<LoaderVersionInfo> = match loader {
            LoaderId::Fabric => {
                ensure_game(
                    &self
                        .inner
                        .metadata
                        .fabric
                        .game_versions()
                        .await?
                        .into_iter()
                        .map(|entry| entry.version)
                        .collect::<Vec<_>>(),
                    game,
                    "fabric",
                )?;
                self.inner
                    .metadata
                    .fabric
                    .loader_versions()
                    .await?
                    .into_iter()
                    .map(LoaderVersionInfo::from)
                    .collect()
            }
            LoaderId::Quilt => {
                ensure_game(
                    &self
                        .inner
                        .metadata
                        .quilt
                        .game_versions()
                        .await?
                        .into_iter()
                        .map(|entry| entry.version)
                        .collect::<Vec<_>>(),
                    game,
                    "quilt",
                )?;
                self.inner
                    .metadata
                    .quilt
                    .loader_versions()
                    .await?
                    .into_iter()
                    .map(LoaderVersionInfo::from)
                    .collect()
            }
            LoaderId::Forge => self
                .inner
                .metadata
                .forge
                .versions_for_game(game)
                .await?
                .into_iter()
                .map(|version| LoaderVersionInfo {
                    maven: format!("net.minecraftforge:forge:{version}"),
                    version,
                    channel: "unknown".to_owned(),
                    build: None,
                    size: None,
                })
                .collect(),
            LoaderId::NeoForge => self
                .inner
                .metadata
                .neoforge
                .versions_for_game(game)
                .await?
                .into_iter()
                .map(|version| LoaderVersionInfo {
                    maven: format!("net.neoforged:neoforge:{version}"),
                    version,
                    channel: "unknown".to_owned(),
                    build: None,
                    size: None,
                })
                .collect(),
            LoaderId::Vanilla | LoaderId::Custom(_) => {
                return Err(ApiError::new(
                    ApiErrorCode::Unsupported,
                    format!("loader `{loader}` has no metadata catalog"),
                ));
            }
        };
        let operation = OperationId::new();
        self.emit(LauncherEvent::Metadata {
            operation,
            resource: MetadataResource::LoaderVersions,
            count: versions.len(),
        });
        Ok(versions)
    }

    /// Both catalogs in one call.
    pub async fn loader_catalog(
        &self,
        loader: &LoaderId,
        game: &str,
    ) -> Result<LoaderCatalog, ApiError> {
        let game_versions = self.loader_game_versions(loader).await?;
        let versions = self.loader_versions(loader, game).await?;
        Ok(LoaderCatalog {
            game_versions,
            versions,
        })
    }

    /// Every registered runtime whose binary still exists.
    pub async fn java_runtimes(&self) -> Result<Vec<JavaRuntimeInfo>, ApiError> {
        let runtimes = self.inner.runtimes.list().await?;
        let infos = self.enrich_java_ids(runtimes).await?;
        self.emit(LauncherEvent::Metadata {
            operation: OperationId::new(),
            resource: MetadataResource::JavaRuntimes,
            count: infos.len(),
        });
        Ok(infos)
    }

    /// Discover system and managed runtimes.
    pub async fn discover_java(&self) -> Result<Vec<JavaRuntimeInfo>, ApiError> {
        let _gate = self.inner.runtime_lock.lock().await;
        let operation = OperationId::new();
        self.inner.operations.set_runtime(operation);
        let result = self.inner.runtimes.discover().await;
        self.inner.operations.clear_runtime();
        match result {
            Ok(report) => {
                if !report.warnings.is_empty() {
                    self.emit(LauncherEvent::Diagnostics {
                        operation,
                        level: crate::events::DiagnosticLevel::Warning,
                        message: format!(
                            "java discovery reported {} warning(s)",
                            report.warnings.len()
                        ),
                    });
                }
                self.enrich_java_ids(report.runtimes).await
            }
            Err(error) => Err(ApiError::from(error)),
        }
    }

    async fn enrich_java_ids(
        &self,
        runtimes: Vec<JavaRuntime>,
    ) -> Result<Vec<JavaRuntimeInfo>, ApiError> {
        let records = self.inner.db.runtimes().list().await?;
        let by_home: std::collections::HashMap<String, String> = records
            .into_iter()
            .map(|record| (record.path, record.id))
            .collect();
        Ok(runtimes
            .into_iter()
            .map(|runtime| {
                let mut info = JavaRuntimeInfo::from_runtime(runtime);
                info.id = by_home
                    .get(&info.home.to_string_lossy().into_owned())
                    .cloned();
                info
            })
            .collect())
    }

    /// Install a managed or Adoptium runtime.
    pub async fn install_java(
        &self,
        request: JavaInstallRequest,
    ) -> Result<JavaRuntimeInfo, ApiError> {
        self.require_online()?;
        if request.major == 0 {
            return Err(ApiError::invalid("Java major must be positive"));
        }
        let _gate = self.inner.runtime_lock.lock().await;
        let operation = OperationId::new();
        self.inner.operations.set_runtime(operation);
        let result = match request.vendor {
            JavaVendor::Managed => {
                self.inner
                    .runtimes
                    .install_managed(
                        &host_os(),
                        &host_arch(),
                        u32::from(request.major),
                        request.component.as_deref(),
                    )
                    .await
            }
            JavaVendor::Adoptium => {
                self.inner
                    .runtimes
                    .install_adoptium(&host_os(), &host_arch(), u32::from(request.major))
                    .await
            }
        };
        self.inner.operations.clear_runtime();
        let registered = result?;
        Ok(JavaRuntimeInfo {
            id: Some(registered.record.id),
            path: registered.java_binary,
            home: PathBuf::from(registered.record.path),
            major: u32::try_from(registered.record.major).unwrap_or(0),
            full_version: registered.record.version,
            vendor: registered.record.vendor,
            arch: registered.record.arch,
            os: registered.record.os,
            source: source_label(registered.record.source),
            installed_at: registered.record.verified_at.unwrap_or(0),
        })
    }

    /// Verify one runtime.
    pub async fn verify_java(&self, runtime_id: &str) -> Result<JavaCheckInfo, ApiError> {
        let _gate = self.inner.runtime_lock.lock().await;
        let operation = OperationId::new();
        self.inner.operations.set_runtime(operation);
        let result = self.inner.runtimes.verify(runtime_id).await;
        self.inner.operations.clear_runtime();
        Ok(JavaCheckInfo::from(result?))
    }

    /// Remove a managed runtime.
    pub async fn remove_java(&self, runtime_id: &str) -> Result<bool, ApiError> {
        let _gate = self.inner.runtime_lock.lock().await;
        let operation = OperationId::new();
        self.inner.operations.set_runtime(operation);
        let result = self.inner.runtimes.remove(runtime_id).await;
        self.inner.operations.clear_runtime();
        Ok(result?)
    }

    /// Persist the default Java major used when an instance does not pin one.
    pub fn set_default_java(&self, major: u16) -> Result<(), ApiError> {
        if major == 0 || major > 255 {
            return Err(ApiError::invalid("Java major must be between 1 and 255"));
        }
        let path = crate::config::LauncherConfig::path_in(&self.inner.data_root);
        let mut config = crate::config::LauncherConfig::load_or_default(&path)?;
        config.data_root = Some(self.inner.data_root.clone());
        config.java.default_major = major;
        config.save(&path)
    }

    /// Select a runtime for a requirement.
    pub async fn select_java(
        &self,
        requirement: &RuntimeRequirement,
    ) -> Result<JavaSelectionInfo, ApiError> {
        Ok(self.inner.runtimes.select_for(requirement).await?.into())
    }

    /// Default runtime requirement for a major on this host.
    pub fn java_requirement(major: u32) -> RuntimeRequirement {
        RuntimeRequirement::new(major, host_os(), host_arch())
    }
}

fn ensure_game(versions: &[String], game: &str, loader: &str) -> Result<(), ApiError> {
    if versions.iter().any(|candidate| candidate == game) {
        Ok(())
    } else {
        Err(ApiError::new(
            ApiErrorCode::NotFound,
            format!("{loader} has no metadata for Minecraft `{game}`"),
        ))
    }
}

fn source_label(source: RuntimeSource) -> String {
    match source {
        RuntimeSource::Managed => "managed",
        RuntimeSource::System => "system",
        RuntimeSource::Custom => "custom",
    }
    .to_owned()
}
