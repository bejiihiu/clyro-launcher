//! Turning a scan and provider matches into `pack.toml` plus a lock.
//!
//! The plan keeps two things separate: the manifest (intent) and the lock (exact
//! bytes). It never invents a provider size or a hash. A local file always has
//! SHA-256 because it was just read; provider metadata is cross-checked against
//! that size and SHA-1. If a CurseForge assignment has no validated metadata, the
//! lock is a Draft with a provider-resolvable entry, not a Final lock with fake
//! bytes. If a file has neither a source nor an explicit decision, the plan is a
//! review result with no lock at all.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use launcher_core::InstanceManifest;
use pack_core::model::artifact::{Artifact, ArtifactKind, ArtifactMetadata};
use pack_core::model::dependency::{
    ContentProvider as DependencyProvider, Dependency, DependencyKind, DependencyOrigin,
    DependencyRelation, VersionConstraint,
};
use pack_core::model::lock::{OverrideEntry, OverrideSet, PackLock, ReleaseMetadata};
use pack_core::model::manifest::{Distribution, Links, OverrideLayout, PackManifest};
use pack_core::model::runtime::{GameRef, JavaRequirement, LoaderRef, LoaderType, LockedRuntime};
use pack_core::model::source::ArtifactSource;
use pack_core::model::stage::LockStage;
use pack_core::schema::MANIFEST_SCHEMA_VERSION;
use pack_core::{ArtifactHashes, ArtifactId, PackId, ReleaseChannel, Side};
use pack_lock::{LockBuilder, LockDigest};
use semver::Version;

use crate::error::{PublishError, PublishResult};
use crate::matching::{FileOrigin, MatchReport, ProviderFileMeta};
use crate::scan::{ScanCategory, ScanReport, ScannedFile};

/// Default ceiling for everything embedded into one repository commit.
pub const DEFAULT_MAX_EMBEDDED_TOTAL_BYTES: u64 = 50 * 1024 * 1024;

/// The parts of `pack.toml` the caller must decide.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishIdentity {
    /// Stable pack id.
    pub id: PackId,
    /// Display name.
    pub name: String,
    /// Pack version, independent from the game version.
    pub version: Version,
    /// One-line summary.
    pub summary: Option<String>,
    /// Long Markdown description.
    pub description: Option<String>,
    /// Credits.
    pub authors: Vec<String>,
    /// SPDX license expression.
    pub license: Option<String>,
    /// Documentation links.
    pub links: Links,
    /// Target game.
    pub game: GameRef,
    /// Loader, absent for vanilla.
    pub loader: Option<LoaderRef>,
    /// Java requirement.
    pub java: Option<JavaRequirement>,
    /// Default release channel.
    pub channel: ReleaseChannel,
    /// Whether the license allows forks.
    pub allow_fork: bool,
}

impl PublishIdentity {
    /// Minimal identity with no loader and no Java requirement.
    pub fn new(id: PackId, name: impl Into<String>, version: Version, game: GameRef) -> Self {
        Self {
            id,
            name: name.into(),
            version,
            summary: None,
            description: None,
            authors: Vec::new(),
            license: None,
            links: Links::default(),
            game,
            loader: None,
            java: None,
            channel: ReleaseChannel::Stable,
            allow_fork: false,
        }
    }

    /// Derives identity fields from an installed instance.
    ///
    /// A loader without a pinned version is refused: a pack lock may not contain a
    /// floating loader.
    pub fn from_instance(
        instance: &InstanceManifest,
        id: PackId,
        version: Version,
    ) -> PublishResult<Self> {
        let loader = match instance.loader.id.as_str() {
            "vanilla" => None,
            "fabric" | "quilt" | "forge" | "neoforge" => {
                let loader_type: LoaderType =
                    instance
                        .loader
                        .id
                        .as_str()
                        .parse()
                        .map_err(|error| PublishError::Config {
                            detail: format!("unsupported loader `{}`: {error}", instance.loader.id),
                        })?;
                let pinned = instance.loader.version.clone().ok_or_else(|| PublishError::Config {
                    detail: format!(
                        "loader `{}` has no pinned version; publishing a floating loader is not allowed",
                        instance.loader.id
                    ),
                })?;
                Some(LoaderRef::new(loader_type, pinned))
            }
            other => {
                return Err(PublishError::Config {
                    detail: format!("loader `{other}` cannot be represented in a pack.toml"),
                });
            }
        };

        Ok(Self {
            id,
            name: instance.name.clone(),
            version,
            summary: None,
            description: None,
            authors: Vec::new(),
            license: None,
            links: Links::default(),
            game: GameRef::minecraft(instance.game.version.clone()),
            loader,
            java: Some(JavaRequirement::exact(u32::from(
                instance.runtime.java_major,
            ))),
            channel: ReleaseChannel::Stable,
            allow_fork: false,
        })
    }
}

