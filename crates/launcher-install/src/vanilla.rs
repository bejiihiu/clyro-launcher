//! Vanilla Minecraft adapter.
//!
//! Vanilla is the base install: the client (or server) jar, the resolved
//! libraries and natives, the asset index plus its objects, and the version
//! document. The adapter does not download anything; it turns resolver output
//! into a plan the engine can execute and resume.

use async_trait::async_trait;
use launcher_metadata::{AssetIndexRef, DownloadInfo, LoaderVersion, VersionJson};
use launcher_resolver::{HashProvenance, ResolvedArtifact};
use launcher_storage::VersionLocation;

use std::collections::BTreeMap;

use crate::adapter::{LoaderAdapter, PlanContext, ResolvedLoader};
use crate::assets::{PlannedAssets, plan_assets};
use crate::error::InstallError;
use crate::plan::{
    ArtifactRole, ExtractSpec, GameRef, InstallPlan, InstallStep, PlanCategory, PlanPriority,
    PlannedArtifact, PlannedEmbeddedLibrary, PlannedHash, PlannedLogging, PlannedSidecar,
};
use crate::request::{InstallRequest, InstallSide};

/// Vanilla adapter.
#[derive(Debug, Default, Clone, Copy)]
pub struct VanillaAdapter;

impl VanillaAdapter {
    /// New adapter.
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl LoaderAdapter for VanillaAdapter {
    fn id(&self) -> &'static str {
        "vanilla"
    }

    async fn available_versions(
        &self,
        _game_version: &str,
    ) -> Result<Vec<LoaderVersion>, InstallError> {
        Ok(Vec::new())
    }

    async fn resolve(
        &self,
        request: &InstallRequest,
        game: &VersionJson,
    ) -> Result<ResolvedLoader, InstallError> {
        if game.id.as_str() != request.game.version {
            return Err(InstallError::request(format!(
                "metadata returned version `{}` for requested `{}`",
                game.id, request.game.version
            )));
        }
        if request.loader.is_some() {
            return Err(InstallError::unsupported(
                "the vanilla adapter cannot resolve a loader request",
            ));
        }
        Ok(ResolvedLoader::vanilla())
    }

    fn plan(&self, context: &PlanContext<'_>) -> Result<InstallPlan, InstallError> {
        compose_plan(context)
    }
}

/// Build the shared client/server plan.
///
/// Loader adapters reuse this: the merged dependency set already carries the loader
/// overlay's libraries first, and a hashless entry arrives with a
/// [`HashProvenance::Sidecar`] so the plan can record how it will be verified.
pub(crate) fn compose_plan(context: &PlanContext<'_>) -> Result<InstallPlan, InstallError> {
    compose_with(context, LoaderPlanExtra::default())
}

/// Extra content a loader adapter adds on top of the vanilla base plan.
#[derive(Default)]
pub(crate) struct LoaderPlanExtra {
    /// Installer jar identity, when processor steps need it.
    pub installer: Option<crate::plan::PlannedInstaller>,
    /// Installer libraries resolved from `install_profile.json`.
    pub installer_libraries: Vec<ResolvedArtifact>,
    /// Installer processor indices that apply to this side.
    pub processor_indices: Vec<usize>,
}

