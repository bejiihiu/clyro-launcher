//! The resolution engine.
//!
//! # Algorithm
//!
//! Resolution is a monotone forward propagation over `(provider, project)` nodes:
//!
//! 1. Root dependencies seed the graph with a constraint record each.
//! 2. A node is resolved by asking its provider for candidate versions, filtering
//!    them against the runtime, channel policy and every accumulated constraint,
//!    then picking one by the documented order.
//! 3. The selected version contributes edges to the projects it depends on. Each
//!    edge is keyed by the parent and its version, so re-selecting the parent can
//!    remove exactly the constraints it previously added.
//! 4. The loop repeats until no node changes, bounded so a pathological provider
//!    cannot hang the launcher.
//!
//! This is not a complete SAT solver: a pack where a parent must be downgraded for
//! a child to fit is reported as a conflict rather than searched. That is a
//! deliberate v1 trade-off, and the report names the node and the constraints so a
//! pin or a different parent version is an obvious fix.
//!
//! # Determinism
//!
//! Every map is ordered, candidates are sorted by [`compare_candidates`] and the
//! work queue is a `BTreeSet`. Provider response order never reaches the output.
//!
//! # Conflicts and cycles
//!
//! Independent branches keep resolving after a conflict, so the caller gets one
//! report with every problem. Dependency cycles are installable, so they become
//! warnings with the cycle path instead of errors.
//!
//! # Pins
//!
//! A pin beats version constraints and the channel floor: the pinned version and
//! file are used even when another requester disagrees, with a warning. Runtime
//! (game, loader, Java), side and distribution policy stay hard gates; a stale pin
//! must never install the wrong file.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use launcher_utils::paths::{sanitize_file_name, validate_relative_path};
use pack_core::{
    ArtifactId, ArtifactKind, ArtifactSource, ContentProvider as CatalogProvider, DependencyId,
    DependencyOrigin, DependencyRelation, Side,
};
use semver::Version;

use crate::constraint::{
    RuntimeTarget, compare_candidates, default_target, extension_matches, merge_sides,
    sanitize_artifact_id,
};
use crate::error::{Conflict, ConflictKind, ConflictReport, ResolutionError};
use crate::graph::{
    ConstraintRecord, Node, NodeKey, NodeMeta, NodeOrigin, Selection, edge_map, find_cycles,
};
use crate::output::{Provenance, ResolutionWarning, ResolvedArtifact, ResolvedPack};
use crate::provider::{
    ContentProvider, PROVIDER_ARTIFACT_STORE, PROVIDER_CURSEFORGE, PROVIDER_DIRECT_HTTP,
    PROVIDER_EMBEDDED, PROVIDER_GIT, PROVIDER_MODRINTH, ProvidedArtifact, ProviderFile,
    ProviderFileRef, ProviderId, VersionQuery, VersionSummary,
};
use crate::request::{OptionalPolicy, ResolveRequest, inherited_side};

/// Hard cap on graph size. Real packs are in the hundreds; this catches a provider
/// that keeps returning fresh project ids forever.
const MAX_NODES: usize = 20_000;
/// Hard cap on fixed-point passes.
const MAX_PASSES: usize = 50_000;

/// Resolves one request against a provider registry.
#[derive(Debug)]
pub struct Resolver<'a> {
    registry: &'a crate::provider::ProviderRegistry,
    request: &'a ResolveRequest,
}

impl<'a> Resolver<'a> {
    /// Builds a resolver. Call [`Resolver::resolve`] to run it.
    pub fn new(
        registry: &'a crate::provider::ProviderRegistry,
        request: &'a ResolveRequest,
    ) -> Self {
        Self { registry, request }
    }

    /// Runs resolution.
    pub async fn resolve(&self) -> Result<ResolvedPack, ResolutionError> {
        self.request.validate()?;
        let target = self.request.runtime_target();
        let mut state = State::default();

        if let (Some(available), Some(requirement)) = (self.request.available_java, target.java)
            && !requirement.is_satisfied_by(available)
        {
            let required = requirement.floor();
            state.conflicts.push(Conflict::new(
                None,
                ConflictKind::JavaIncompatible {
                    required,
                    available,
                },
                format!(
                    "the pack needs Java {required} or newer but only Java {available} is available"
                ),
            ));
        }

        if self.request.mode.is_lock() {
            for (id, value) in self.request.floating_dependencies() {
                state.conflicts.push(Conflict::new(
                    Some(id.to_string()),
                    ConflictKind::FloatingVersion {
                        value: value.clone(),
                    },
                    format!(
                        "a lock cannot contain the floating version `{value}`; pin an exact version"
                    ),
                ));
            }
        }

        for dependency in &self.request.manifest.dependencies {
            if dependency.is_incompatible() {
                match self.node_key_for_origin(&dependency.origin) {
                    Ok((key, _origin)) => state.incompatible.push(IncompatibleDecl {
                        target: key,
                        requester: format!("root:incompatible:{}", dependency.id),
                        declared_by: format!("manifest dependency `{}`", dependency.id),
                    }),
                    Err(conflict) => state.conflicts.push(*conflict),
                }
                continue;
            }

            if dependency.relation == DependencyRelation::Optional
                && self.request.optional == OptionalPolicy::Exclude
            {
                state.warnings.push(ResolutionWarning::OptionalSkipped {
                    node: dependency.id.to_string(),
                    reason: "optional dependencies are excluded by policy".to_owned(),
                });
                continue;
            }

            let (key, origin) = match self.node_key_for_origin(&dependency.origin) {
                Ok(found) => found,
                Err(conflict) => {
                    state.conflicts.push(*conflict);
                    continue;
                }
            };
            let meta = NodeMeta {
                display_id: dependency.id.to_string(),
                root_id: Some(dependency.id.clone()),
                kind: dependency.kind.as_artifact_kind(),
                target: dependency.target.clone(),
                side: dependency.side,
                required: dependency.is_required(),
                origin,
                provided: ProvidedArtifact::from_parts(dependency.size, dependency.hashes.clone()),
            };
            let record = ConstraintRecord {
                requester: format!("root:{}", dependency.id),
                relation: dependency.relation,
                constraint: dependency.version.clone(),
                version_id: None,
            };
            state.roots.insert(key.clone());
            state.add_constraint(key, meta, record);
        }

        let mut queue: BTreeSet<NodeKey> = state.nodes.keys().cloned().collect();
        let mut passes = 0usize;
        while let Some(key) = queue.pop_first() {
            if !state.nodes.contains_key(&key) {
                continue;
            }
            passes += 1;
            if passes > MAX_PASSES {
                return Err(ResolutionError::Unstable {
                    detail: format!("more than {MAX_PASSES} resolution passes"),
                });
            }
            if state.nodes.len() > MAX_NODES {
                return Err(ResolutionError::Unstable {
                    detail: format!("more than {MAX_NODES} dependency nodes"),
                });
            }

            let Some(snapshot) = state.snapshot(&key) else {
                continue;
            };
            let old = state.nodes.get(&key).and_then(|node| node.selected.clone());
            let outcome = self.resolve_node(&snapshot, &target).await?;
            state.apply_outcome(key, old, outcome, &mut queue);
        }

        state.finish(self.request, target)
    }

    /// Map a manifest origin to its graph key and resolution mode.
    fn node_key_for_origin(
        &self,
        origin: &DependencyOrigin,
    ) -> Result<(NodeKey, NodeOrigin), Box<Conflict>> {
        match origin {
            DependencyOrigin::Provider {
                provider,
                project_id,
            } => {
                let provider = match provider {
                    CatalogProvider::Modrinth => ProviderId::internal(PROVIDER_MODRINTH),
                    CatalogProvider::CurseForge => ProviderId::internal(PROVIDER_CURSEFORGE),
                };
                Ok((
                    NodeKey::new(provider, project_id.clone()),
                    NodeOrigin::Project,
                ))
            }
            DependencyOrigin::Direct { url } => Ok((
                NodeKey::new(ProviderId::internal(PROVIDER_DIRECT_HTTP), url.clone()),
                NodeOrigin::Source(ArtifactSource::Direct { url: url.clone() }),
            )),
            DependencyOrigin::Git {
                repository,
                commit,
                path,
            } => {
                let Some(commit) = commit else {
                    return Err(Box::new(Conflict::new(
                        None,
                        ConflictKind::FloatingVersion {
                            value: format!("{repository}:{path}"),
                        },
                        "git dependencies must name a full commit before resolution",
                    )));
                };
                let key = format!("{repository}#{commit}:{path}");
                Ok((
                    NodeKey::new(ProviderId::internal(PROVIDER_GIT), key),
                    NodeOrigin::Source(ArtifactSource::Git {
                        repository: repository.clone(),
                        commit: commit.clone(),
                        path: path.clone(),
                    }),
                ))
            }
            DependencyOrigin::ArtifactStore { store, object } => Ok((
                NodeKey::new(
                    ProviderId::internal(PROVIDER_ARTIFACT_STORE),
                    format!("{store}/{object}"),
                ),
                NodeOrigin::Source(ArtifactSource::ArtifactStore {
                    store: store.clone(),
                    object: object.clone(),
                }),
            )),
            DependencyOrigin::Embedded { path } => Ok((
                NodeKey::new(ProviderId::internal(PROVIDER_EMBEDDED), path.clone()),
                NodeOrigin::Source(ArtifactSource::Embedded { path: path.clone() }),
            )),
            DependencyOrigin::Repository { path } => Err(Box::new(Conflict::new(
                None,
                ConflictKind::UnsupportedOrigin {
                    origin: "repository".to_owned(),
                },
                format!(
                    "repository file `{path}` has no lock source; import it as embedded or artifact-store content first"
                ),
            ))),
        }
    }