/// Inputs for [`build_plan`].
#[derive(Clone, Debug)]
pub struct PlanOptions {
    /// Manifest identity.
    pub identity: PublishIdentity,
    /// Icon bytes. When set, the manifest points at `icon.png`.
    pub icon_png: Option<Vec<u8>>,
    /// Total bytes of embedded objects allowed in one repository.
    pub max_embedded_total_bytes: u64,
}

impl PlanOptions {
    /// Plan options with no icon and the default embed budget.
    pub fn new(identity: PublishIdentity) -> Self {
        Self {
            identity,
            icon_png: None,
            max_embedded_total_bytes: DEFAULT_MAX_EMBEDDED_TOTAL_BYTES,
        }
    }
}

/// One local file the layout must copy into the repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Payload {
    /// Canonical local file.
    pub source_path: PathBuf,
    /// Repository-relative destination.
    pub repo_path: String,
    /// Instance-relative destination.
    pub target: String,
    /// Exact size.
    pub size: u64,
    /// SHA-256 the layout re-checks before writing.
    pub sha256: String,
    /// Whether this is an embedded artifact or an override.
    pub kind: PayloadKind,
}

/// Which part of the repository a payload belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PayloadKind {
    /// `files/sha256/<digest>` bytes for an embedded artifact.
    Embedded,
    /// A file below `overrides/`.
    Override,
}

/// Where a preview row came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviewScope {
    /// A downloaded or embedded artifact.
    Artifact,
    /// `overrides/common`.
    CommonOverride,
    /// `overrides/client`.
    ClientOverride,
    /// `overrides/server`.
    ServerOverride,
}

impl PreviewScope {
    /// Stable token.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Artifact => "artifact",
            Self::CommonOverride => "overrides/common",
            Self::ClientOverride => "overrides/client",
            Self::ServerOverride => "overrides/server",
        }
    }
}

/// One row of the publish preview.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewFile {
    /// Instance-relative target.
    pub path: String,
    /// Repository-relative location, or the source tag for provider files.
    pub repository_path: String,
    /// Artifact kind or `override`.
    pub kind: String,
    /// Applicability.
    pub side: Side,
    /// Exact size; zero only for an unresolved draft entry.
    pub size: u64,
    /// SHA-256 when known.
    pub sha256: Option<String>,
    /// Source tag.
    pub source: String,
    /// Which layer/file kind.
    pub scope: PreviewScope,
}

/// A distribution fact the user must see before publishing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DistributionWarning {
    /// Instance-relative path.
    pub path: String,
    /// Machine code.
    pub code: String,
    /// Ready-to-show message.
    pub message: String,
}

/// A provider entry that has a source but no validated size/hashes yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnresolvedArtifact {
    /// Instance-relative path.
    pub path: String,
    /// Source tag.
    pub source: String,
    /// Why it is unresolved.
    pub detail: String,
}

/// The review surface shown before a publish.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishPreview {
    /// Included artifacts and overrides.
    pub files: Vec<PreviewFile>,
    /// Files that still block publication.
    pub unmatched: Vec<crate::matching::UnmatchedFile>,
    /// Provider entries that force a Draft lock.
    pub unresolved: Vec<UnresolvedArtifact>,
    /// Redistribution and provider warnings.
    pub distribution_warnings: Vec<DistributionWarning>,
    /// Canonical digest of the lock, when one was built.
    pub lock_digest: Option<LockDigest>,
    /// Total installed size in bytes.
    pub size: u64,
    /// True when a Final lock was produced and nothing blocks publication.
    pub ready: bool,
    /// Stage of the lock, if any.
    pub stage: Option<LockStage>,
}

/// A plan plus the local bytes the layout still has to read.
#[derive(Clone, Debug)]
pub struct PublishPlan {
    /// Canonical `pack.toml` model.
    pub manifest: PackManifest,
    /// Final or Draft lock. `None` means the preview is a review only.
    pub lock: Option<PackLock>,
    /// Stage of `lock`.
    pub stage: Option<LockStage>,
    /// Review surface.
    pub preview: PublishPreview,
    /// Local files to copy into the repository.
    pub payloads: Vec<Payload>,
    /// Optional PNG icon.
    pub icon_png: Option<Vec<u8>>,
}