pub(crate) fn compose_with(
    context: &PlanContext<'_>,
    extra: LoaderPlanExtra,
) -> Result<InstallPlan, InstallError> {
    let mut artifacts = Vec::new();
    let mut natives = Vec::new();
    let mut embedded_libraries: BTreeMap<String, PlannedEmbeddedLibrary> = BTreeMap::new();
    let mut assets: Option<PlannedAssets> = None;
    let mut logging: Option<PlannedLogging> = None;

    match context.request.side {
        InstallSide::Client => {
            let client =
                context.merged.downloads.client.as_ref().ok_or_else(|| {
                    InstallError::request("version metadata has no client download")
                })?;
            artifacts.push(client_artifact(
                client,
                ArtifactRole::Client,
                "client",
                &version_file_path(context, "jar")?,
            )?);
            if context.request.options.optional_dependencies
                && let Some(mappings) = &context.merged.downloads.client_mappings
                && !mappings.is_empty()
            {
                artifacts.push(client_artifact(
                    mappings,
                    ArtifactRole::Library,
                    "client mappings",
                    &version_file_path(context, "client-mappings.txt")?,
                )?);
            }

            if let Some(client_logging) = context
                .merged
                .logging
                .as_ref()
                .and_then(|logging| logging.client.as_ref())
            {
                let (artifact, planned) =
                    logging_artifact(context, &client_logging.argument, &client_logging.file)?;
                logging = Some(planned);
                artifacts.push(artifact);
            }

            for library in &context.dependencies.libraries {
                push_resolved_library(
                    library,
                    ArtifactRole::Library,
                    &mut artifacts,
                    &mut embedded_libraries,
                )?;
            }
            for native in &context.dependencies.natives {
                let planned = library_artifact(native, ArtifactRole::Native)?;
                natives.push(planned.id.clone());
                artifacts.push(planned);
            }

            if let Some(index_ref) = &context.merged.asset_index {
                artifacts.push(asset_index_artifact(index_ref)?);
                if let Some(index) = context.asset_index {
                    let index_id = context.merged.asset_index_id().ok_or_else(|| {
                        InstallError::request(
                            "asset index was fetched but the version has no index id",
                        )
                    })?;
                    assets = Some(plan_assets(index, index_id, context.resources_base)?);
                }
            }
        }
        InstallSide::Server => {
            let server =
                context.merged.downloads.server.as_ref().ok_or_else(|| {
                    InstallError::request("version metadata has no server download")
                })?;
            artifacts.push(client_artifact(
                server,
                ArtifactRole::Server,
                "server",
                &version_file_path(context, "server.jar")?,
            )?);
            if context.request.options.optional_dependencies
                && let Some(mappings) = &context.merged.downloads.server_mappings
                && !mappings.is_empty()
            {
                artifacts.push(client_artifact(
                    mappings,
                    ArtifactRole::Library,
                    "server mappings",
                    &version_file_path(context, "server-mappings.txt")?,
                )?);
            }
            for library in &context.dependencies.libraries {
                push_resolved_library(
                    library,
                    ArtifactRole::Library,
                    &mut artifacts,
                    &mut embedded_libraries,
                )?;
            }
        }
    }

    for library in &extra.installer_libraries {
        push_installer_library(library, &mut artifacts, &mut embedded_libraries)?;
    }

    artifacts.sort_by(|left, right| {
        role_rank(left.role)
            .cmp(&role_rank(right.role))
            .then_with(|| left.relative_path.cmp(&right.relative_path))
            .then_with(|| left.id.cmp(&right.id))
    });
    natives.sort();

    let embedded_libraries: Vec<PlannedEmbeddedLibrary> =
        embedded_libraries.into_values().collect();

    let mut steps = Vec::with_capacity(artifacts.len() + 6);
    for artifact in &artifacts {
        steps.push(InstallStep::Download {
            artifact: artifact.id.clone(),
        });
    }
    if let Some(assets) = &assets
        && !assets.is_empty()
    {
        steps.push(InstallStep::DownloadAssets {
            index_id: assets.index_id.clone(),
        });
    }
    if !embedded_libraries.is_empty() {
        steps.push(InstallStep::ExtractInstallerLibraries {
            libraries: embedded_libraries
                .iter()
                .map(|lib| lib.id.clone())
                .collect(),
        });
    }
    if !natives.is_empty() {
        steps.push(InstallStep::ExtractNatives {
            artifacts: natives.clone(),
        });
    }
    if !extra.processor_indices.is_empty() {
        let loader = context
            .resolved
            .loader
            .as_ref()
            .map(|loader| loader.id.as_str())
            .unwrap_or("loader");
        for index in &extra.processor_indices {
            steps.push(InstallStep::RunProcessor {
                processor: crate::plan::processor_step_name(loader, *index),
            });
        }
    }
    steps.push(InstallStep::WriteVersionProfile {
        profile_id: context.profile.id.clone(),
    });
    steps.push(InstallStep::Verify {
        artifacts: artifacts
            .iter()
            .map(|artifact| artifact.id.clone())
            .collect(),
        include_assets: assets.as_ref().is_some_and(|assets| !assets.is_empty()),
    });
    steps.push(InstallStep::Commit {
        generation: context.generation,
    });

    let mut plan = InstallPlan {
        schema_version: crate::plan::PLAN_SCHEMA_VERSION,
        instance_id: context.request.instance_id.clone(),
        generation: context.generation,
        game: GameRef {
            version: context.request.game.version.clone(),
            channel: context.request.game.channel,
        },
        loader: context.resolved.loader.clone(),
        side: context.request.side,
        runtime: context.runtime.clone(),
        execution: crate::plan::PlanExecution {
            concurrency: u8::try_from(context.request.options.concurrency)
                .map_err(|_| InstallError::request("concurrency does not fit in a plan"))?,
            verify_existing: context.request.options.verify_existing,
            reserve_bytes: context.request.options.disk_reserve_bytes,
            processors: context.request.options.processors.clone(),
            processor_java: context
                .request
                .options
                .processor_java
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
        },
        profile: context.profile.clone(),
        installer: extra.installer,
        logging,
        embedded_libraries,
        artifacts,
        assets_index: assets,
        steps,
        estimated_disk_bytes: 0,
        estimated_by_category: Default::default(),
    };
    plan.refresh_estimates();
    plan.validate()?;
    Ok(plan)
}

