//! What the caller asks the resolver to do.
//!
//! A request is a validated manifest plus the decisions the manifest cannot make:
//! which environment is being installed, how stable a version may be, whether
//! optional content is wanted, which exact versions the user pinned, and whether
//! the result must be lock-ready.

use std::collections::BTreeMap;

use pack_core::{
    ArtifactSource, DependencyId, DependencyRelation, Environment, OverrideSet, PackLock,
    PackManifest, Side,
};
use serde::{Deserialize, Serialize};

use crate::constraint::{RuntimeTarget, is_floating_token};
use crate::error::ResolutionError;
use crate::output::ResolvedPack;
use crate::provider::ProviderRegistry;

/// Whether optional dependencies are installed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OptionalPolicy {
    /// Optional content stays out unless it is a root dependency or pinned.
    #[default]
    Exclude,
    /// Optional content is installed when a compatible candidate exists.
    Include,
}

impl OptionalPolicy {
    /// Whether content with `relation` should be included.
    pub const fn allows(self, relation: DependencyRelation) -> bool {
        match relation {
            DependencyRelation::Required => true,
            DependencyRelation::Optional => matches!(self, Self::Include),
            DependencyRelation::Incompatible => false,
        }
    }
}

/// How strict the result must be.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolveMode {
    /// Interactive resolution: an unresolved optional branch may be skipped and a
    /// missing SHA-256 is a warning.
    #[default]
    Preview,
    /// The result is going into `pack.lock.json`: floating tokens are hard
    /// conflicts. The provider may still lack SHA-256, so the result can be a
    /// draft lock; [`crate::ResolvedPack::lock_stage`] says which.
    Lock,
}

impl ResolveMode {
    /// True for [`ResolveMode::Lock`].
    pub const fn is_lock(self) -> bool {
        matches!(self, Self::Lock)
    }
}

/// Exact version/file selection for one dependency or artifact id.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionPin {
    /// Use this provider project id when matching. Filled from a lock so a pin
    /// still matches even when the resolver synthesized a different artifact id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// Use this exact provider version id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_id: Option<String>,
    /// Use this exact human version string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_number: Option<String>,
    /// Use this exact provider file id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_id: Option<String>,
    /// Use the file with this SHA-256.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

impl VersionPin {
    /// Pin to one provider version id.
    pub fn exact(version_id: impl Into<String>) -> Self {
        Self {
            version_id: Some(version_id.into()),
            ..Self::default()
        }
    }

    /// True when the pin carries no selector at all.
    pub fn is_empty(&self) -> bool {
        self.project_id.is_none()
            && self.version_id.is_none()
            && self.version_number.is_none()
            && self.file_id.is_none()
            && self.sha256.is_none()
    }

    /// Human description used in conflicts.
    pub fn describe(&self) -> String {
        if let Some(version_id) = &self.version_id {
            return format!("version {version_id}");
        }
        if let Some(number) = &self.version_number {
            return format!("version {number}");
        }
        if let Some(file_id) = &self.file_id {
            return format!("file {file_id}");
        }
        if let Some(sha256) = &self.sha256 {
            return format!("sha256 {sha256}");
        }
        "empty pin".to_owned()
    }
}

/// Pins keyed by artifact or dependency id.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinSet {
    pins: BTreeMap<String, VersionPin>,
}

impl PinSet {
    /// Empty set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds or replaces one pin.
    pub fn insert(&mut self, key: impl Into<String>, pin: VersionPin) -> Option<VersionPin> {
        self.pins.insert(key.into(), pin)
    }

    /// Look up by exact key.
    pub fn get(&self, key: &str) -> Option<&VersionPin> {
        self.pins.get(key)
    }

    /// Find a pin by artifact id first, then by provider project id.
    pub fn find_for(&self, artifact_id: Option<&str>, project_id: &str) -> Option<&VersionPin> {
        if let Some(id) = artifact_id
            && let Some(pin) = self.pins.get(id)
        {
            return Some(pin);
        }
        self.pins
            .values()
            .find(|pin| pin.project_id.as_deref() == Some(project_id))
    }

    /// True when nothing is pinned.
    pub fn is_empty(&self) -> bool {
        self.pins.is_empty()
    }

    /// Number of pins.
    pub fn len(&self) -> usize {
        self.pins.len()
    }