impl PublishPlan {
    /// Refuses to serve as a publish source unless a Final lock exists.
    pub fn ensure_ready(&self) -> PublishResult<&PackLock> {
        match (&self.lock, self.stage) {
            (Some(lock), Some(LockStage::Final)) if self.preview.ready => Ok(lock),
            (Some(_), Some(LockStage::Draft)) => Err(PublishError::NotReady {
                detail: "the lock is still a draft; resolve the listed provider entries first"
                    .to_owned(),
            }),
            (None, _) => Err(PublishError::NotReady {
                detail: format!(
                    "{} file(s) still need a source decision",
                    self.preview.unmatched.len()
                ),
            }),
            _ => Err(PublishError::NotReady {
                detail: "the plan has no publishable lock".to_owned(),
            }),
        }
    }
}

/// Builds the manifest, lock and preview from a scan and its matches.
pub fn build_plan(
    scan: &ScanReport,
    matches: &MatchReport,
    options: &PlanOptions,
) -> PublishResult<PublishPlan> {
    if let Some(icon) = options.icon_png.as_deref()
        && !icon.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A])
    {
        return Err(PublishError::Config {
            detail: "the icon must be a PNG file".to_owned(),
        });
    }

    let by_path: BTreeMap<&str, &crate::matching::MatchedFile> = matches
        .files
        .iter()
        .map(|matched| (matched.file.relative_path.as_str(), matched))
        .collect();

    let mut artifacts = Vec::new();
    let mut overrides = OverrideSet::default();
    let mut payloads = Vec::new();
    let mut preview_files = Vec::new();
    let mut distribution_warnings = Vec::new();
    let mut unresolved = Vec::new();
    let mut used_ids = BTreeSet::new();
    let mut embedded_total = 0u64;

    for file in &scan.files {
        let Some(matched) = by_path.get(file.relative_path.as_str()).copied() else {
            if file.category.is_artifact() || file.category == ScanCategory::Other {
                return Err(PublishError::Unmatched {
                    path: file.relative_path.clone(),
                });
            }
            push_override(file, &mut overrides, &mut payloads, &mut preview_files)?;
            if file.category == ScanCategory::Script {
                distribution_warnings.push(DistributionWarning {
                    path: file.relative_path.clone(),
                    code: "script_included".to_owned(),
                    message:
                        "This pack contains a script; launchers must install scripts only with consent."
                            .to_owned(),
                });
            }
            continue;
        };

        match &matched.origin {
            FileOrigin::Modrinth { source, meta } => {
                push_provider_artifact(
                    file,
                    source.clone(),
                    Some(meta),
                    &mut artifacts,
                    &mut preview_files,
                    &mut used_ids,
                )?;
                if !meta.distribution_allowed {
                    distribution_warnings.push(DistributionWarning {
                        path: file.relative_path.clone(),
                        code: "provider_distribution_denied".to_owned(),
                        message: "Modrinth returned no download URL for this file.".to_owned(),
                    });
                }
            }
            FileOrigin::CurseForge {
                source,
                meta: Some(meta),
            } => {
                push_provider_artifact(
                    file,
                    source.clone(),
                    Some(meta),
                    &mut artifacts,
                    &mut preview_files,
                    &mut used_ids,
                )?;
                if !meta.distribution_allowed {
                    distribution_warnings.push(DistributionWarning {
                        path: file.relative_path.clone(),
                        code: "provider_distribution_denied".to_owned(),
                        message:
                            "CurseForge disables third-party distribution for this file; it stays a provider reference."
                                .to_owned(),
                    });
                }
            }
            FileOrigin::CurseForge { source, meta: None } => {
                let id = next_artifact_id(&file.relative_path, &mut used_ids)?;
                artifacts.push(Artifact {
                    id: id.clone(),
                    kind: file.category.artifact_kind(),
                    target: file.relative_path.clone(),
                    side: file.side,
                    required: true,
                    size: 0,
                    hashes: ArtifactHashes::default(),
                    source: source.clone(),
                    metadata: Some(ArtifactMetadata {
                        name: Some(file.file_name().to_owned()),
                        ..ArtifactMetadata::default()
                    }),
                });
                preview_files.push(PreviewFile {
                    path: file.relative_path.clone(),
                    repository_path: source.kind_tag().to_owned(),
                    kind: file.category.artifact_kind().as_str().to_owned(),
                    side: file.side,
                    size: 0,
                    sha256: None,
                    source: source.kind_tag().to_owned(),
                    scope: PreviewScope::Artifact,
                });
                unresolved.push(UnresolvedArtifact {
                    path: file.relative_path.clone(),
                    source: source.kind_tag().to_owned(),
                    detail:
                        "CurseForge ids were not validated; supply a CurseForge client to resolve size and hashes."
                            .to_owned(),
                });
                distribution_warnings.push(DistributionWarning {
                    path: file.relative_path.clone(),
                    code: "provider_unresolved".to_owned(),
                    message: "This CurseForge entry is not resolved yet, so the lock is a draft."
                        .to_owned(),
                });
            }
            FileOrigin::Embedded { repo_path } => {
                if embedded_total.saturating_add(file.size) > options.max_embedded_total_bytes {
                    return Err(PublishError::EmbeddedTooLarge {
                        path: file.relative_path.clone(),
                        size: embedded_total.saturating_add(file.size),
                        limit: options.max_embedded_total_bytes,
                    });
                }
                embedded_total = embedded_total.saturating_add(file.size);
                let source = ArtifactSource::Embedded {
                    path: repo_path.clone(),
                };
                push_local_artifact(
                    file,
                    source,
                    repo_path.clone(),
                    &mut artifacts,
                    &mut preview_files,
                    &mut used_ids,
                )?;
                payloads.push(Payload {
                    source_path: file.absolute_path.clone(),
                    repo_path: repo_path.clone(),
                    target: file.relative_path.clone(),
                    size: file.size,
                    sha256: file.sha256.clone(),
                    kind: PayloadKind::Embedded,
                });
                distribution_warnings.push(DistributionWarning {
                    path: file.relative_path.clone(),
                    code: "embedded_redistribution".to_owned(),
                    message:
                        "The bytes of this file are redistributed in the repository under your explicit consent."
                            .to_owned(),
                });
            }
            FileOrigin::Direct { url } => {
                let source = ArtifactSource::Direct { url: url.clone() };
                push_local_artifact(
                    file,
                    source,
                    url.clone(),
                    &mut artifacts,
                    &mut preview_files,
                    &mut used_ids,
                )?;
                distribution_warnings.push(DistributionWarning {
                    path: file.relative_path.clone(),
                    code: "direct_url".to_owned(),
                    message:
                        "This file is fetched from an external URL; availability is not guaranteed."
                            .to_owned(),
                });
            }
            FileOrigin::Unmatched { .. } => {
                // blocking matches were already collected by the matcher
                continue;
            }
        }
    }

    // Config and script files are overrides, not provider candidates. They are in
    // `scan.files` but not in the match report, so the loop above already routed
    // them. Anything the matcher excluded stays out of the lock.

    let stage = if unresolved.is_empty() {
        LockStage::Final
    } else {
        LockStage::Draft
    };

    let mut manifest = PackManifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        id: options.identity.id.clone(),
        name: options.identity.name.clone(),
        version: options.identity.version.clone(),
        summary: options.identity.summary.clone(),
        description: options.identity.description.clone(),
        authors: options.identity.authors.clone(),
        license: options.identity.license.clone(),
        links: options.identity.links.clone(),
        game: options.identity.game.clone(),
        loader: options.identity.loader.clone(),
        java: options.identity.java,
        distribution: Distribution {
            default_channel: options.identity.channel.clone(),
            allow_fork: options.identity.allow_fork,
        },
        requires: Vec::new(),
        dependencies: dependencies_for(&artifacts)?,
        overrides: OverrideLayout::default(),
        icon: options.icon_png.as_ref().map(|_| "icon.png".to_owned()),
        screenshots: Vec::new(),
    };
    manifest
        .dependencies
        .sort_by(|left, right| left.id.cmp(&right.id));

    let runtime = LockedRuntime {
        game: options.identity.game.clone(),
        loader: options.identity.loader.clone(),
        java: options.identity.java,
    };

    let blocking = !matches.unmatched.is_empty();
    let lock = if blocking {
        None
    } else {
        let release = ReleaseMetadata {
            version: options.identity.version.clone(),
            channel: options.identity.channel.clone(),
            git_tag: Some(format!("v{}", options.identity.version)),
            lock_digest: None,
            min_launcher_version: None,
        };
        let builder = LockBuilder::new(manifest.clone())
            .stage(stage)
            .runtime(runtime)
            .artifacts(artifacts.clone())
            .overrides(overrides.clone())
            .release(release);
        let mut built = builder.build()?;
        pack_lock::stamp_lock_release(&mut built, options.identity.channel.clone())?;
        pack_core::validation::validate_lock(&built)?;
        Some(built)
    };

    let lock_digest = lock
        .as_ref()
        .and_then(|lock| lock.release.as_ref())
        .and_then(|release| release.lock_digest.clone());
    let size = lock.as_ref().map_or_else(
        || preview_files.iter().map(|file| file.size).sum(),
        PackLock::total_bytes,
    );
    let ready = lock.is_some() && stage == LockStage::Final && matches.unmatched.is_empty();
    let plan_stage = lock.as_ref().map(|lock| lock.stage);

    preview_files.sort_by(|left, right| left.path.cmp(&right.path));
    distribution_warnings.sort_by(|left, right| {
        left.path
            .cmp(&right.path)
            .then_with(|| left.code.cmp(&right.code))
    });

    Ok(PublishPlan {
        manifest,
        lock,
        stage: plan_stage,
        preview: PublishPreview {
            files: preview_files,
            unmatched: matches.unmatched.clone(),
            unresolved,
            distribution_warnings,
            lock_digest,
            size,
            ready,
            stage: plan_stage,
        },
        payloads,
        icon_png: options.icon_png.clone(),
    })
}