fn role_rank(role: ArtifactRole) -> u8 {
    match role {
        ArtifactRole::Client | ArtifactRole::Server => 0,
        ArtifactRole::AssetIndex | ArtifactRole::Logging => 1,
        ArtifactRole::Library => 2,
        ArtifactRole::Native => 3,
    }
}

/// Route one resolved library to either a download artifact or installer extraction.
pub(crate) fn push_resolved_library(
    resolved: &ResolvedArtifact,
    role: ArtifactRole,
    artifacts: &mut Vec<PlannedArtifact>,
    embedded: &mut BTreeMap<String, PlannedEmbeddedLibrary>,
) -> Result<(), InstallError> {
    if resolved.url.is_none() && resolved.source.is_embedded() {
        let library = embedded_library(resolved)?;
        embedded.insert(library.relative_path.clone(), library);
        return Ok(());
    }
    artifacts.push(library_artifact(resolved, role)?);
    Ok(())
}

/// Route one installer library, keeping ids distinct from launch libraries.
fn push_installer_library(
    resolved: &ResolvedArtifact,
    artifacts: &mut Vec<PlannedArtifact>,
    embedded: &mut BTreeMap<String, PlannedEmbeddedLibrary>,
) -> Result<(), InstallError> {
    if resolved.url.is_none() && resolved.source.is_embedded() {
        let library = embedded_library(resolved)?;
        embedded.insert(library.relative_path.clone(), library);
        return Ok(());
    }
    let mut planned = library_artifact(resolved, ArtifactRole::Library)?;
    planned.id = format!("installer-library:{}", resolved.path);
    artifacts.push(planned);
    Ok(())
}

fn embedded_library(resolved: &ResolvedArtifact) -> Result<PlannedEmbeddedLibrary, InstallError> {
    let sha1 = resolved
        .hashes
        .iter()
        .find(|hash| hash.algorithm == launcher_utils::HashAlgorithm::Sha1)
        .ok_or_else(|| {
            InstallError::unsupported(format!(
                "embedded artifact `{}` has no SHA-1 to verify the installer entry",
                resolved.path
            ))
        })?;
    Ok(PlannedEmbeddedLibrary {
        id: format!("embedded:{}", resolved.path),
        relative_path: resolved.path.clone(),
        sha1: PlannedHash::new(sha1.algorithm, &sha1.hex)?,
        size: resolved.size,
    })
}

fn version_directory(context: &PlanContext<'_>) -> Result<String, InstallError> {
    let id = context.profile.id.as_str();
    let location = match context.profile.kind {
        crate::plan::ProfileKind::Vanilla => VersionLocation::vanilla(id)?,
        crate::plan::ProfileKind::Derived => {
            let loader = context
                .profile
                .loader
                .as_deref()
                .ok_or_else(|| InstallError::request("derived profile has no loader id"))?;
            VersionLocation::derived(loader, id)?
        }
    };
    Ok(location
        .relative_directory()?
        .to_string_lossy()
        .replace('\\', "/"))
}

fn version_file_path(context: &PlanContext<'_>, file: &str) -> Result<String, InstallError> {
    let id = context.profile.id.as_str();
    let directory = version_directory(context)?;
    let file = match file {
        "jar" => format!("{id}.jar"),
        "server.jar" => format!("server-{id}.jar"),
        "client-mappings.txt" => format!("{id}-client-mappings.txt"),
        "server-mappings.txt" => format!("{id}-server-mappings.txt"),
        other => other.to_owned(),
    };
    Ok(format!("{directory}/{file}"))
}

/// Plan the `logging.client.file` download and its launch-visible metadata.
fn logging_artifact(
    context: &PlanContext<'_>,
    argument: &str,
    file: &DownloadInfo,
) -> Result<(PlannedArtifact, PlannedLogging), InstallError> {
    let id = logging_file_id(&file.url)?;
    if argument.trim().is_empty() {
        return Err(InstallError::unsupported(
            "logging config without a JVM argument template",
        ));
    }
    let sha1 = file
        .sha1
        .as_deref()
        .ok_or_else(|| InstallError::unsupported("logging config without a SHA-1 digest"))?;
    let relative_path = format!("{}/logging/{id}", version_directory(context)?);
    let hash = PlannedHash::new(launcher_utils::HashAlgorithm::Sha1, sha1)?;
    let artifact = PlannedArtifact {
        id: format!("{}:{id}", ArtifactRole::Logging.as_str()),
        role: ArtifactRole::Logging,
        category: PlanCategory::Versions,
        relative_path: relative_path.clone(),
        url: file.url.clone(),
        size: file.size,
        hashes: vec![hash.clone()],
        sidecar: None,
        priority: PlanPriority::Normal,
        extract: None,
    };
    let planned = PlannedLogging {
        id,
        argument: argument.to_owned(),
        relative_path,
        hash,
    };
    Ok((artifact, planned))
}