    /// Resolve one node into a selection plus the edges it contributes.
    async fn resolve_node(
        &self,
        node: &NodeSnapshot,
        target: &RuntimeTarget,
    ) -> Result<NodeOutcome, ResolutionError> {
        let provider = self
            .registry
            .get(node.key.provider.as_str())
            .ok_or_else(|| ResolutionError::MissingProvider {
                provider: node.key.provider.to_string(),
            })?;

        let candidates = match &node.meta.origin {
            NodeOrigin::Project => {
                let filtered = provider
                    .versions(&VersionQuery {
                        project_id: node.key.project.clone(),
                        game_version: Some(target.game.version.clone()),
                        loader: target.loader.as_ref().map(|loader| loader.loader_type),
                    })
                    .await?;
                let versions = if filtered.is_empty() {
                    provider
                        .versions(&VersionQuery {
                            project_id: node.key.project.clone(),
                            game_version: None,
                            loader: None,
                        })
                        .await?
                } else {
                    filtered
                };
                versions
                    .into_iter()
                    .map(|summary| Candidate {
                        summary,
                        files: None,
                        direct: None,
                    })
                    .collect()
            }
            NodeOrigin::Source(source) => {
                let file = provider
                    .resolve_file_with(source, node.meta.provided.as_ref())
                    .await?;
                let summary = VersionSummary {
                    provider: node.key.provider.clone(),
                    project_id: node.key.project.clone(),
                    version_id: file.version.version_id.clone(),
                    version_number: file.version.version_number.clone(),
                    channel: file.version.channel.clone(),
                    game_versions: file.version.game_versions.clone(),
                    loaders: file.version.loaders.clone(),
                    dependencies: Vec::new(),
                    files: vec![file.file_ref()],
                };
                vec![Candidate {
                    summary,
                    files: Some(vec![file.file_ref()]),
                    direct: Some(file),
                }]
            }
        };

        let pin = self.request.pins.find_for(
            node.meta.root_id.as_ref().map(DependencyId::as_str),
            &node.key.project,
        );

        let mut outcome = NodeOutcome::default();

        let (chosen, chosen_warnings) = if let Some(pin) = pin {
            match self.choose_pinned(node, target, pin, candidates, &mut outcome.conflicts) {
                Some(found) => found,
                None => return Ok(outcome),
            }
        } else {
            match self.choose_best(node, target, candidates, &mut outcome.conflicts) {
                Some(found) => found,
                None => return Ok(outcome),
            }
        };
        outcome.warnings.extend(chosen_warnings);

        let Some(file_ref) = self
            .choose_file(node, provider.as_ref(), &chosen, pin, &mut outcome)
            .await?
        else {
            return Ok(outcome);
        };

        let source = match self.source_for(node, &chosen, &file_ref, &mut outcome.conflicts) {
            Some(source) => source,
            None => return Ok(outcome),
        };

        let provider_file = match &chosen.direct {
            Some(file) => file.clone(),
            None => {
                provider
                    .resolve_file_with(&source, node.meta.provided.as_ref())
                    .await?
            }
        };

        if !self.accept_provider_file(node, target, &file_ref, pin, &provider_file, &mut outcome) {
            return Ok(outcome);
        }

        let target_path = if node.meta.target.is_empty() {
            let filename = sanitize_file_name(&provider_file.filename);
            default_target(node.meta.kind, &filename)
        } else {
            node.meta.target.clone()
        };
        if let Err(error) = validate_relative_path(Path::new(&target_path)) {
            outcome.conflicts.push(Conflict::new(
                Some(node.key.label()),
                ConflictKind::InvalidTarget {
                    target: target_path.clone(),
                    reason: error.to_string(),
                },
                format!("`{target_path}` is not a safe instance-relative path"),
            ));
            return Ok(outcome);
        }

        let requester = format!("edge:{}@{}", node.key.label(), chosen.summary.version_id);
        let mut children = Vec::new();
        for dependency in &chosen.summary.dependencies {
            let Some(project_id) = &dependency.project_id else {
                outcome.warnings.push(ResolutionWarning::OptionalSkipped {
                    node: node.key.label(),
                    reason: format!(
                        "dependency `{}` has a version id but no project id",
                        dependency.version_id.as_deref().unwrap_or("unknown")
                    ),
                });
                continue;
            };
            let child_key = NodeKey::new(node.key.provider.clone(), project_id.clone());
            match dependency.kind.as_relation() {
                None => continue,
                Some(DependencyRelation::Incompatible) => {
                    outcome.incompatible.push(IncompatibleDecl {
                        target: child_key,
                        requester: requester.clone(),
                        declared_by: format!("`{}`", node.meta.display_id),
                    });
                }
                Some(relation) => {
                    if relation == DependencyRelation::Optional
                        && self.request.optional == OptionalPolicy::Exclude
                    {
                        outcome.warnings.push(ResolutionWarning::OptionalSkipped {
                            node: child_key.label(),
                            reason: "optional dependency excluded by policy".to_owned(),
                        });
                        continue;
                    }
                    let display_id = sanitize_artifact_id(
                        dependency
                            .name
                            .as_deref()
                            .filter(|name| !name.is_empty())
                            .unwrap_or(project_id),
                    );
                    children.push(ChildEdge {
                        key: child_key,
                        meta: NodeMeta {
                            display_id,
                            root_id: None,
                            kind: ArtifactKind::Mod,
                            target: String::new(),
                            side: inherited_side(node.meta.side),
                            required: relation == DependencyRelation::Required,
                            origin: NodeOrigin::Project,
                            provided: None,
                        },
                        record: ConstraintRecord {
                            requester: requester.clone(),
                            relation,
                            constraint: None,
                            version_id: dependency.version_id.clone(),
                        },
                    });
                }
            }
        }

        outcome.selection = Some(Selection {
            version: chosen.summary,
            file: provider_file,
            source,
            target: target_path,
            requester,
            outgoing: children.iter().map(|child| child.key.clone()).collect(),
        });
        outcome.children = children;
        Ok(outcome)
    }

    fn choose_pinned(
        &self,
        node: &NodeSnapshot,
        target: &RuntimeTarget,
        pin: &crate::request::VersionPin,
        candidates: Vec<Candidate>,
        conflicts: &mut Vec<Conflict>,
    ) -> Option<(Candidate, Vec<ResolutionWarning>)> {
        let mut pinned: Vec<Candidate> = candidates
            .into_iter()
            .filter(|candidate| pin_matches(&candidate.summary, pin))
            .collect();
        if pinned.is_empty() {
            conflicts.push(Conflict::new(
                Some(node.key.label()),
                ConflictKind::PinNotFound {
                    pin: pin.describe(),
                },
                format!(
                    "no published version matches the pin for `{}`; clear the pin or choose another version",
                    node.meta.display_id
                ),
            ));
            return None;
        }
        pinned.sort_by(|left, right| compare_candidates(&left.summary, &right.summary));
        let chosen = pinned.into_iter().next()?;
        if let Some(reason) = runtime_rejection_summary(target, &chosen.summary) {
            conflicts.push(Conflict::new(
                Some(node.key.label()),
                ConflictKind::RuntimeMismatch {
                    expected: target.describe(),
                    candidate: reason.clone(),
                },
                format!(
                    "the pinned version `{}` {reason}; a pin cannot override the pack runtime",
                    chosen.summary.version_number
                ),
            ));
            return None;
        }

        let mut warnings = Vec::new();
        if !self.request.channel.allows(&chosen.summary.channel) {
            warnings.push(ResolutionWarning::PinnedChannelOverride {
                node: node.key.label(),
                pinned: chosen.summary.version_number.clone(),
                channel: chosen.summary.channel.to_string(),
            });
        }
        for record in &node.constraints {
            if candidate_satisfaction(&chosen.summary, record) == Satisfaction::No {
                warnings.push(ResolutionWarning::PinnedVersionOverride {
                    node: node.key.label(),
                    pinned: chosen.summary.version_number.clone(),
                    constraint: record.describe(),
                });
            }
        }
        Some((chosen, warnings))
    }

    fn choose_best(
        &self,
        node: &NodeSnapshot,
        target: &RuntimeTarget,
        candidates: Vec<Candidate>,
        conflicts: &mut Vec<Conflict>,
    ) -> Option<(Candidate, Vec<ResolutionWarning>)> {
        let mut viable = Vec::new();
        let mut rejected = Vec::new();

        for candidate in candidates {
            let mut unverified = Vec::new();
            if let Some(false) = target.game_matches(&candidate.summary.game_versions) {
                rejected.push(Rejected {
                    summary: candidate.summary.clone(),
                    detail: format!(
                        "targets game versions {:?}, not {}",
                        candidate.summary.game_versions, target.game.version
                    ),
                    runtime: true,
                });
                continue;
            }
            if candidate.summary.game_versions.is_empty() {
                unverified.push(ResolutionWarning::UnverifiedGameVersion {
                    node: node.key.label(),
                });
            }

            if let Some(false) = target.loader_matches(&candidate.summary.loaders) {
                rejected.push(Rejected {
                    summary: candidate.summary.clone(),
                    detail: format!(
                        "supports loaders {:?}, not the pack loader",
                        candidate.summary.loaders
                    ),
                    runtime: true,
                });
                continue;
            }
            if candidate.summary.loaders.is_empty() {
                unverified.push(ResolutionWarning::UnverifiedLoader {
                    node: node.key.label(),
                });
            }

            if !self.request.channel.allows(&candidate.summary.channel) {
                rejected.push(Rejected {
                    summary: candidate.summary.clone(),
                    detail: format!(
                        "is a {} build and the policy requires at least {}",
                        candidate.summary.channel,
                        self.request.channel.minimum()
                    ),
                    runtime: false,
                });
                continue;
            }

            let mut constraint_failure = None;
            for record in &node.constraints {
                match candidate_satisfaction(&candidate.summary, record) {
                    Satisfaction::Yes => {}
                    Satisfaction::No => {
                        constraint_failure = Some(record.describe());
                    }
                    Satisfaction::Unknown => {
                        unverified.push(ResolutionWarning::UnverifiedProviderRange {
                            node: node.key.label(),
                            constraint: record
                                .constraint
                                .as_ref()
                                .map(|constraint| constraint.as_str().to_owned())
                                .unwrap_or_default(),
                        });
                    }
                }
            }
            if let Some(detail) = constraint_failure {
                rejected.push(Rejected {
                    summary: candidate.summary.clone(),
                    detail,
                    runtime: false,
                });
                continue;
            }

            viable.push((candidate, unverified));
        }

        if viable.is_empty() {
            conflicts.extend(no_candidate_conflicts(node, target, &rejected));
            return None;
        }

        viable.sort_by(|left, right| compare_candidates(&left.0.summary, &right.0.summary));
        let (chosen, mut warnings) = viable.into_iter().next()?;
        warnings.retain(|warning| warning.node().is_some());
        Some((chosen, warnings))
    }