fn push_provider_artifact(
    file: &ScannedFile,
    source: ArtifactSource,
    meta: Option<&ProviderFileMeta>,
    artifacts: &mut Vec<Artifact>,
    preview: &mut Vec<PreviewFile>,
    used_ids: &mut BTreeSet<String>,
) -> PublishResult<()> {
    let Some(meta) = meta else {
        return Err(PublishError::Unmatched {
            path: file.relative_path.clone(),
        });
    };
    if meta.size != file.size {
        return Err(PublishError::ProviderMismatch {
            path: file.relative_path.clone(),
            detail: format!(
                "provider size {} does not match local size {}",
                meta.size, file.size
            ),
        });
    }
    if let Some(sha1) = meta.hashes.sha1.as_deref()
        && !launcher_utils::constant_time_eq_hex(sha1, &file.sha1)
    {
        return Err(PublishError::ProviderMismatch {
            path: file.relative_path.clone(),
            detail: "provider SHA-1 does not match the local file".to_owned(),
        });
    }

    let id = next_artifact_id(&file.relative_path, used_ids)?;
    let source_tag = source.kind_tag().to_owned();
    let hashes = ArtifactHashes {
        // the local bytes are authoritative for identity, the provider hashes
        // stay next to them for compatibility checks
        sha256: Some(file.sha256.clone()),
        sha1: Some(file.sha1.clone()),
        sha512: meta.hashes.sha512.clone(),
    };
    let metadata = ArtifactMetadata {
        name: Some(
            meta.display_name
                .clone()
                .or_else(|| non_empty(&meta.filename))
                .unwrap_or_else(|| file.file_name().to_owned()),
        ),
        author: None,
        license: None,
        project_url: meta.project_url.clone(),
        provider_version: meta.provider_version.clone(),
    };
    artifacts.push(Artifact {
        id: id.clone(),
        kind: file.category.artifact_kind(),
        target: file.relative_path.clone(),
        side: meta.side.unwrap_or(file.side),
        required: true,
        size: file.size,
        hashes,
        source,
        metadata: Some(metadata),
    });
    preview.push(PreviewFile {
        path: file.relative_path.clone(),
        repository_path: source_tag.clone(),
        kind: file.category.artifact_kind().as_str().to_owned(),
        side: meta.side.unwrap_or(file.side),
        size: file.size,
        sha256: Some(file.sha256.clone()),
        source: source_tag,
        scope: PreviewScope::Artifact,
    });
    Ok(())
}