/// Derive the published id from the logging file URL.
///
/// Mojang's `logging.client.file` block has no separate id field in our metadata
/// model; the URL's final segment is the published id (`client-1.12.xml`) and is
/// what the official launcher uses. A multi-segment or unsafe name is rejected.
fn logging_file_id(url: &str) -> Result<String, InstallError> {
    let without_query = url.split(['?', '#']).next().unwrap_or(url);
    let name = without_query.rsplit('/').next().unwrap_or_default();
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['\\', '/', ':', '\0'])
        || name.chars().any(char::is_control)
        || name.chars().count() > 128
    {
        return Err(InstallError::request(format!(
            "logging file url `{url}` does not name a plain file"
        )));
    }
    Ok(name.to_owned())
}

fn client_artifact(
    info: &DownloadInfo,
    role: ArtifactRole,
    label: &str,
    relative_path: &str,
) -> Result<PlannedArtifact, InstallError> {
    if info.is_empty() {
        return Err(InstallError::request(format!(
            "{label} download has an empty url"
        )));
    }
    let sha1 = info.sha1.as_deref().ok_or_else(|| {
        InstallError::unsupported(format!("{label} download without a SHA-1 digest"))
    })?;
    Ok(PlannedArtifact {
        id: format!("{}:{relative_path}", role.as_str()),
        role,
        category: PlanCategory::Versions,
        relative_path: relative_path.to_owned(),
        url: info.url.clone(),
        size: info.size,
        hashes: vec![PlannedHash::new(launcher_utils::HashAlgorithm::Sha1, sha1)?],
        sidecar: None,
        priority: PlanPriority::Critical,
        extract: None,
    })
}

pub(crate) fn library_artifact(
    artifact: &ResolvedArtifact,
    role: ArtifactRole,
) -> Result<PlannedArtifact, InstallError> {
    let url = artifact.url.as_ref().ok_or_else(|| {
        InstallError::unsupported(format!(
            "artifact `{}` is embedded in an installer archive",
            artifact.path
        ))
    })?;
    let mut hashes = Vec::with_capacity(artifact.hashes.len());
    for hash in &artifact.hashes {
        hashes.push(PlannedHash::new(hash.algorithm, &hash.hex)?);
    }
    let sidecar = match (&artifact.provenance, artifact.hashes.is_empty()) {
        (HashProvenance::Sidecar { algorithm, url }, true) => Some(PlannedSidecar {
            algorithm: *algorithm,
            url: url.to_string(),
        }),
        (HashProvenance::Sidecar { .. }, false) | (HashProvenance::Inline, _) => None,
    };
    if hashes.is_empty() && sidecar.is_none() {
        return Err(InstallError::unsupported(format!(
            "artifact `{}` has no digest and no sidecar",
            artifact.path
        )));
    }
    let extract = artifact.native.as_ref().and_then(|native| {
        (!native.exclude.is_empty()).then(|| ExtractSpec {
            excludes: native.exclude.clone(),
        })
    });
    Ok(PlannedArtifact {
        id: format!("{}:{}", role.as_str(), artifact.path),
        role,
        category: PlanCategory::Libraries,
        relative_path: artifact.path.clone(),
        url: url.to_string(),
        size: artifact.size,
        hashes,
        sidecar,
        priority: PlanPriority::Normal,
        extract,
    })
}

fn asset_index_artifact(reference: &AssetIndexRef) -> Result<PlannedArtifact, InstallError> {
    if reference.url.trim().is_empty() {
        return Err(InstallError::request("asset index has an empty url"));
    }
    let sha1 = reference
        .sha1
        .as_deref()
        .ok_or_else(|| InstallError::unsupported("asset index without a SHA-1 digest"))?;
    Ok(PlannedArtifact {
        id: format!("{}:{}", ArtifactRole::AssetIndex.as_str(), reference.id),
        role: ArtifactRole::AssetIndex,
        category: PlanCategory::Assets,
        relative_path: format!("indexes/{}.json", reference.id),
        url: reference.url.clone(),
        size: reference.size,
        hashes: vec![PlannedHash::new(launcher_utils::HashAlgorithm::Sha1, sha1)?],
        sidecar: None,
        priority: PlanPriority::Critical,
        extract: None,
    })
}