    /// Iterate over `(key, pin)`.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &VersionPin)> {
        self.pins.iter().map(|(key, pin)| (key.as_str(), pin))
    }

    /// Reuse the exact selections of an existing lock.
    ///
    /// Version ids, file ids, version numbers and SHA-256 all become pins. This is
    /// how a rollback or an update reuses the previous release instead of floating
    /// to the newest compatible version.
    pub fn from_lock(lock: &PackLock) -> Self {
        let mut pins = Self::default();
        for artifact in &lock.artifacts {
            let (project_id, version_id, file_id) = match &artifact.source {
                ArtifactSource::Modrinth {
                    project_id,
                    version_id,
                    file_id,
                } => (
                    Some(project_id.clone()),
                    Some(version_id.clone()),
                    Some(file_id.clone()),
                ),
                ArtifactSource::CurseForge {
                    project_id,
                    file_id,
                } => (
                    Some(project_id.to_string()),
                    None,
                    Some(file_id.to_string()),
                ),
                _ => (None, None, None),
            };
            pins.insert(
                artifact.id.to_string(),
                VersionPin {
                    project_id,
                    version_id,
                    version_number: artifact
                        .metadata
                        .as_ref()
                        .and_then(|metadata| metadata.provider_version.clone()),
                    file_id,
                    sha256: artifact.hashes.sha256.clone(),
                },
            );
        }
        pins
    }
}

/// Everything the resolver needs for one run.
#[derive(Clone, Debug)]
pub struct ResolveRequest {
    /// Manifest to resolve. Validated by [`ResolveRequest::validate`].
    pub manifest: PackManifest,
    /// Environment being installed.
    pub environment: Environment,
    /// Java major available to the launcher, when known.
    pub available_java: Option<u32>,
    /// Stability floor.
    pub channel: crate::constraint::ChannelPolicy,
    /// Optional-dependency policy.
    pub optional: OptionalPolicy,
    /// Explicit version/file pins.
    pub pins: PinSet,
    /// Preview or lock.
    pub mode: ResolveMode,
    /// Pre-scanned override files to carry into the lock.
    pub overrides: OverrideSet,
}

impl ResolveRequest {
    /// A stable, client-side preview request with no pins.
    pub fn new(manifest: PackManifest) -> Self {
        Self {
            manifest,
            environment: Environment::Client,
            available_java: None,
            channel: crate::constraint::ChannelPolicy::stable(),
            optional: OptionalPolicy::Exclude,
            pins: PinSet::new(),
            mode: ResolveMode::Preview,
            overrides: OverrideSet::default(),
        }
    }

    /// Selects the environment.
    pub fn with_environment(mut self, environment: Environment) -> Self {
        self.environment = environment;
        self
    }

    /// Declares which Java major is available.
    pub fn with_java(mut self, major: u32) -> Self {
        self.available_java = Some(major);
        self
    }

    /// Uses the given channel floor.
    pub fn with_channel(mut self, channel: crate::constraint::ChannelPolicy) -> Self {
        self.channel = channel;
        self
    }

    /// Includes or excludes optional content.
    pub fn with_optional(mut self, optional: OptionalPolicy) -> Self {
        self.optional = optional;
        self
    }

    /// Attaches explicit pins.
    pub fn with_pins(mut self, pins: PinSet) -> Self {
        self.pins = pins;
        self
    }

    /// Switches between preview and lock.
    pub fn with_mode(mut self, mode: ResolveMode) -> Self {
        self.mode = mode;
        self
    }

    /// Carries pre-scanned overrides into the result.
    pub fn with_overrides(mut self, overrides: OverrideSet) -> Self {
        self.overrides = overrides;
        self
    }

    /// Runtime target derived from the manifest.
    pub fn runtime_target(&self) -> RuntimeTarget {
        RuntimeTarget::from_manifest(&self.manifest)
    }

    /// Validates the manifest and the request's own invariants.
    pub fn validate(&self) -> Result<(), ResolutionError> {
        pack_core::validation::validate_manifest(&self.manifest)
            .map_err(ResolutionError::manifest)?;
        pack_core::schema::SupportedCapabilities::current()
            .require_manifest(&self.manifest)
            .map_err(ResolutionError::manifest)?;
        if let Some(java) = self.available_java
            && !(8..=64).contains(&java)
        {
            return Err(ResolutionError::InvalidRequest {
                detail: format!("available Java major {java} is outside 8..=64"),
            });
        }
        Ok(())
    }

    /// Floating constraints that a lock pass must reject.
    pub(crate) fn floating_dependencies(&self) -> Vec<(DependencyId, String)> {
        self.manifest
            .dependencies
            .iter()
            .filter_map(|dependency| {
                let constraint = dependency.version.as_ref()?;
                is_floating_token(constraint.as_str())
                    .then(|| (dependency.id.clone(), constraint.as_str().to_owned()))
            })
            .collect()
    }

    /// Runs the resolver against `registry`.
    pub async fn resolve_with(
        &self,
        registry: &ProviderRegistry,
    ) -> Result<ResolvedPack, ResolutionError> {
        crate::resolve::resolve(registry, self).await
    }
}