fn push_local_artifact(
    file: &ScannedFile,
    source: ArtifactSource,
    repository_path: String,
    artifacts: &mut Vec<Artifact>,
    preview: &mut Vec<PreviewFile>,
    used_ids: &mut BTreeSet<String>,
) -> PublishResult<()> {
    let id = next_artifact_id(&file.relative_path, used_ids)?;
    let source_tag = source.kind_tag().to_owned();
    artifacts.push(Artifact {
        id,
        kind: file.category.artifact_kind(),
        target: file.relative_path.clone(),
        side: file.side,
        required: true,
        size: file.size,
        hashes: ArtifactHashes {
            sha256: Some(file.sha256.clone()),
            sha1: Some(file.sha1.clone()),
            sha512: None,
        },
        source,
        metadata: Some(ArtifactMetadata {
            name: Some(file.file_name().to_owned()),
            ..ArtifactMetadata::default()
        }),
    });
    preview.push(PreviewFile {
        path: file.relative_path.clone(),
        repository_path,
        kind: file.category.artifact_kind().as_str().to_owned(),
        side: file.side,
        size: file.size,
        sha256: Some(file.sha256.clone()),
        source: source_tag,
        scope: PreviewScope::Artifact,
    });
    Ok(())
}

fn push_override(
    file: &ScannedFile,
    overrides: &mut OverrideSet,
    payloads: &mut Vec<Payload>,
    preview: &mut Vec<PreviewFile>,
) -> PublishResult<()> {
    let scope = override_scope(file.side);
    let entry = OverrideEntry {
        path: file.relative_path.clone(),
        size: file.size,
        hashes: ArtifactHashes::from_sha256(file.sha256.clone()),
    };
    let repo_path = format!(
        "overrides/{}/{}",
        preview_scope_token(scope),
        file.relative_path
    );
    match scope {
        PreviewScope::CommonOverride => overrides.common.push(entry),
        PreviewScope::ClientOverride => overrides.client.push(entry),
        PreviewScope::ServerOverride => overrides.server.push(entry),
        PreviewScope::Artifact => {
            return Err(PublishError::Config {
                detail: "an override cannot live in the artifact layer".to_owned(),
            });
        }
    }
    payloads.push(Payload {
        source_path: file.absolute_path.clone(),
        repo_path: repo_path.clone(),
        target: file.relative_path.clone(),
        size: file.size,
        sha256: file.sha256.clone(),
        kind: PayloadKind::Override,
    });
    preview.push(PreviewFile {
        path: file.relative_path.clone(),
        repository_path: repo_path,
        kind: "override".to_owned(),
        side: file.side,
        size: file.size,
        sha256: Some(file.sha256.clone()),
        source: "repository".to_owned(),
        scope,
    });
    Ok(())
}