    async fn choose_file(
        &self,
        node: &NodeSnapshot,
        provider: &dyn ContentProvider,
        chosen: &Candidate,
        pin: Option<&crate::request::VersionPin>,
        outcome: &mut NodeOutcome,
    ) -> Result<Option<ProviderFileRef>, ResolutionError> {
        let mut files = match &chosen.files {
            Some(files) => files.clone(),
            None => provider.version_files(&chosen.summary.version_id).await?,
        };
        if files.is_empty() {
            outcome.conflicts.push(Conflict::new(
                Some(node.key.label()),
                ConflictKind::NoFiles {
                    version: chosen.summary.version_id.clone(),
                },
                format!(
                    "version `{}` of `{}` published no files",
                    chosen.summary.version_number, node.meta.display_id
                ),
            ));
            return Ok(None);
        }

        if let Some(pin) = pin {
            if let Some(file_id) = &pin.file_id {
                files.retain(|file| &file.file_id == file_id);
            }
            if let Some(sha256) = &pin.sha256 {
                let has_identity = files.iter().any(|file| file.hashes.sha256.is_some());
                if has_identity {
                    files.retain(|file| file.hashes.sha256.as_deref() == Some(sha256));
                }
            }
            if files.is_empty() {
                outcome.conflicts.push(Conflict::new(
                    Some(node.key.label()),
                    ConflictKind::PinNotFound {
                        pin: pin.describe(),
                    },
                    "the pinned file is not published by this version".to_owned(),
                ));
                return Ok(None);
            }
        }

        let mut usable = Vec::new();
        for file in files {
            if !file.distribution_allowed {
                if node.meta.required {
                    outcome.conflicts.push(Conflict::new(
                        Some(node.key.label()),
                        ConflictKind::DistributionDenied {
                            provider: node.key.provider.to_string(),
                            project: node.key.project.clone(),
                            file: file.file_id.clone(),
                        },
                        "the author disabled third-party distribution and this dependency is required"
                            .to_owned(),
                    ));
                    return Ok(None);
                }
                outcome
                    .warnings
                    .push(ResolutionWarning::DistributionSkipped {
                        node: node.key.label(),
                    });
                return Ok(None);
            }

            let side = file.side.unwrap_or(Side::Both);
            if !side.applies_to(self.request.environment) {
                if node.meta.required {
                    outcome.conflicts.push(Conflict::new(
                        Some(node.key.label()),
                        ConflictKind::SideUnsupported {
                            side,
                            environment: self.request.environment,
                        },
                        format!(
                            "`{}` is required but only exists for the other environment",
                            node.meta.display_id
                        ),
                    ));
                    return Ok(None);
                }
                outcome.warnings.push(ResolutionWarning::SideSkipped {
                    node: node.key.label(),
                });
                return Ok(None);
            }

            usable.push(file);
        }

        if usable.is_empty() {
            outcome.conflicts.push(Conflict::new(
                Some(node.key.label()),
                ConflictKind::NoFiles {
                    version: chosen.summary.version_id.clone(),
                },
                "no file of this version is usable in the selected environment".to_owned(),
            ));
            return Ok(None);
        }

        usable.sort_by(|left, right| {
            right
                .primary
                .cmp(&left.primary)
                .then_with(|| {
                    extension_matches(node.meta.kind, &right.filename)
                        .cmp(&extension_matches(node.meta.kind, &left.filename))
                })
                .then_with(|| left.file_id.cmp(&right.file_id))
        });
        Ok(usable.into_iter().next())
    }

    fn source_for(
        &self,
        node: &NodeSnapshot,
        chosen: &Candidate,
        file: &ProviderFileRef,
        conflicts: &mut Vec<Conflict>,
    ) -> Option<ArtifactSource> {
        match &node.meta.origin {
            NodeOrigin::Source(source) => Some(source.clone()),
            NodeOrigin::Project => match node.key.provider.as_str() {
                PROVIDER_MODRINTH => Some(ArtifactSource::Modrinth {
                    project_id: chosen.summary.project_id.clone(),
                    version_id: chosen.summary.version_id.clone(),
                    file_id: file.file_id.clone(),
                }),
                PROVIDER_CURSEFORGE => {
                    let project_id = chosen.summary.project_id.parse::<u64>();
                    let file_id = file.file_id.parse::<u64>();
                    match (project_id, file_id) {
                        (Ok(project_id), Ok(file_id)) => Some(ArtifactSource::CurseForge {
                            project_id,
                            file_id,
                        }),
                        _ => {
                            conflicts.push(Conflict::new(
                                Some(node.key.label()),
                                ConflictKind::UnsupportedOrigin {
                                    origin: "curseforge".to_owned(),
                                },
                                "CurseForge project and file ids must be numeric".to_owned(),
                            ));
                            None
                        }
                    }
                }
                other => {
                    conflicts.push(Conflict::new(
                        Some(node.key.label()),
                        ConflictKind::UnsupportedOrigin {
                            origin: format!("provider `{other}`"),
                        },
                        "this provider has no lock source representation".to_owned(),
                    ));
                    None
                }
            },
        }
    }

    fn accept_provider_file(
        &self,
        node: &NodeSnapshot,
        target: &RuntimeTarget,
        expected: &ProviderFileRef,
        pin: Option<&crate::request::VersionPin>,
        file: &ProviderFile,
        outcome: &mut NodeOutcome,
    ) -> bool {
        if file.provider != node.key.provider || file.file_id != expected.file_id {
            outcome.conflicts.push(Conflict::new(
                Some(node.key.label()),
                ConflictKind::Provider {
                    code: "provider_file_mismatch".to_owned(),
                    message: format!(
                        "provider `{}` returned file `{}` while `{}` was selected",
                        file.provider, file.file_id, expected.file_id
                    ),
                },
                "the provider resolved a different file than the one selected".to_owned(),
            ));
            return false;
        }
        if let Some(expected_sha) = pin.and_then(|pin| pin.sha256.as_deref())
            && let Some(actual_sha) = file.hashes.sha256.as_deref()
            && actual_sha != expected_sha
        {
            outcome.conflicts.push(Conflict::new(
                Some(node.key.label()),
                ConflictKind::PinNotFound {
                    pin: format!("sha256 {expected_sha}"),
                },
                "the pinned file hash does not match the published file".to_owned(),
            ));
            return false;
        }
        if let Some(reason) = runtime_rejection(target, &file.version) {
            outcome.conflicts.push(Conflict::new(
                Some(node.key.label()),
                ConflictKind::RuntimeMismatch {
                    expected: target.describe(),
                    candidate: reason,
                },
                "the resolved file does not match the pack runtime".to_owned(),
            ));
            return false;
        }
        if !file.distribution_allowed {
            outcome.conflicts.push(Conflict::new(
                Some(node.key.label()),
                ConflictKind::DistributionDenied {
                    provider: file.provider.to_string(),
                    project: file.project.project_id.clone(),
                    file: file.file_id.clone(),
                },
                "the author disabled third-party distribution".to_owned(),
            ));
            return false;
        }
        if !file.side.applies_to(self.request.environment) {
            outcome.conflicts.push(Conflict::new(
                Some(node.key.label()),
                ConflictKind::SideUnsupported {
                    side: file.side,
                    environment: self.request.environment,
                },
                "the resolved file does not support this environment".to_owned(),
            ));
            return false;
        }
        if file.size == 0 {
            outcome.conflicts.push(Conflict::new(
                Some(node.key.label()),
                ConflictKind::InvalidSize {
                    id: node.key.label(),
                },
                "the provider reported a zero-size file".to_owned(),
            ));
            return false;
        }
        if file.hashes.is_empty() {
            outcome.conflicts.push(Conflict::new(
                Some(node.key.label()),
                ConflictKind::MissingHash {
                    id: node.key.label(),
                },
                "the provider published no hash".to_owned(),
            ));
            return false;
        }
        if file.hashes.sha256.is_none() {
            outcome
                .warnings
                .push(ResolutionWarning::MissingIdentityHash {
                    node: node.key.label(),
                });
        }
        if node.meta.origin.is_source_network()
            && file.url.as_deref().is_none_or(str::is_empty)
            && file.local_path.is_none()
        {
            outcome.conflicts.push(Conflict::new(
                Some(node.key.label()),
                ConflictKind::MissingDownloadUrl {
                    id: node.key.label(),
                },
                "the provider returned neither a download URL nor a local file".to_owned(),
            ));
            return false;
        }
        true
    }
}