/// Side used for a dependency that did not declare one.
pub(crate) fn inherited_side(parent: Side) -> Side {
    match parent {
        Side::Optional(_) => Side::Both,
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pack_core::{
        Artifact, ArtifactHashes, ArtifactId, ArtifactKind, Dependency, DependencyKind,
        DependencyOrigin, GameRef, LoaderRef, LoaderType, LockedPack, LockedRuntime, PackId,
        ReleaseChannel, VersionConstraint,
    };
    use semver::Version;

    fn manifest() -> PackManifest {
        PackManifest {
            schema_version: 1,
            id: PackId::new("com.example.pack").expect("id"),
            name: "Example".into(),
            version: Version::new(1, 0, 0),
            summary: None,
            description: None,
            authors: Vec::new(),
            license: None,
            links: pack_core::Links::default(),
            game: GameRef::minecraft("1.21.1"),
            loader: Some(LoaderRef::new(LoaderType::Fabric, "0.16.9")),
            java: Some(pack_core::JavaRequirement::exact(21)),
            distribution: pack_core::Distribution::default(),
            requires: Vec::new(),
            dependencies: Vec::new(),
            overrides: pack_core::OverrideLayout::default(),
            icon: None,
            screenshots: Vec::new(),
        }
    }

    #[test]
    fn optional_policy_is_explicit() {
        assert!(OptionalPolicy::Exclude.allows(DependencyRelation::Required));
        assert!(!OptionalPolicy::Exclude.allows(DependencyRelation::Optional));
        assert!(OptionalPolicy::Include.allows(DependencyRelation::Optional));
        assert!(!OptionalPolicy::Include.allows(DependencyRelation::Incompatible));
    }

    #[test]
    fn pins_match_by_artifact_then_project() {
        let mut pins = PinSet::new();
        pins.insert(
            "sodium",
            VersionPin {
                project_id: Some("AANobbMI".into()),
                version_id: Some("v1".into()),
                ..VersionPin::default()
            },
        );
        assert!(pins.find_for(Some("sodium"), "other").is_some());
        assert!(pins.find_for(Some("unknown"), "AANobbMI").is_some());
        assert!(pins.find_for(Some("unknown"), "missing").is_none());
    }

    #[test]
    fn lock_pins_keep_source_identity() {
        let lock = PackLock {
            schema_version: 1,
            stage: pack_core::LockStage::Final,
            pack: LockedPack {
                id: PackId::new("com.example.pack").expect("id"),
                version: Version::new(1, 0, 0),
            },
            runtime: LockedRuntime {
                game: GameRef::minecraft("1.21.1"),
                loader: None,
                java: None,
            },
            artifacts: vec![Artifact {
                id: ArtifactId::new("sodium").expect("id"),
                kind: ArtifactKind::Mod,
                target: "mods/sodium.jar".into(),
                side: Side::Both,
                required: true,
                size: 10,
                hashes: ArtifactHashes::from_sha256("a".repeat(64)),
                source: ArtifactSource::Modrinth {
                    project_id: "AANobbMI".into(),
                    version_id: "ver".into(),
                    file_id: "file".into(),
                },
                metadata: None,
            }],
            overrides: OverrideSet::default(),
            release: None,
        };
        let pins = PinSet::from_lock(&lock);
        let pin = pins.get("sodium").expect("pin");
        assert_eq!(pin.project_id.as_deref(), Some("AANobbMI"));
        assert_eq!(pin.version_id.as_deref(), Some("ver"));
        assert_eq!(pin.file_id.as_deref(), Some("file"));
        assert_eq!(pin.sha256.as_deref(), Some("a".repeat(64).as_str()));
    }

    #[test]
    fn floating_tokens_are_found_in_lock_mode() {
        let mut manifest = manifest();
        manifest.dependencies.push(Dependency {
            id: DependencyId::new("sodium").expect("id"),
            kind: DependencyKind::Mod,
            origin: DependencyOrigin::Provider {
                provider: pack_core::ContentProvider::Modrinth,
                project_id: "AANobbMI".into(),
            },
            version: Some(VersionConstraint::parse("latest").expect("constraint")),
            target: "mods/sodium.jar".into(),
            side: Side::Client,
            relation: DependencyRelation::Required,
            size: None,
            hashes: ArtifactHashes::default(),
        });
        let request = ResolveRequest::new(manifest);
        let floating = request.floating_dependencies();
        assert_eq!(floating.len(), 1);
        assert_eq!(floating[0].1, "latest");
    }

    #[test]
    fn request_validation_checks_java_range() {
        let request = ResolveRequest::new(manifest()).with_java(99);
        let error = request.validate().expect_err("bad java");
        assert_eq!(error.code(), "invalid_request");
        ResolveRequest::new(manifest())
            .with_java(21)
            .validate()
            .expect("valid");
    }

    #[test]
    fn unknown_required_capability_is_rejected() {
        let mut manifest = manifest();
        manifest.requires = vec!["teleporters".to_owned()];
        let error = ResolveRequest::new(manifest)
            .validate()
            .expect_err("unknown capability");
        assert_eq!(error.code(), "unknown_required_feature");
    }

    #[test]
    fn channel_default_is_stable() {
        assert_eq!(
            ResolveRequest::new(manifest()).channel.minimum(),
            &ReleaseChannel::Stable
        );
    }
}