fn override_scope(side: Side) -> PreviewScope {
    let client = side.applies_to(pack_core::Environment::Client);
    let server = side.applies_to(pack_core::Environment::Server);
    match (client, server) {
        (true, true) => PreviewScope::CommonOverride,
        (true, false) => PreviewScope::ClientOverride,
        (false, true) => PreviewScope::ServerOverride,
        (false, false) => PreviewScope::CommonOverride,
    }
}

fn preview_scope_token(scope: PreviewScope) -> &'static str {
    match scope {
        PreviewScope::CommonOverride | PreviewScope::Artifact => "common",
        PreviewScope::ClientOverride => "client",
        PreviewScope::ServerOverride => "server",
    }
}

fn dependencies_for(artifacts: &[Artifact]) -> PublishResult<Vec<Dependency>> {
    let mut dependencies = Vec::new();
    for artifact in artifacts {
        let kind = dependency_kind(artifact.kind);
        let origin = dependency_origin(&artifact.source);
        let version = artifact
            .metadata
            .as_ref()
            .and_then(|meta| meta.provider_version.as_deref())
            .and_then(|value| VersionConstraint::parse(value).ok());
        let id = pack_core::DependencyId::new(artifact.id.as_str()).map_err(|error| {
            PublishError::Config {
                detail: format!(
                    "artifact id `{}` is not a dependency id: {error}",
                    artifact.id
                ),
            }
        })?;
        dependencies.push(Dependency {
            id,
            kind,
            origin,
            version,
            target: artifact.target.clone(),
            side: artifact.side,
            relation: if artifact.required {
                DependencyRelation::Required
            } else {
                DependencyRelation::Optional
            },
            size: None,
            hashes: pack_core::ArtifactHashes::default(),
        });
    }
    Ok(dependencies)
}

fn dependency_kind(kind: ArtifactKind) -> DependencyKind {
    match kind {
        ArtifactKind::Mod => DependencyKind::Mod,
        ArtifactKind::File | ArtifactKind::Asset => DependencyKind::File,
        ArtifactKind::ResourcePack => DependencyKind::ResourcePack,
        ArtifactKind::ShaderPack => DependencyKind::ShaderPack,
        ArtifactKind::Datapack => DependencyKind::Datapack,
        ArtifactKind::Config => DependencyKind::Config,
        ArtifactKind::Script | ArtifactKind::Other => DependencyKind::Other,
    }
}