/// Resolve one request against a registry.
pub async fn resolve(
    registry: &crate::provider::ProviderRegistry,
    request: &ResolveRequest,
) -> Result<ResolvedPack, ResolutionError> {
    Resolver::new(registry, request).resolve().await
}

#[derive(Clone, Debug)]
struct NodeSnapshot {
    key: NodeKey,
    meta: NodeMeta,
    constraints: Vec<ConstraintRecord>,
}

#[derive(Clone, Debug)]
struct Candidate {
    summary: VersionSummary,
    files: Option<Vec<ProviderFileRef>>,
    direct: Option<ProviderFile>,
}

#[derive(Clone, Debug)]
struct Rejected {
    summary: VersionSummary,
    detail: String,
    runtime: bool,
}

#[derive(Clone, Debug)]
struct ChildEdge {
    key: NodeKey,
    meta: NodeMeta,
    record: ConstraintRecord,
}

#[derive(Clone, Debug)]
struct IncompatibleDecl {
    target: NodeKey,
    requester: String,
    declared_by: String,
}

#[derive(Clone, Debug, Default)]
struct NodeOutcome {
    selection: Option<Selection>,
    children: Vec<ChildEdge>,
    incompatible: Vec<IncompatibleDecl>,
    warnings: Vec<ResolutionWarning>,
    conflicts: Vec<Conflict>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Satisfaction {
    Yes,
    No,
    Unknown,
}

fn candidate_satisfaction(candidate: &VersionSummary, record: &ConstraintRecord) -> Satisfaction {
    if let Some(version_id) = &record.version_id {
        return if &candidate.version_id == version_id {
            Satisfaction::Yes
        } else {
            Satisfaction::No
        };
    }
    let Some(constraint) = &record.constraint else {
        return Satisfaction::Yes;
    };
    let raw = constraint.as_str();
    if let Some(exact) = raw.strip_prefix('=') {
        if candidate.version_number == exact {
            return Satisfaction::Yes;
        }
        return match (
            Version::parse(exact),
            Version::parse(&candidate.version_number),
        ) {
            (Ok(left), Ok(right)) if left == right => Satisfaction::Yes,
            _ => Satisfaction::No,
        };
    }
    if !constraint.is_provider_range() {
        return match Version::parse(&candidate.version_number) {
            Ok(version) if constraint.matches(&version) => Satisfaction::Yes,
            _ => Satisfaction::No,
        };
    }
    if candidate.version_number == raw || candidate.version_id == raw {
        Satisfaction::Yes
    } else {
        Satisfaction::Unknown
    }
}

fn pin_matches(candidate: &VersionSummary, pin: &crate::request::VersionPin) -> bool {
    if let Some(version_id) = &pin.version_id
        && &candidate.version_id != version_id
    {
        return false;
    }
    if let Some(number) = &pin.version_number
        && &candidate.version_number != number
    {
        return false;
    }
    true
}

fn runtime_rejection(
    target: &RuntimeTarget,
    version: &crate::provider::VersionRef,
) -> Option<String> {
    if let Some(false) = target.game_matches(&version.game_versions) {
        return Some(format!(
            "targets game versions {:?}, not {}",
            version.game_versions, target.game.version
        ));
    }
    if let Some(false) = target.loader_matches(&version.loaders) {
        return Some(format!(
            "supports loaders {:?}, not the pack loader",
            version.loaders
        ));
    }
    None
}

fn runtime_rejection_summary(target: &RuntimeTarget, version: &VersionSummary) -> Option<String> {
    if let Some(false) = target.game_matches(&version.game_versions) {
        return Some(format!(
            "targets game versions {:?}, not {}",
            version.game_versions, target.game.version
        ));
    }
    if let Some(false) = target.loader_matches(&version.loaders) {
        return Some(format!(
            "supports loaders {:?}, not the pack loader",
            version.loaders
        ));
    }
    None
}

fn no_candidate_conflicts(
    node: &NodeSnapshot,
    target: &RuntimeTarget,
    rejected: &[Rejected],
) -> Vec<Conflict> {
    let mut conflicts = Vec::new();
    if let Some(runtime) = rejected.iter().find(|rejection| rejection.runtime) {
        conflicts.push(Conflict::new(
            Some(node.key.label()),
            ConflictKind::RuntimeMismatch {
                expected: target.describe(),
                candidate: runtime.summary.version_number.clone(),
            },
            format!(
                "`{}` has no version compatible with the pack runtime: {}",
                node.meta.display_id, runtime.detail
            ),
        ));
        return conflicts;
    }

    let constraints: Vec<String> = node
        .constraints
        .iter()
        .map(ConstraintRecord::describe)
        .collect();
    let detail = if let Some(first) = rejected.first() {
        first.detail.clone()
    } else {
        "the provider has no version for this project".to_owned()
    };
    let kind = if constraints.len() > 1 {
        ConflictKind::ConstraintUnsatisfiable {
            constraints: constraints.clone(),
        }
    } else {
        ConflictKind::NoCompatibleVersion {
            constraints: constraints.clone(),
        }
    };
    conflicts.push(Conflict::new(
        Some(node.key.label()),
        kind,
        format!(
            "`{}` cannot be resolved: {detail}{}",
            node.meta.display_id,
            if constraints.is_empty() {
                String::new()
            } else {
                format!(" (constraints: {})", constraints.join("; "))
            }
        ),
    ));
    conflicts
}

impl NodeOrigin {
    /// Whether resolving this origin talks to the network.
    fn is_source_network(&self) -> bool {
        match self {
            Self::Project => true,
            Self::Source(source) => source.is_network(),
        }
    }
}

#[derive(Default)]
struct State {
    nodes: BTreeMap<NodeKey, Node>,
    roots: BTreeSet<NodeKey>,
    incompatible: Vec<IncompatibleDecl>,
    conflicts: Vec<Conflict>,
    warnings: Vec<ResolutionWarning>,
    resolved: BTreeMap<NodeKey, Selection>,
}

impl State {
    fn snapshot(&self, key: &NodeKey) -> Option<NodeSnapshot> {
        let node = self.nodes.get(key)?;
        Some(NodeSnapshot {
            key: key.clone(),
            meta: node.meta.clone(),
            constraints: node.constraints.values().cloned().collect(),
        })
    }

    /// Adds a constraint (and the node if it is new) and reports whether anything
    /// changed enough to re-resolve.
    fn add_constraint(&mut self, key: NodeKey, meta: NodeMeta, record: ConstraintRecord) -> bool {
        match self.nodes.get_mut(&key) {
            Some(node) => {
                let mut changed = merge_meta(&mut node.meta, meta, &key, &mut self.conflicts);
                if node.constraints.get(&record.requester) != Some(&record) {
                    node.constraints.insert(record.requester.clone(), record);
                    changed = true;
                }
                changed
            }
            None => {
                let mut constraints = BTreeMap::new();
                constraints.insert(record.requester.clone(), record);
                self.nodes.insert(
                    key,
                    Node {
                        meta,
                        constraints,
                        selected: None,
                    },
                );
                true
            }
        }
    }

    fn apply_outcome(
        &mut self,
        key: NodeKey,
        old: Option<Selection>,
        outcome: NodeOutcome,
        queue: &mut BTreeSet<NodeKey>,
    ) {
        self.conflicts.extend(outcome.conflicts);
        self.warnings.extend(outcome.warnings);

        if let Some(old) = &old {
            self.incompatible
                .retain(|declaration| declaration.requester != old.requester);
        }
        let same = match (&old, &outcome.selection) {
            (Some(old), Some(new)) => old.same_as(new),
            (None, None) => true,
            _ => false,
        };
        self.incompatible.extend(outcome.incompatible);
        if same {
            return;
        }

        if let Some(old) = &old {
            self.remove_edges(&key, old);
        }
        self.resolved.remove(&key);
        if let Some(selection) = &outcome.selection {
            self.resolved.insert(key.clone(), selection.clone());
        }
        if let Some(node) = self.nodes.get_mut(&key) {
            node.selected = outcome.selection.clone();
        }

        for child in outcome.children {
            if self.add_constraint(child.key.clone(), child.meta, child.record) {
                queue.insert(child.key);
            }
        }
    }

    fn remove_edges(&mut self, key: &NodeKey, old: &Selection) {
        let mut pending = vec![(key.clone(), old.clone())];
        let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
        while let Some((parent, selection)) = pending.pop() {
            if !seen.insert((parent.label(), selection.version.version_id.clone())) {
                continue;
            }
            self.incompatible
                .retain(|declaration| declaration.requester != selection.requester);
            for target in &selection.outgoing {
                let remove_branch = match self.nodes.get_mut(target) {
                    Some(node) => {
                        node.constraints.remove(&selection.requester);
                        node.constraints.is_empty() && !self.roots.contains(target)
                    }
                    None => false,
                };
                if remove_branch && let Some(removed) = self.nodes.remove(target) {
                    self.resolved.remove(target);
                    if let Some(child) = removed.selected {
                        pending.push((target.clone(), child));
                    }
                }
            }
        }
    }

    fn check_incompatible(&mut self) {
        let included: BTreeSet<String> = self.resolved.keys().map(NodeKey::label).collect();
        for declaration in &self.incompatible {
            let target = declaration.target.label();
            if included.contains(&target) {
                self.conflicts.push(Conflict::new(
                    Some(target.clone()),
                    ConflictKind::Incompatible {
                        declared_by: declaration.declared_by.clone(),
                    },
                    format!(
                        "`{target}` is required by the pack but was declared incompatible by {}",
                        declaration.declared_by
                    ),
                ));
            }
        }
    }