fn dependency_origin(source: &ArtifactSource) -> DependencyOrigin {
    match source {
        ArtifactSource::Modrinth { project_id, .. } => DependencyOrigin::Provider {
            provider: DependencyProvider::Modrinth,
            project_id: project_id.clone(),
        },
        ArtifactSource::CurseForge { project_id, .. } => DependencyOrigin::Provider {
            provider: DependencyProvider::CurseForge,
            project_id: project_id.to_string(),
        },
        ArtifactSource::Direct { url } => DependencyOrigin::Direct { url: url.clone() },
        ArtifactSource::Git {
            repository,
            commit,
            path,
        } => DependencyOrigin::Git {
            repository: repository.clone(),
            commit: Some(commit.clone()),
            path: path.clone(),
        },
        ArtifactSource::ArtifactStore { store, object } => DependencyOrigin::ArtifactStore {
            store: store.clone(),
            object: object.clone(),
        },
        ArtifactSource::Embedded { path } => DependencyOrigin::Embedded { path: path.clone() },
    }
}

fn next_artifact_id(path: &str, used: &mut BTreeSet<String>) -> PublishResult<ArtifactId> {
    let base = slug_from_path(path);
    let mut candidate = base.clone();
    let mut suffix = 2u32;
    while !used.insert(candidate.clone()) {
        let suffix_text = format!("-{suffix}");
        let keep = 64usize.saturating_sub(suffix_text.len());
        let truncated: String = base.chars().take(keep).collect();
        candidate = format!("{}{suffix_text}", truncated.trim_end_matches('-'));
        suffix = suffix.saturating_add(1);
    }
    ArtifactId::new(candidate.clone()).map_err(|error| PublishError::Config {
        detail: format!("cannot derive an artifact id from `{path}`: {error}"),
    })
}

fn slug_from_path(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    let mut slug = String::new();
    let mut last_separator = false;
    for character in stem.chars() {
        let lowered = character.to_ascii_lowercase();
        if lowered.is_ascii_alphanumeric() {
            slug.push(lowered);
            last_separator = false;
        } else if !last_separator && !slug.is_empty() {
            slug.push('-');
            last_separator = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        "file".to_owned()
    } else {
        slug.chars().take(64).collect()
    }
}

fn non_empty(value: &str) -> Option<String> {
    (!value.trim().is_empty()).then(|| value.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::matching::{MatchReport, MatchedFile, UnmatchedFile, UnmatchedReason};
    use crate::scan::{ScanCategory, ScanReport, ScannedFile};
    use std::path::PathBuf;

    fn scanned(path: &str, category: ScanCategory, side: Side) -> ScannedFile {
        ScannedFile {
            relative_path: path.to_owned(),
            absolute_path: PathBuf::from(path),
            category,
            side,
            size: 10,
            sha256: "a".repeat(64),
            sha1: "b".repeat(40),
        }
    }

    fn identity() -> PublishIdentity {
        PublishIdentity::new(
            "com.example.pack".parse().expect("id"),
            "Example",
            Version::new(1, 2, 3),
            GameRef::minecraft("1.21.1"),
        )
    }

    fn matched(file: ScannedFile, origin: FileOrigin) -> MatchedFile {
        MatchedFile { file, origin }
    }

    #[test]
    fn local_file_becomes_a_final_artifact_with_sha256() {
        let file = scanned("mods/example.jar", ScanCategory::Mod, Side::Both);
        let scan = ScanReport {
            files: vec![file.clone()],
            total_bytes: 10,
            ..ScanReport::default()
        };
        let matches = MatchReport {
            files: vec![matched(
                file,
                FileOrigin::Direct {
                    url: "https://example.org/example.jar".into(),
                },
            )],
            ..MatchReport::default()
        };
        let plan = build_plan(&scan, &matches, &PlanOptions::new(identity())).expect("plan");
        assert!(plan.preview.ready);
        let lock = plan.ensure_ready().expect("ready");
        assert_eq!(lock.stage, LockStage::Final);
        assert_eq!(
            lock.artifacts[0].hashes.sha256.as_deref(),
            Some("a".repeat(64).as_str())
        );
        assert_eq!(
            plan.preview.lock_digest,
            lock.release.as_ref().and_then(|r| r.lock_digest.clone())
        );
        assert_eq!(plan.preview.size, 10);
    }

    #[test]
    fn unmatched_blocks_the_lock() {
        let file = scanned("mods/unknown.jar", ScanCategory::Mod, Side::Both);
        let scan = ScanReport {
            files: vec![file.clone()],
            total_bytes: 10,
            ..ScanReport::default()
        };
        let matches = MatchReport {
            files: vec![matched(
                file.clone(),
                FileOrigin::Unmatched {
                    reason: UnmatchedReason::NoDecision,
                },
            )],
            unmatched: vec![UnmatchedFile {
                path: file.relative_path.clone(),
                size: 10,
                sha256: file.sha256.clone(),
                reason: UnmatchedReason::NoDecision,
                message: "needs a decision".into(),
            }],
            ..MatchReport::default()
        };
        let plan = build_plan(&scan, &matches, &PlanOptions::new(identity())).expect("plan");
        assert!(plan.lock.is_none());
        assert!(!plan.preview.ready);
        assert_eq!(
            plan.ensure_ready().expect_err("not ready").code(),
            "not_ready"
        );
    }

    #[test]
    fn config_files_become_side_specific_overrides() {
        let server = scanned(
            "defaultconfigs/server.toml",
            ScanCategory::Config,
            Side::Server,
        );
        let client = scanned("config/client.json", ScanCategory::Config, Side::Client);
        let scan = ScanReport {
            files: vec![client.clone(), server.clone()],
            total_bytes: 20,
            ..ScanReport::default()
        };
        let matches = MatchReport::default();
        let plan = build_plan(&scan, &matches, &PlanOptions::new(identity())).expect("plan");
        let lock = plan.ensure_ready().expect("ready");
        assert_eq!(lock.overrides.client.len(), 1);
        assert_eq!(lock.overrides.server.len(), 1);
        assert_eq!(plan.preview.files[0].scope, PreviewScope::ClientOverride);
        assert!(
            plan.payloads
                .iter()
                .any(|payload| payload.repo_path == "overrides/server/defaultconfigs/server.toml")
        );
    }

    #[test]
    fn unresolved_curseforge_entry_produces_a_draft() {
        let file = scanned("mods/cf.jar", ScanCategory::Mod, Side::Both);
        let scan = ScanReport {
            files: vec![file.clone()],
            total_bytes: 10,
            ..ScanReport::default()
        };
        let matches = MatchReport {
            files: vec![matched(
                file,
                FileOrigin::CurseForge {
                    source: ArtifactSource::CurseForge {
                        project_id: 1,
                        file_id: 2,
                    },
                    meta: None,
                },
            )],
            ..MatchReport::default()
        };
        let plan = build_plan(&scan, &matches, &PlanOptions::new(identity())).expect("plan");
        assert_eq!(plan.stage, Some(LockStage::Draft));
        assert_eq!(plan.preview.unresolved.len(), 1);
        assert!(!plan.preview.ready);
        assert!(plan.lock.is_some());
    }

    #[test]
    fn identity_can_be_derived_from_an_instance() {
        use launcher_core::{
            GameSpec, InstanceManifest, LoaderId, LoaderSpec, MemorySpec, RuntimeSpec,
        };
        let instance = InstanceManifest::new(
            "demo".parse().expect("instance id"),
            "Demo".to_owned(),
            GameSpec::release("1.21.1"),
            LoaderSpec::with_version(LoaderId::Fabric, "0.16.9"),
            RuntimeSpec::managed(21),
            MemorySpec::default(),
        );
        let identity = PublishIdentity::from_instance(
            &instance,
            "com.example.pack".parse().expect("id"),
            Version::new(1, 0, 0),
        )
        .expect("identity");
        assert_eq!(identity.game.version, "1.21.1");
        assert_eq!(
            identity
                .loader
                .as_ref()
                .map(|loader| loader.version.as_str()),
            Some("0.16.9")
        );
        assert_eq!(identity.java.map(|java| java.major), Some(21));

        let mut floating = instance;
        floating.loader.version = None;
        let error = PublishIdentity::from_instance(
            &floating,
            "com.example.pack".parse().expect("id"),
            Version::new(1, 0, 0),
        )
        .expect_err("floating loader");
        assert_eq!(error.code(), "config");
    }

    #[test]
    fn manifest_dependencies_match_lock_artifacts() {
        let file = scanned("mods/example.jar", ScanCategory::Mod, Side::Both);
        let scan = ScanReport {
            files: vec![file.clone()],
            total_bytes: 10,
            ..ScanReport::default()
        };
        let matches = MatchReport {
            files: vec![matched(
                file,
                FileOrigin::Direct {
                    url: "https://example.org/example.jar".into(),
                },
            )],
            ..MatchReport::default()
        };
        let plan = build_plan(&scan, &matches, &PlanOptions::new(identity())).expect("plan");
        assert_eq!(plan.manifest.dependencies.len(), 1);
        assert_eq!(plan.manifest.dependencies[0].id.as_str(), "example");
        pack_core::validation::validate_pair(&plan.manifest, plan.lock.as_ref().expect("lock"))
            .expect("pair");
    }
}