    fn finish(
        mut self,
        request: &ResolveRequest,
        target: RuntimeTarget,
    ) -> Result<ResolvedPack, ResolutionError> {
        self.check_incompatible();
        if !self.conflicts.is_empty() {
            return Err(ResolutionError::Conflicts(ConflictReport::new(
                self.conflicts,
            )));
        }

        let edges = edge_map(&self.nodes);
        for cycle in find_cycles(&edges) {
            self.warnings
                .push(ResolutionWarning::DependencyCycle { path: cycle });
        }
        self.build(request, &target)
    }

    fn build(
        mut self,
        request: &ResolveRequest,
        target: &RuntimeTarget,
    ) -> Result<ResolvedPack, ResolutionError> {
        struct Entry {
            key: NodeKey,
            meta: NodeMeta,
            selection: Selection,
            sources: Vec<ArtifactSource>,
            requested_by: BTreeSet<String>,
            required: bool,
            side: Side,
        }

        let mut entries: Vec<Entry> = Vec::new();
        let mut dedupe: BTreeMap<(String, String), usize> = BTreeMap::new();
        let mut targets: BTreeMap<String, String> = BTreeMap::new();

        for (key, selection) in &self.resolved {
            let Some(node) = self.nodes.get(key) else {
                continue;
            };
            let target_key = selection.target.to_ascii_lowercase();
            let identity = selection.file.hashes.sha256.clone();

            if let Some(sha256) = &identity {
                let dedupe_key = (sha256.clone(), target_key.clone());
                if let Some(&index) = dedupe.get(&dedupe_key) {
                    let kept = &mut entries[index];
                    if !kept.sources.contains(&selection.source) {
                        kept.sources.push(selection.source.clone());
                    }
                    kept.requested_by.extend(node.constraints.keys().cloned());
                    kept.required |= node.meta.required;
                    kept.side = merge_sides(kept.side, node.meta.side);
                    self.warnings.push(ResolutionWarning::DuplicateContent {
                        sha256: sha256.clone(),
                        kept: kept.key.label(),
                        merged: key.label(),
                    });
                    continue;
                }
                if let Some(first) = targets.get(&target_key) {
                    self.conflicts.push(Conflict::new(
                        Some(key.label()),
                        ConflictKind::TargetCollision {
                            target: selection.target.clone(),
                            first: first.clone(),
                            second: key.label(),
                        },
                        format!(
                            "`{}` and `{}` both install to `{}` with different bytes",
                            first,
                            key.label(),
                            selection.target
                        ),
                    ));
                    continue;
                }
                targets.insert(target_key, key.label());
                dedupe.insert(dedupe_key, entries.len());
            } else if let Some(first) = targets.get(&target_key) {
                self.conflicts.push(Conflict::new(
                    Some(key.label()),
                    ConflictKind::TargetCollision {
                        target: selection.target.clone(),
                        first: first.clone(),
                        second: key.label(),
                    },
                    format!(
                        "`{}` and `{}` both install to `{}` and the bytes cannot be compared",
                        first,
                        key.label(),
                        selection.target
                    ),
                ));
                continue;
            } else {
                targets.insert(target_key, key.label());
            }

            let sources = vec![selection.source.clone()];
            let requested_by = node.constraints.keys().cloned().collect();
            entries.push(Entry {
                key: key.clone(),
                meta: node.meta.clone(),
                selection: selection.clone(),
                sources,
                requested_by,
                required: node.meta.required,
                side: node.meta.side,
            });
        }

        if !self.conflicts.is_empty() {
            return Err(ResolutionError::Conflicts(ConflictReport::new(
                self.conflicts,
            )));
        }

        let mut used: BTreeSet<String> = BTreeSet::new();
        let mut artifacts = Vec::with_capacity(entries.len());
        for entry in entries {
            let base = match &entry.meta.root_id {
                Some(id) => id.to_string(),
                None => sanitize_artifact_id(
                    entry
                        .selection
                        .file
                        .project
                        .slug
                        .as_deref()
                        .filter(|slug| !slug.is_empty())
                        .unwrap_or(&entry.selection.file.project.project_id),
                ),
            };
            let id = unique_id(&base, &mut used);
            let id = ArtifactId::new(id).map_err(ResolutionError::manifest)?;
            let file = &entry.selection.file;
            artifacts.push(ResolvedArtifact {
                id,
                kind: entry.meta.kind,
                target: entry.selection.target.clone(),
                side: entry.side,
                required: entry.required,
                size: file.size,
                hashes: file.hashes.clone(),
                source: entry.selection.source.clone(),
                sources: entry.sources,
                provider_file: file.clone(),
                provenance: Provenance {
                    provider: file.provider.clone(),
                    project_id: file.project.project_id.clone(),
                    version_id: file.version.version_id.clone(),
                    version_number: file.version.version_number.clone(),
                    channel: file.version.channel.clone(),
                    requested_by: entry.requested_by.into_iter().collect(),
                },
            });
        }
        artifacts.sort_by(|left, right| left.id.cmp(&right.id));

        self.warnings.sort();
        self.warnings.dedup();
        let warnings = self.warnings;

        Ok(ResolvedPack {
            runtime: target.locked_runtime(),
            artifacts,
            overrides: request.overrides.clone(),
            warnings,
        })
    }
}

fn merge_meta(
    existing: &mut NodeMeta,
    incoming: NodeMeta,
    key: &NodeKey,
    conflicts: &mut Vec<Conflict>,
) -> bool {
    let mut changed = false;

    let take_display = match (&existing.root_id, &incoming.root_id) {
        (None, Some(_)) => true,
        (Some(_), None) => false,
        _ => incoming.display_id < existing.display_id,
    };
    if take_display && existing.display_id != incoming.display_id {
        existing.display_id = incoming.display_id.clone();
        changed = true;
    }
    if existing.root_id.is_none() && incoming.root_id.is_some() {
        existing.root_id = incoming.root_id.clone();
        changed = true;
    }

    match (existing.target.is_empty(), incoming.target.is_empty()) {
        (true, false) => {
            existing.target = incoming.target.clone();
            changed = true;
        }
        (false, false) if existing.target != incoming.target => {
            conflicts.push(Conflict::new(
                Some(key.label()),
                ConflictKind::AmbiguousTarget {
                    first: existing.target.clone(),
                    second: incoming.target.clone(),
                },
                format!(
                    "`{}` is requested at both `{}` and `{}`; give it one destination",
                    key.label(),
                    existing.target,
                    incoming.target
                ),
            ));
        }
        _ => {}
    }

    if existing.kind != incoming.kind {
        conflicts.push(Conflict::new(
            Some(key.label()),
            ConflictKind::KindMismatch {
                first: existing.kind.to_string(),
                second: incoming.kind.to_string(),
            },
            format!(
                "`{}` is requested both as a {} and as a {}",
                key.label(),
                existing.kind,
                incoming.kind
            ),
        ));
    }

    let side = merge_sides(existing.side, incoming.side);
    if side != existing.side {
        existing.side = side;
        changed = true;
    }
    if incoming.required && !existing.required {
        existing.required = true;
        changed = true;
    }
    if existing.origin != incoming.origin {
        conflicts.push(Conflict::new(
            Some(key.label()),
            ConflictKind::OriginMismatch {
                first: format!("{:?}", existing.origin),
                second: format!("{:?}", incoming.origin),
            },
            format!(
                "`{}` is reached through two different source kinds",
                key.label()
            ),
        ));
    }
    changed
}

fn unique_id(base: &str, used: &mut BTreeSet<String>) -> String {
    let base = sanitize_artifact_id(base);
    if used.insert(base.clone()) {
        return base;
    }
    for suffix in 2..=u32::MAX {
        let suffix = format!("-{suffix}");
        let mut candidate = base.clone();
        let max = 64usize.saturating_sub(suffix.len());
        if candidate.len() > max {
            candidate.truncate(max);
            while candidate.ends_with(['-', '_', '.']) {
                candidate.pop();
            }
        }
        candidate.push_str(&suffix);
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    // unreachable in practice: 2^32 suffixed ids would need 4 billion nodes
    let fallback = format!("artifact-{}", used.len());
    used.insert(fallback.clone());
    fallback
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constraint::ChannelPolicy;
    use crate::provider::ProviderRegistry;
    use crate::request::{PinSet, ResolveMode, VersionPin};
    use crate::test_support::{
        MemoryProvider, ProviderOrder, dependency, file, manifest, project, version,
    };
    use pack_core::{DependencyKind, DependencyRelation, Environment, LoaderType, Side};
    use std::sync::Arc;

    fn registry(provider: MemoryProvider) -> ProviderRegistry {
        let mut registry = ProviderRegistry::new();
        registry
            .register(Arc::new(provider))
            .expect("register provider");
        registry
    }

    fn sha(seed: u8) -> String {
        format!("{seed:02x}").repeat(32)
    }

    fn base_manifest() -> pack_core::PackManifest {
        manifest(
            "1.21.1",
            Some(LoaderType::Fabric),
            Some(21),
            vec![dependency(
                "alpha",
                "alpha",
                "mods/alpha.jar",
                DependencyRelation::Required,
                None,
            )],
        )
    }

    fn simple_provider() -> MemoryProvider {
        let mut provider = MemoryProvider::new("modrinth");
        provider.add_project(project("modrinth", "alpha", "Alpha"));
        provider.add_version(
            "alpha",
            version(
                "modrinth",
                "alpha",
                "alpha-v1",
                "1.0.0",
                pack_core::ReleaseChannel::Stable,
                "1.21.1",
                LoaderType::Fabric,
            ),
        );
        provider.add_file(
            "alpha-v1",
            file(
                "modrinth",
                "alpha",
                "alpha-v1",
                "1.0.0",
                "alpha-f1",
                "alpha.jar",
                100,
                &sha(1),
                true,
            ),
        );
        provider
    }

    #[tokio::test]
    async fn resolves_a_single_required_dependency() {
        let provider = simple_provider();
        let registry = registry(provider);
        let pack = ResolveRequest::new(base_manifest())
            .resolve_with(&registry)
            .await
            .expect("resolve");
        assert_eq!(pack.artifacts.len(), 1);
        assert_eq!(pack.artifacts[0].id.as_str(), "alpha");
        assert_eq!(pack.artifacts[0].target, "mods/alpha.jar");
        assert_eq!(pack.artifacts[0].provenance.version_id, "alpha-v1");
    }

    #[tokio::test]
    async fn a_local_git_blob_resolves_without_a_download_url() {
        // a Git blob lives in the provider cache, so it has a local_path and no url
        let commit = "a".repeat(40);
        let mut provider = MemoryProvider::new("git");
        let mut blob = file(
            "git",
            "repo",
            &commit,
            "1.0.0",
            &format!("{commit}:mods/blob.jar"),
            "blob.jar",
            64,
            &sha(7),
            true,
        );
        blob.url = None;
        blob.local_path = Some(std::path::PathBuf::from("cache/blob.jar"));
        provider.add_file(&commit, blob);

        let mut manifest = manifest("1.21.1", Some(LoaderType::Fabric), Some(21), Vec::new());
        manifest.dependencies = vec![pack_core::Dependency {
            id: pack_core::DependencyId::new("blob").expect("id"),
            kind: DependencyKind::Mod,
            origin: DependencyOrigin::Git {
                repository: "https://example.org/repo.git".into(),
                commit: Some(commit.clone()),
                path: "mods/blob.jar".into(),
            },
            version: None,
            target: "mods/blob.jar".into(),
            side: Side::Both,
            relation: DependencyRelation::Required,
            size: None,
            hashes: pack_core::ArtifactHashes::default(),
        }];

        let pack = ResolveRequest::new(manifest)
            .resolve_with(&registry(provider))
            .await
            .expect("a local blob needs no url");
        assert_eq!(pack.artifacts.len(), 1);
        assert_eq!(
            pack.artifacts[0].provider_file.local_path.as_deref(),
            Some(std::path::Path::new("cache/blob.jar"))
        );
    }

    fn artifact_store_manifest(size: u64, sha256: &str) -> pack_core::PackManifest {
        let mut manifest = manifest("1.21.1", Some(LoaderType::Fabric), Some(21), Vec::new());
        manifest.dependencies = vec![pack_core::Dependency {
            id: pack_core::DependencyId::new("remote").expect("id"),
            kind: DependencyKind::Mod,
            origin: DependencyOrigin::ArtifactStore {
                store: "cdn".into(),
                object: "mods/remote.jar".into(),
            },
            version: None,
            target: "mods/remote.jar".into(),
            side: Side::Both,
            relation: DependencyRelation::Required,
            size: Some(size),
            hashes: pack_core::ArtifactHashes::from_sha256(sha256),
        }];
        manifest
    }

    fn artifact_store_provider() -> MemoryProvider {
        let mut provider = MemoryProvider::new("artifact-store");
        let mut remote = file(
            "artifact-store",
            "cdn",
            "store",
            "1.0.0",
            "mods/remote.jar",
            "remote.jar",
            64,
            &sha(3),
            true,
        );
        remote.url = Some("https://cdn.example.org/mods/remote.jar".into());
        provider.add_file("store", remote);
        provider
    }

    #[tokio::test]
    async fn declared_size_and_hash_reach_a_fixed_source() {
        let pack = ResolveRequest::new(artifact_store_manifest(64, &sha(3)))
            .resolve_with(&registry(artifact_store_provider()))
            .await
            .expect("the declared metadata matches the provider file");
        assert_eq!(pack.artifacts.len(), 1);
        assert_eq!(pack.artifacts[0].size, 64);
    }

    #[tokio::test]
    async fn a_declared_hash_that_disagrees_is_a_conflict() {
        let error = ResolveRequest::new(artifact_store_manifest(64, &sha(4)))
            .resolve_with(&registry(artifact_store_provider()))
            .await
            .expect_err("the provider must reject a mismatching declared hash");
        assert!(matches!(error, ResolutionError::Provider(_)));
    }

    #[tokio::test]
    async fn diamond_dependency_resolves_once() {
        let mut provider = MemoryProvider::new("modrinth");
        for (id, title) in [("alpha", "Alpha"), ("beta", "Beta"), ("gamma", "Gamma")] {
            provider.add_project(project("modrinth", id, title));
            provider.add_version(
                id,
                version(
                    "modrinth",
                    id,
                    &format!("{id}-v1"),
                    "1.0.0",
                    pack_core::ReleaseChannel::Stable,
                    "1.21.1",
                    LoaderType::Fabric,
                ),
            );
            provider.add_file(
                &format!("{id}-v1"),
                file(
                    "modrinth",
                    id,
                    &format!("{id}-v1"),
                    "1.0.0",
                    &format!("{id}-f1"),
                    &format!("{id}.jar"),
                    10,
                    &sha(id.len() as u8),
                    true,
                ),
            );
        }
        // alpha and beta both require gamma
        provider.set_dependencies(
            "alpha-v1",
            vec![crate::provider::ProviderDependency {
                project_id: Some("gamma".into()),
                version_id: None,
                kind: crate::provider::ProviderDependencyKind::Required,
                name: None,
            }],
        );
        provider.set_dependencies(
            "beta-v1",
            vec![crate::provider::ProviderDependency {
                project_id: Some("gamma".into()),
                version_id: None,
                kind: crate::provider::ProviderDependencyKind::Required,
                name: None,
            }],
        );

        let registry = registry(provider);
        let manifest = manifest(
            "1.21.1",
            Some(LoaderType::Fabric),
            Some(21),
            vec![
                dependency(
                    "alpha",
                    "alpha",
                    "mods/alpha.jar",
                    DependencyRelation::Required,
                    None,
                ),
                dependency(
                    "beta",
                    "beta",
                    "mods/beta.jar",
                    DependencyRelation::Required,
                    None,
                ),
            ],
        );
        let pack = ResolveRequest::new(manifest)
            .resolve_with(&registry)
            .await
            .expect("resolve");
        assert_eq!(pack.artifacts.len(), 3);
        assert!(
            pack.artifacts
                .iter()
                .any(|artifact| artifact.id.as_str() == "gamma")
        );
    }

    #[tokio::test]
    async fn conflicting_constraints_are_reported() {
        let mut provider = MemoryProvider::new("modrinth");
        provider.add_project(project("modrinth", "alpha", "Alpha"));
        provider.add_project(project("modrinth", "beta", "Beta"));
        provider.add_project(project("modrinth", "gamma", "Gamma"));
        for id in ["alpha", "beta"] {
            provider.add_version(
                id,
                version(
                    "modrinth",
                    id,
                    &format!("{id}-v1"),
                    "1.0.0",
                    pack_core::ReleaseChannel::Stable,
                    "1.21.1",
                    LoaderType::Fabric,
                ),
            );
            provider.add_file(
                &format!("{id}-v1"),
                file(
                    "modrinth",
                    id,
                    &format!("{id}-v1"),
                    "1.0.0",
                    &format!("{id}-f1"),
                    &format!("{id}.jar"),
                    10,
                    &sha(id.len() as u8),
                    true,
                ),
            );
        }
        for (id, number) in [("gamma-v1", "1.0.0"), ("gamma-v2", "2.0.0")] {
            provider.add_version(
                "gamma",
                version(
                    "modrinth",
                    "gamma",
                    id,
                    number,
                    pack_core::ReleaseChannel::Stable,
                    "1.21.1",
                    LoaderType::Fabric,
                ),
            );
            provider.add_file(
                id,
                file(
                    "modrinth",
                    "gamma",
                    id,
                    number,
                    &format!("{id}-f"),
                    "gamma.jar",
                    10,
                    &sha(9),
                    true,
                ),
            );
        }
        provider.set_dependencies(
            "alpha-v1",
            vec![crate::provider::ProviderDependency {
                project_id: Some("gamma".into()),
                version_id: Some("gamma-v1".into()),
                kind: crate::provider::ProviderDependencyKind::Required,
                name: None,
            }],
        );
        provider.set_dependencies(
            "beta-v1",
            vec![crate::provider::ProviderDependency {
                project_id: Some("gamma".into()),
                version_id: Some("gamma-v2".into()),
                kind: crate::provider::ProviderDependencyKind::Required,
                name: None,
            }],
        );

        let registry = registry(provider);
        let manifest = manifest(
            "1.21.1",
            Some(LoaderType::Fabric),
            Some(21),
            vec![
                dependency(
                    "alpha",
                    "alpha",
                    "mods/alpha.jar",
                    DependencyRelation::Required,
                    None,
                ),
                dependency(
                    "beta",
                    "beta",
                    "mods/beta.jar",
                    DependencyRelation::Required,
                    None,
                ),
            ],
        );
        let error = ResolveRequest::new(manifest)
            .resolve_with(&registry)
            .await
            .expect_err("conflict");
        match error {
            ResolutionError::Conflicts(report) => {
                assert!(
                    report
                        .codes()
                        .any(|code| code == "constraint_unsatisfiable")
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_cycle_terminates_and_warns() {
        let mut provider = MemoryProvider::new("modrinth");
        for id in ["alpha", "beta"] {
            provider.add_project(project("modrinth", id, id));
            provider.add_version(
                id,
                version(
                    "modrinth",
                    id,
                    &format!("{id}-v1"),
                    "1.0.0",
                    pack_core::ReleaseChannel::Stable,
                    "1.21.1",
                    LoaderType::Fabric,
                ),
            );
            provider.add_file(
                &format!("{id}-v1"),
                file(
                    "modrinth",
                    id,
                    &format!("{id}-v1"),
                    "1.0.0",
                    &format!("{id}-f1"),
                    &format!("{id}.jar"),
                    10,
                    &sha(id.len() as u8),
                    true,
                ),
            );
        }
        provider.set_dependencies(
            "alpha-v1",
            vec![crate::provider::ProviderDependency {
                project_id: Some("beta".into()),
                version_id: None,
                kind: crate::provider::ProviderDependencyKind::Required,
                name: None,
            }],
        );
        provider.set_dependencies(
            "beta-v1",
            vec![crate::provider::ProviderDependency {
                project_id: Some("alpha".into()),
                version_id: None,
                kind: crate::provider::ProviderDependencyKind::Required,
                name: None,
            }],
        );
        let registry = registry(provider);
        let pack = ResolveRequest::new(base_manifest())
            .resolve_with(&registry)
            .await
            .expect("resolve");
        assert_eq!(pack.artifacts.len(), 2);
        assert!(pack.warning_codes().any(|code| code == "dependency_cycle"));
    }

    #[tokio::test]
    async fn optional_dependencies_are_excluded_by_default() {
        let mut provider = simple_provider();
        provider.add_project(project("modrinth", "extra", "Extra"));
        provider.add_version(
            "extra",
            version(
                "modrinth",
                "extra",
                "extra-v1",
                "1.0.0",
                pack_core::ReleaseChannel::Stable,
                "1.21.1",
                LoaderType::Fabric,
            ),
        );
        provider.add_file(
            "extra-v1",
            file(
                "modrinth",
                "extra",
                "extra-v1",
                "1.0.0",
                "extra-f1",
                "extra.jar",
                10,
                &sha(2),
                true,
            ),
        );
        provider.set_dependencies(
            "alpha-v1",
            vec![crate::provider::ProviderDependency {
                project_id: Some("extra".into()),
                version_id: None,
                kind: crate::provider::ProviderDependencyKind::Optional,
                name: None,
            }],
        );
        let registry = registry(provider);
        let pack = ResolveRequest::new(base_manifest())
            .resolve_with(&registry)
            .await
            .expect("resolve");
        assert_eq!(pack.artifacts.len(), 1);
        assert!(pack.warning_codes().any(|code| code == "optional_skipped"));
    }

    #[tokio::test]
    async fn optional_dependencies_are_included_on_request() {
        let mut provider = simple_provider();
        provider.add_project(project("modrinth", "extra", "Extra"));
        provider.add_version(
            "extra",
            version(
                "modrinth",
                "extra",
                "extra-v1",
                "1.0.0",
                pack_core::ReleaseChannel::Stable,
                "1.21.1",
                LoaderType::Fabric,
            ),
        );
        provider.add_file(
            "extra-v1",
            file(
                "modrinth",
                "extra",
                "extra-v1",
                "1.0.0",
                "extra-f1",
                "extra.jar",
                10,
                &sha(2),
                true,
            ),
        );
        provider.set_dependencies(
            "alpha-v1",
            vec![crate::provider::ProviderDependency {
                project_id: Some("extra".into()),
                version_id: None,
                kind: crate::provider::ProviderDependencyKind::Optional,
                name: None,
            }],
        );
        let registry = registry(provider);
        let pack = ResolveRequest::new(base_manifest())
            .with_optional(OptionalPolicy::Include)
            .resolve_with(&registry)
            .await
            .expect("resolve");
        assert_eq!(pack.artifacts.len(), 2);
    }

    #[tokio::test]
    async fn incompatible_dependency_is_a_conflict() {
        let mut provider = simple_provider();
        provider.add_project(project("modrinth", "rival", "Rival"));
        provider.add_version(
            "rival",
            version(
                "modrinth",
                "rival",
                "rival-v1",
                "1.0.0",
                pack_core::ReleaseChannel::Stable,
                "1.21.1",
                LoaderType::Fabric,
            ),
        );
        provider.add_file(
            "rival-v1",
            file(
                "modrinth",
                "rival",
                "rival-v1",
                "1.0.0",
                "rival-f1",
                "rival.jar",
                10,
                &sha(3),
                true,
            ),
        );
        let registry = registry(provider);
        let mut manifest = base_manifest();
        manifest.dependencies.push(dependency(
            "rival-content",
            "rival",
            "mods/rival.jar",
            DependencyRelation::Required,
            None,
        ));
        manifest.dependencies.push(dependency(
            "rival-conflict",
            "rival",
            "",
            DependencyRelation::Incompatible,
            None,
        ));
        let error = ResolveRequest::new(manifest)
            .resolve_with(&registry)
            .await
            .expect_err("incompatible");
        match error {
            ResolutionError::Conflicts(report) => {
                assert!(report.codes().any(|code| code == "incompatible_dependency"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn pin_overrides_a_version_constraint() {
        let mut provider = MemoryProvider::new("modrinth");
        provider.add_project(project("modrinth", "alpha", "Alpha"));
        for (id, number) in [("alpha-v1", "1.0.0"), ("alpha-v2", "2.0.0")] {
            provider.add_version(
                "alpha",
                version(
                    "modrinth",
                    "alpha",
                    id,
                    number,
                    pack_core::ReleaseChannel::Stable,
                    "1.21.1",
                    LoaderType::Fabric,
                ),
            );
            provider.add_file(
                id,
                file(
                    "modrinth",
                    "alpha",
                    id,
                    number,
                    &format!("{id}-f"),
                    "alpha.jar",
                    10,
                    &sha(if id.ends_with('1') { 1 } else { 2 }),
                    true,
                ),
            );
        }
        let registry = registry(provider);
        let mut manifest = base_manifest();
        manifest.dependencies[0].version =
            Some(pack_core::VersionConstraint::parse("^1.0.0").expect("constraint"));
        let mut pins = PinSet::new();
        pins.insert("alpha", VersionPin::exact("alpha-v2"));
        let pack = ResolveRequest::new(manifest)
            .with_pins(pins)
            .resolve_with(&registry)
            .await
            .expect("resolve");
        assert_eq!(pack.artifacts[0].provenance.version_id, "alpha-v2");
        assert!(
            pack.warning_codes()
                .any(|code| code == "pinned_version_override")
        );
    }

    #[tokio::test]
    async fn loader_mismatch_is_reported() {
        let mut provider = simple_provider();
        // make the only published build a Forge build
        provider.set_versions(
            "alpha",
            vec![version(
                "modrinth",
                "alpha",
                "alpha-forge",
                "1.0.0",
                pack_core::ReleaseChannel::Stable,
                "1.21.1",
                LoaderType::Forge,
            )],
        );
        provider.add_file(
            "alpha-forge",
            file(
                "modrinth",
                "alpha",
                "alpha-forge",
                "1.0.0",
                "alpha-ff",
                "alpha.jar",
                10,
                &sha(1),
                true,
            ),
        );
        let registry = registry(provider);
        let error = ResolveRequest::new(base_manifest())
            .resolve_with(&registry)
            .await
            .expect_err("loader mismatch");
        match error {
            ResolutionError::Conflicts(report) => {
                assert!(report.codes().any(|code| code == "runtime_mismatch"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn game_mismatch_is_reported() {
        let mut provider = MemoryProvider::new("modrinth");
        provider.add_project(project("modrinth", "alpha", "Alpha"));
        provider.add_version(
            "alpha",
            version(
                "modrinth",
                "alpha",
                "alpha-old",
                "1.0.0",
                pack_core::ReleaseChannel::Stable,
                "1.20.1",
                LoaderType::Fabric,
            ),
        );
        provider.add_file(
            "alpha-old",
            file(
                "modrinth",
                "alpha",
                "alpha-old",
                "1.0.0",
                "alpha-of",
                "alpha.jar",
                10,
                &sha(1),
                true,
            ),
        );
        let registry = registry(provider);
        let error = ResolveRequest::new(base_manifest())
            .resolve_with(&registry)
            .await
            .expect_err("game mismatch");
        match error {
            ResolutionError::Conflicts(report) => {
                assert!(report.codes().any(|code| code == "runtime_mismatch"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn identical_files_are_deduplicated_and_keep_sources() {
        let mut provider = MemoryProvider::new("modrinth");
        for id in ["shared-a", "shared-b", "host"] {
            provider.add_project(project("modrinth", id, id));
            provider.add_version(
                id,
                version(
                    "modrinth",
                    id,
                    &format!("{id}-v1"),
                    "1.0.0",
                    pack_core::ReleaseChannel::Stable,
                    "1.21.1",
                    LoaderType::Fabric,
                ),
            );
            provider.add_file(
                &format!("{id}-v1"),
                file(
                    "modrinth",
                    id,
                    &format!("{id}-v1"),
                    "1.0.0",
                    &format!("{id}-f1"),
                    "shared.jar",
                    10,
                    &sha(7),
                    true,
                ),
            );
        }
        provider.set_dependencies(
            "host-v1",
            vec![crate::provider::ProviderDependency {
                project_id: Some("shared-b".into()),
                version_id: None,
                kind: crate::provider::ProviderDependencyKind::Required,
                name: None,
            }],
        );
        let registry = registry(provider);
        let manifest = manifest(
            "1.21.1",
            Some(LoaderType::Fabric),
            Some(21),
            vec![
                dependency(
                    "shared-a",
                    "shared-a",
                    "mods/shared.jar",
                    DependencyRelation::Required,
                    None,
                ),
                dependency(
                    "host",
                    "host",
                    "mods/host.jar",
                    DependencyRelation::Required,
                    None,
                ),
            ],
        );
        let pack = ResolveRequest::new(manifest)
            .resolve_with(&registry)
            .await
            .expect("resolve");
        let shared: Vec<_> = pack
            .artifacts
            .iter()
            .filter(|artifact| artifact.target == "mods/shared.jar")
            .collect();
        assert_eq!(shared.len(), 1);
        assert_eq!(shared[0].sources.len(), 2);
        assert!(pack.warning_codes().any(|code| code == "duplicate_content"));
    }

    #[tokio::test]
    async fn selection_is_deterministic_across_provider_order() {
        let mut provider = simple_provider();
        for (id, number, channel) in [
            ("alpha-v1", "1.0.0", pack_core::ReleaseChannel::Beta),
            ("alpha-v2", "2.0.0", pack_core::ReleaseChannel::Stable),
        ] {
            if id == "alpha-v1" {
                continue;
            }
            provider.add_version(
                "alpha",
                version(
                    "modrinth",
                    "alpha",
                    id,
                    number,
                    channel,
                    "1.21.1",
                    LoaderType::Fabric,
                ),
            );
            provider.add_file(
                id,
                file(
                    "modrinth",
                    "alpha",
                    id,
                    number,
                    &format!("{id}-f"),
                    "alpha.jar",
                    10,
                    &sha(4),
                    true,
                ),
            );
        }
        let mut reversed = provider.clone();
        reversed.set_order(ProviderOrder::Reversed);
        let first = ResolveRequest::new(base_manifest())
            .resolve_with(&registry(provider))
            .await
            .expect("resolve");
        let second = ResolveRequest::new(base_manifest())
            .resolve_with(&registry(reversed))
            .await
            .expect("resolve");
        assert_eq!(first.artifacts, second.artifacts);
        assert_eq!(first.artifacts[0].provenance.version_id, "alpha-v2");
    }

    #[tokio::test]
    async fn distribution_denied_is_a_conflict() {
        let mut provider = simple_provider();
        provider.add_file(
            "alpha-v1",
            file(
                "modrinth",
                "alpha",
                "alpha-v1",
                "1.0.0",
                "alpha-f1",
                "alpha.jar",
                10,
                &sha(1),
                false,
            ),
        );
        let registry = registry(provider);
        let error = ResolveRequest::new(base_manifest())
            .resolve_with(&registry)
            .await
            .expect_err("distribution");
        match error {
            ResolutionError::Conflicts(report) => {
                assert!(report.codes().any(|code| code == "distribution_denied"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn preview_without_sha256_stays_a_draft() {
        let mut provider = simple_provider();
        let mut file = file(
            "modrinth",
            "alpha",
            "alpha-v1",
            "1.0.0",
            "alpha-f1",
            "alpha.jar",
            10,
            &sha(1),
            true,
        );
        file.hashes.sha256 = None;
        file.hashes.sha1 = Some("a".repeat(40));
        provider.add_file("alpha-v1", file);
        let registry = registry(provider);
        let pack = ResolveRequest::new(base_manifest())
            .resolve_with(&registry)
            .await
            .expect("resolve");
        assert_eq!(pack.lock_stage(), pack_core::LockStage::Draft);
        assert!(
            pack.warning_codes()
                .any(|code| code == "missing_identity_hash")
        );
        let (_, artifacts, _) = pack.lock_parts();
        assert!(artifacts[0].hashes.sha256.is_none());
        assert_eq!(
            artifacts[0].hashes.sha1.as_deref(),
            Some("a".repeat(40).as_str())
        );
    }

    #[tokio::test]
    async fn provider_rate_limit_is_typed() {
        let mut provider = simple_provider();
        provider.set_failure(Some(crate::error::ProviderError::RateLimited {
            provider: "modrinth".into(),
            retry_after_secs: Some(30),
        }));
        let registry = registry(provider);
        let error = ResolveRequest::new(base_manifest())
            .resolve_with(&registry)
            .await
            .expect_err("rate limited");
        assert_eq!(error.code(), "provider_rate_limited");
    }

    #[tokio::test]
    async fn java_constraint_is_enforced() {
        let provider = simple_provider();
        let registry = registry(provider);
        let error = ResolveRequest::new(base_manifest())
            .with_java(17)
            .resolve_with(&registry)
            .await
            .expect_err("java");
        match error {
            ResolutionError::Conflicts(report) => {
                assert!(report.codes().any(|code| code == "java_incompatible"));
            }
            other => panic!("unexpected error: {other:?}"),
        }

        let pack = ResolveRequest::new(base_manifest())
            .with_java(21)
            .resolve_with(&registry)
            .await
            .expect("resolve");
        assert_eq!(pack.artifacts.len(), 1);
    }

    #[tokio::test]
    async fn lock_mode_rejects_floating_versions() {
        let provider = simple_provider();
        let registry = registry(provider);
        let mut manifest = base_manifest();
        manifest.dependencies[0].version =
            Some(pack_core::VersionConstraint::parse("latest").expect("constraint"));
        let error = ResolveRequest::new(manifest)
            .with_mode(ResolveMode::Lock)
            .resolve_with(&registry)
            .await
            .expect_err("floating");
        match error {
            ResolutionError::Conflicts(report) => {
                assert!(report.codes().any(|code| code == "floating_version"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn missing_provider_is_actionable() {
        let registry = ProviderRegistry::new();
        let error = ResolveRequest::new(base_manifest())
            .resolve_with(&registry)
            .await
            .expect_err("missing provider");
        assert_eq!(error.code(), "missing_provider");
    }

    #[tokio::test]
    async fn pin_from_lock_selects_the_previous_release() {
        let mut provider = MemoryProvider::new("modrinth");
        provider.add_project(project("modrinth", "alpha", "Alpha"));
        for (id, number) in [("alpha-v1", "1.0.0"), ("alpha-v2", "2.0.0")] {
            provider.add_version(
                "alpha",
                version(
                    "modrinth",
                    "alpha",
                    id,
                    number,
                    pack_core::ReleaseChannel::Stable,
                    "1.21.1",
                    LoaderType::Fabric,
                ),
            );
            provider.add_file(
                id,
                file(
                    "modrinth",
                    "alpha",
                    id,
                    number,
                    &format!("{id}-f"),
                    "alpha.jar",
                    10,
                    &sha(if id.ends_with('1') { 1 } else { 2 }),
                    true,
                ),
            );
        }
        let registry = registry(provider);
        let pack = ResolveRequest::new(base_manifest())
            .resolve_with(&registry)
            .await
            .expect("resolve");
        let lock = pack_lock_from(&pack);
        let pins = PinSet::from_lock(&lock);
        let pinned = ResolveRequest::new(base_manifest())
            .with_pins(pins)
            .resolve_with(&registry)
            .await
            .expect("resolve");
        assert_eq!(pinned.artifacts[0].provenance.version_id, "alpha-v2");
    }

    fn pack_lock_from(pack: &ResolvedPack) -> pack_core::PackLock {
        let (runtime, artifacts, overrides) = pack.lock_parts();
        pack_core::PackLock {
            schema_version: 1,
            stage: pack_core::LockStage::Final,
            pack: pack_core::LockedPack {
                id: pack_core::PackId::new("com.example.pack").expect("id"),
                version: semver::Version::new(1, 0, 0),
            },
            runtime,
            artifacts,
            overrides,
            release: None,
        }
    }

    #[tokio::test]
    async fn channel_policy_prefers_stable_over_newer_beta() {
        let mut provider = simple_provider();
        provider.add_version(
            "alpha",
            version(
                "modrinth",
                "alpha",
                "alpha-beta",
                "9.0.0",
                pack_core::ReleaseChannel::Beta,
                "1.21.1",
                LoaderType::Fabric,
            ),
        );
        provider.add_file(
            "alpha-beta",
            file(
                "modrinth",
                "alpha",
                "alpha-beta",
                "9.0.0",
                "alpha-bf",
                "alpha.jar",
                10,
                &sha(9),
                true,
            ),
        );
        let registry = registry(provider);
        let pack = ResolveRequest::new(base_manifest())
            .with_channel(ChannelPolicy::at_least(pack_core::ReleaseChannel::Beta))
            .resolve_with(&registry)
            .await
            .expect("resolve");
        assert_eq!(pack.artifacts[0].provenance.version_id, "alpha-v1");
    }

    #[test]
    fn id_synthesis_is_deterministic() {
        let mut used = BTreeSet::new();
        assert_eq!(unique_id("AANobbMI", &mut used), "aanobbmi");
        assert_eq!(unique_id("AANobbMI", &mut used), "aanobbmi-2");
        assert_eq!(unique_id("AANobbMI", &mut used), "aanobbmi-3");
    }

    #[test]
    fn satisfaction_handles_semver_exact_and_opaque() {
        let base = version(
            "modrinth",
            "alpha",
            "v",
            "1.2.3",
            pack_core::ReleaseChannel::Stable,
            "1.21.1",
            LoaderType::Fabric,
        );
        let exact = ConstraintRecord {
            requester: "root".into(),
            relation: DependencyRelation::Required,
            constraint: Some(pack_core::VersionConstraint::parse("=1.2.3").expect("constraint")),
            version_id: None,
        };
        assert_eq!(candidate_satisfaction(&base, &exact), Satisfaction::Yes);
        let range = ConstraintRecord {
            constraint: Some(pack_core::VersionConstraint::parse("^1.0.0").expect("constraint")),
            ..exact.clone()
        };
        assert_eq!(candidate_satisfaction(&base, &range), Satisfaction::Yes);
        let opaque = ConstraintRecord {
            constraint: Some(
                pack_core::VersionConstraint::parse("mc1.21.1-build").expect("constraint"),
            ),
            ..exact
        };
        assert_eq!(
            candidate_satisfaction(&base, &opaque),
            Satisfaction::Unknown
        );
    }

    #[test]
    fn dependency_kind_defaults_to_mod_edges() {
        assert_eq!(DependencyKind::Mod.as_artifact_kind(), ArtifactKind::Mod);
        assert!(Side::Both.applies_to(Environment::Client));
    }
}
