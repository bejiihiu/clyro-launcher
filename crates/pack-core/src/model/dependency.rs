//! Declared dependencies of a pack.
//!
//! A dependency is an intent: "this pack needs sodium from Modrinth in the
//! `mods/sodium.jar` slot", or "this config comes from the repository". It is not a
//! fetched file. The resolver turns intents into locked artifacts; if a version
//! cannot be pinned, the dependency stays out of the lock instead of smuggling
//! `latest` into it.

use std::fmt;
use std::str::FromStr;

use semver::{Comparator, Op, Version, VersionReq};
use serde::{Deserialize, Serialize};

use crate::error::PackError;
use crate::model::artifact::ArtifactKind;
use crate::model::hashes::ArtifactHashes;
use crate::model::ids::DependencyId;
use crate::model::side::Side;

/// Longest accepted provider version string.
const MAX_PROVIDER_VERSION_LEN: usize = 200;

/// What a dependency declares.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DependencyKind {
    /// A mod jar.
    Mod,
    /// A loose file.
    File,
    /// A resource pack.
    #[serde(rename = "resourcepack")]
    ResourcePack,
    /// A shader pack.
    #[serde(rename = "shaderpack")]
    ShaderPack,
    /// A data pack.
    Datapack,
    /// A configuration file.
    Config,
    /// Anything else.
    Other,
}

impl DependencyKind {
    /// Wire token.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mod => "mod",
            Self::File => "file",
            Self::ResourcePack => "resourcepack",
            Self::ShaderPack => "shaderpack",
            Self::Datapack => "datapack",
            Self::Config => "config",
            Self::Other => "other",
        }
    }

    /// Every known dependency kind.
    pub const ALL: &'static [Self] = &[
        Self::Mod,
        Self::File,
        Self::ResourcePack,
        Self::ShaderPack,
        Self::Datapack,
        Self::Config,
        Self::Other,
    ];

    /// Kind of the artifact this dependency resolves to.
    pub const fn as_artifact_kind(self) -> ArtifactKind {
        match self {
            Self::Mod => ArtifactKind::Mod,
            Self::File => ArtifactKind::File,
            Self::ResourcePack => ArtifactKind::ResourcePack,
            Self::ShaderPack => ArtifactKind::ShaderPack,
            Self::Datapack => ArtifactKind::Datapack,
            Self::Config => ArtifactKind::Config,
            Self::Other => ArtifactKind::Other,
        }
    }
}

impl FromStr for DependencyKind {
    type Err = PackError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|kind| kind.as_str() == value)
            .ok_or_else(|| PackError::UnknownRequiredFeature {
                feature: format!("dependency.type={value}"),
            })
    }
}

impl fmt::Display for DependencyKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// First-party content catalogs with stable ids.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ContentProvider {
    /// Modrinth.
    Modrinth,
    /// CurseForge.
    CurseForge,
}

impl ContentProvider {
    /// Wire token.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Modrinth => "modrinth",
            Self::CurseForge => "curseforge",
        }
    }
}

impl FromStr for ContentProvider {
    type Err = PackError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "modrinth" => Ok(Self::Modrinth),
            "curseforge" => Ok(Self::CurseForge),
            other => Err(PackError::UnknownRequiredFeature {
                feature: format!("dependency.provider={other}"),
            }),
        }
    }
}

/// Where a dependency is expected to be resolved from, with the parameters that
/// origin needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DependencyOrigin {
    /// A first-party catalog project.
    Provider {
        /// Catalog.
        provider: ContentProvider,
        /// Project id or slug.
        project_id: String,
    },
    /// A file that lives in the pack repository.
    Repository {
        /// Repository-relative path.
        path: String,
    },
    /// A plain HTTPS URL.
    Direct {
        /// Absolute URL.
        url: String,
    },
    /// A file in a git repository.
    Git {
        /// Repository URL or local path.
        repository: String,
        /// Optional commit pin; the resolver must pin one before locking.
        commit: Option<String>,
        /// Repository-relative path.
        path: String,
    },
    /// An object in the configured artifact store.
    ArtifactStore {
        /// Store name, never a credential.
        store: String,
        /// Object key.
        object: String,
    },
    /// A file shipped inside the pack archive.
    Embedded {
        /// Archive-relative path.
        path: String,
    },
}

impl DependencyOrigin {
    /// Wire token that identifies the origin family.
    pub const fn kind_tag(&self) -> &'static str {
        match self {
            Self::Provider { provider, .. } => provider.as_str(),
            Self::Repository { .. } => "repository",
            Self::Direct { .. } => "direct",
            Self::Git { .. } => "git",
            Self::ArtifactStore { .. } => "artifact_store",
            Self::Embedded { .. } => "embedded",
        }
    }

    fn provider(&self) -> Option<ContentProvider> {
        match self {
            Self::Provider { provider, .. } => Some(*provider),
            _ => None,
        }
    }

    fn source_tag(&self) -> Option<&'static str> {
        match self {
            Self::Provider { .. } => None,
            other => Some(other.kind_tag()),
        }
    }
}

/// How badly the pack needs a dependency.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DependencyRelation {
    /// Missing it breaks the pack.
    Required,
    /// Nice to have; the user can skip it.
    Optional,
    /// Cannot be installed together with this pack.
    Incompatible,
}

/// A version constraint kept in its original form when the provider owns the
/// syntax.
///
/// Anything the `semver` crate accepts is treated as semver. Everything else is an
/// opaque provider range (`1.20.1-0.5.11`, `mc1.21`, a Modrinth version id, ...)
/// and is never reinterpreted here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionConstraint {
    raw: String,
    semver: Option<VersionReq>,
}

impl VersionConstraint {
    /// Parses a constraint.
    pub fn parse(raw: impl Into<String>) -> Result<Self, PackError> {
        let raw = raw.into();
        let invalid = || PackError::InvalidVersionConstraint {
            field: "dependency.version",
            value: raw.clone(),
        };
        if raw.is_empty() || raw.len() > MAX_PROVIDER_VERSION_LEN {
            return Err(invalid());
        }
        if raw.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
            return Err(invalid());
        }
        let semver = VersionReq::parse(&raw).ok();
        Ok(Self { raw, semver })
    }

    /// Pins an exact version, written as `=x.y.z`.
    pub fn exact(version: &Version) -> Self {
        Self {
            raw: format!("={version}"),
            semver: Some(VersionReq {
                comparators: vec![Comparator {
                    op: Op::Exact,
                    major: version.major,
                    minor: Some(version.minor),
                    patch: Some(version.patch),
                    pre: version.pre.clone(),
                }],
            }),
        }
    }

    /// The constraint exactly as the document wrote it.
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// True when the provider syntax is not semver and only the provider can
    /// interpret it.
    pub fn is_provider_range(&self) -> bool {
        self.semver.is_none()
    }

    /// True when the constraint pins one exact semver version.
    pub fn is_exact(&self) -> bool {
        self.semver.as_ref().is_some_and(|req| {
            req.comparators.len() == 1
                && req.comparators[0].op == Op::Exact
                && req.comparators[0].minor.is_some()
                && req.comparators[0].patch.is_some()
        })
    }

    /// Whether a resolved version satisfies a semver constraint. Provider ranges
    /// always return `false`: only the provider can answer.
    pub fn matches(&self, version: &Version) -> bool {
        self.semver.as_ref().is_some_and(|req| req.matches(version))
    }
}

impl fmt::Display for VersionConstraint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.raw)
    }
}

impl Serialize for VersionConstraint {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.raw)
    }
}

impl<'de> Deserialize<'de> for VersionConstraint {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(raw).map_err(serde::de::Error::custom)
    }
}

/// One declared dependency.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "DependencyWire", into = "DependencyWire")]
pub struct Dependency {
    /// Stable id inside this pack.
    pub id: DependencyId,
    /// What to install.
    pub kind: DependencyKind,
    /// Where to resolve it from.
    pub origin: DependencyOrigin,
    /// Requested version or range, only meaningful for provider projects.
    pub version: Option<VersionConstraint>,
    /// Instance-relative destination. Empty for conflict declarations.
    pub target: String,
    /// Environment applicability.
    pub side: Side,
    /// Required, optional or incompatible.
    pub relation: DependencyRelation,
    /// Size the pack author already knows for the resolved file.
    ///
    /// This is a hint for a source whose provider cannot report a size on its own
    /// (a remote artifact-store object, a direct URL). It is never invented and a
    /// provider only uses it to fill the final [`crate::Artifact`].
    pub size: Option<u64>,
    /// Hashes the pack author already knows for the resolved file.
    ///
    /// A provider preserves them verbatim and may use them to verify the bytes. It
    /// never replaces them with a computed digest: SHA-256 identity is written at
    /// download time.
    pub hashes: ArtifactHashes,
}

impl Dependency {
    /// Whether the pack can be installed without it.
    pub const fn is_required(&self) -> bool {
        matches!(self.relation, DependencyRelation::Required)
    }

    /// Whether it is a conflict declaration rather than content.
    pub const fn is_incompatible(&self) -> bool {
        matches!(self.relation, DependencyRelation::Incompatible)
    }
}

/// Wire form. Keeps `provider`/`source` and `required`/`relation` as separate
/// spellings because both appear in real pack files, then folds them into the
/// canonical model.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct DependencyWire {
    id: DependencyId,
    #[serde(rename = "type")]
    kind: DependencyKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider: Option<ContentProvider>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<DependencySourceTag>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<VersionConstraint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repository: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    store: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    object: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    side: Option<Side>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    required: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    relation: Option<DependencyRelation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    size: Option<u64>,
    #[serde(default, skip_serializing_if = "ArtifactHashes::is_empty")]
    hashes: ArtifactHashes,
}

/// Non-catalog origin tags on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum DependencySourceTag {
    Repository,
    Direct,
    Git,
    ArtifactStore,
    Embedded,
}

fn invalid(detail: String) -> PackError {
    PackError::InvalidManifest { detail }
}

impl TryFrom<DependencyWire> for Dependency {
    type Error = PackError;

    fn try_from(wire: DependencyWire) -> Result<Self, Self::Error> {
        let DependencyWire {
            id,
            kind,
            provider,
            source,
            project_id,
            version,
            path,
            url,
            repository,
            commit,
            store,
            object,
            target,
            side,
            required,
            relation,
            size,
            hashes,
        } = wire;

        let has_path = path.is_some();
        let has_url = url.is_some();
        let has_repository = repository.is_some();
        let has_commit = commit.is_some();
        let has_store = store.is_some();
        let has_object = object.is_some();

        let origin = match (provider, source) {
            (Some(provider), None) => {
                let project_id = project_id.ok_or_else(|| {
                    invalid(format!(
                        "dependency `{id}` needs a `project_id` for its provider"
                    ))
                })?;
                DependencyOrigin::Provider {
                    provider,
                    project_id,
                }
            }
            (None, Some(source)) => {
                if project_id.is_some() {
                    return Err(invalid(format!(
                        "dependency `{id}` sets `project_id` without a provider"
                    )));
                }
                match source {
                    DependencySourceTag::Repository => DependencyOrigin::Repository {
                        path: path
                            .ok_or_else(|| invalid(format!("dependency `{id}` needs a `path`")))?,
                    },
                    DependencySourceTag::Direct => DependencyOrigin::Direct {
                        url: url
                            .ok_or_else(|| invalid(format!("dependency `{id}` needs a `url`")))?,
                    },
                    DependencySourceTag::Git => DependencyOrigin::Git {
                        repository: repository.ok_or_else(|| {
                            invalid(format!("dependency `{id}` needs a `repository`"))
                        })?,
                        commit,
                        path: path
                            .ok_or_else(|| invalid(format!("dependency `{id}` needs a `path`")))?,
                    },
                    DependencySourceTag::ArtifactStore => DependencyOrigin::ArtifactStore {
                        store: store
                            .ok_or_else(|| invalid(format!("dependency `{id}` needs a `store`")))?,
                        object: object.ok_or_else(|| {
                            invalid(format!("dependency `{id}` needs an `object`"))
                        })?,
                    },
                    DependencySourceTag::Embedded => DependencyOrigin::Embedded {
                        path: path
                            .ok_or_else(|| invalid(format!("dependency `{id}` needs a `path`")))?,
                    },
                }
            }
            (Some(_), Some(_)) => {
                return Err(invalid(format!(
                    "dependency `{id}` sets both provider and source"
                )));
            }
            (None, None) => {
                return Err(invalid(format!(
                    "dependency `{id}` sets neither provider nor source"
                )));
            }
        };

        if version.is_some() && !matches!(origin, DependencyOrigin::Provider { .. }) {
            return Err(invalid(format!(
                "dependency `{id}` sets `version` outside a provider origin"
            )));
        }

        // each origin family consumes a fixed set of parameters; a parameter that
        // belongs to another family is a typo, not an extension point
        let allowed = match &origin {
            DependencyOrigin::Provider { .. } => (false, false, false, false, false, false),
            DependencyOrigin::Repository { .. } => (true, false, false, false, false, false),
            DependencyOrigin::Direct { .. } => (false, true, false, false, false, false),
            DependencyOrigin::Git { .. } => (true, false, true, true, false, false),
            DependencyOrigin::ArtifactStore { .. } => (false, false, false, false, true, true),
            DependencyOrigin::Embedded { .. } => (true, false, false, false, false, false),
        };
        for (field, present, allowed) in [
            ("path", has_path, allowed.0),
            ("url", has_url, allowed.1),
            ("repository", has_repository, allowed.2),
            ("commit", has_commit, allowed.3),
            ("store", has_store, allowed.4),
            ("object", has_object, allowed.5),
        ] {
            if present && !allowed {
                return Err(invalid(format!(
                    "dependency `{id}` sets `{field}` which the `{}` origin does not use",
                    origin.kind_tag()
                )));
            }
        }

        let relation = match (required, relation) {
            (_, Some(relation)) => {
                if let Some(required) = required {
                    let agrees = match relation {
                        DependencyRelation::Required => required,
                        DependencyRelation::Optional => !required,
                        DependencyRelation::Incompatible => false,
                    };
                    if !agrees {
                        return Err(PackError::DependencyConflict {
                            id: id.to_string(),
                            detail: "required flag contradicts relation".to_owned(),
                        });
                    }
                }
                relation
            }
            (Some(required), None) => required_relation(required),
            (None, None) => DependencyRelation::Required,
        };

        let side = match (side, relation) {
            (Some(side), _) => side,
            (None, DependencyRelation::Incompatible) => Side::Both,
            (None, _) => {
                return Err(invalid(format!("dependency `{id}` is missing `side`")));
            }
        };

        Ok(Self {
            id,
            kind,
            origin,
            version,
            target,
            side,
            relation,
            size,
            hashes,
        })
    }
}

fn required_relation(required: bool) -> DependencyRelation {
    if required {
        DependencyRelation::Required
    } else {
        DependencyRelation::Optional
    }
}

impl From<Dependency> for DependencyWire {
    fn from(dependency: Dependency) -> Self {
        let provider = dependency.origin.provider();
        let source = dependency.origin.source_tag().map(|tag| match tag {
            "repository" => DependencySourceTag::Repository,
            "direct" => DependencySourceTag::Direct,
            "git" => DependencySourceTag::Git,
            "artifact_store" => DependencySourceTag::ArtifactStore,
            _ => DependencySourceTag::Embedded,
        });
        let (project_id, path, url, repository, commit, store, object) = match &dependency.origin {
            DependencyOrigin::Provider { project_id, .. } => {
                (Some(project_id.clone()), None, None, None, None, None, None)
            }
            DependencyOrigin::Repository { path } => {
                (None, Some(path.clone()), None, None, None, None, None)
            }
            DependencyOrigin::Direct { url } => {
                (None, None, Some(url.clone()), None, None, None, None)
            }
            DependencyOrigin::Git {
                repository,
                commit,
                path,
            } => (
                None,
                Some(path.clone()),
                None,
                Some(repository.clone()),
                commit.clone(),
                None,
                None,
            ),
            DependencyOrigin::ArtifactStore { store, object } => (
                None,
                None,
                None,
                None,
                None,
                Some(store.clone()),
                Some(object.clone()),
            ),
            DependencyOrigin::Embedded { path } => {
                (None, Some(path.clone()), None, None, None, None, None)
            }
        };
        let (required, relation) = match dependency.relation {
            DependencyRelation::Required => (Some(true), None),
            DependencyRelation::Optional => (Some(false), None),
            DependencyRelation::Incompatible => (None, Some(DependencyRelation::Incompatible)),
        };
        let side = if dependency.is_incompatible() {
            None
        } else {
            Some(dependency.side)
        };
        Self {
            id: dependency.id,
            kind: dependency.kind,
            provider,
            source,
            project_id,
            version: dependency.version,
            path,
            url,
            repository,
            commit,
            store,
            object,
            target: dependency.target,
            side,
            required,
            relation,
            size: dependency.size,
            hashes: dependency.hashes,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wire(required: Option<bool>, relation: Option<DependencyRelation>) -> DependencyWire {
        DependencyWire {
            id: "sodium".parse().expect("id"),
            kind: DependencyKind::Mod,
            provider: Some(ContentProvider::Modrinth),
            source: None,
            project_id: Some("AANobbMI".to_owned()),
            version: Some(VersionConstraint::parse(">=0.5.11").expect("constraint")),
            path: None,
            url: None,
            repository: None,
            commit: None,
            store: None,
            object: None,
            target: "mods/sodium.jar".to_owned(),
            side: Some(Side::Client),
            required,
            relation,
            size: None,
            hashes: ArtifactHashes::default(),
        }
    }

    #[test]
    fn required_flag_becomes_relation() {
        let dependency = Dependency::try_from(wire(Some(false), None)).expect("valid");
        assert_eq!(dependency.relation, DependencyRelation::Optional);
        assert!(!dependency.is_required());
    }

    #[test]
    fn relation_and_flag_must_agree() {
        let error = Dependency::try_from(wire(Some(true), Some(DependencyRelation::Optional)))
            .expect_err("conflict");
        assert_eq!(error.code(), "dependency_conflict");
    }

    #[test]
    fn incompatible_serializes_as_relation() {
        let dependency = Dependency::try_from(wire(None, Some(DependencyRelation::Incompatible)))
            .expect("valid");
        let value = toml::Value::try_from(&dependency).expect("serialize");
        assert_eq!(
            value.get("relation").and_then(|v| v.as_str()),
            Some("incompatible")
        );
        assert!(value.get("required").is_none());
    }

    #[test]
    fn versions_split_between_semver_and_provider_syntax() {
        let caret = VersionConstraint::parse("^1.2.0").expect("semver");
        assert!(!caret.is_provider_range());
        assert!(caret.matches(&Version::new(1, 5, 0)));
        assert!(!caret.matches(&Version::new(2, 0, 0)));

        let provider = VersionConstraint::parse("mc1.21.1-0.5.11").expect("provider");
        assert!(provider.is_provider_range());
        assert!(!provider.matches(&Version::new(1, 21, 1)));

        let exact = VersionConstraint::exact(&Version::new(1, 2, 3));
        assert!(exact.is_exact());
        assert_eq!(exact.as_str(), "=1.2.3");
    }

    #[test]
    fn whitespace_in_constraints_is_rejected() {
        assert!(VersionConstraint::parse(">= 1.2").is_err());
        assert!(VersionConstraint::parse("").is_err());
    }

    #[test]
    fn size_and_hashes_survive_the_wire() {
        let mut value = wire(Some(true), None);
        value.size = Some(42);
        value.hashes = ArtifactHashes {
            sha1: Some("a".repeat(40)),
            ..ArtifactHashes::default()
        };
        let dependency = Dependency::try_from(value).expect("valid");
        assert_eq!(dependency.size, Some(42));

        let back = DependencyWire::from(dependency);
        assert_eq!(back.size, Some(42));
        assert_eq!(back.hashes.sha1.as_deref(), Some("a".repeat(40).as_str()));
    }

    #[test]
    fn toml_roundtrips_size_and_hashes() {
        let mut value = wire(Some(true), None);
        value.size = Some(123);
        value.hashes = ArtifactHashes {
            sha1: Some("a".repeat(40)),
            ..ArtifactHashes::default()
        };
        let dependency = Dependency::try_from(value).expect("valid");
        let text = toml::to_string(&dependency).expect("serialize toml");
        let back: Dependency = toml::from_str(&text).expect("parse toml");
        assert_eq!(back.size, Some(123));
        assert_eq!(back.hashes.sha1.as_deref(), Some("a".repeat(40).as_str()));
    }

    #[test]
    fn both_origin_spellings_fail() {
        let mut value = wire(Some(true), None);
        value.source = Some(DependencySourceTag::Repository);
        value.path = Some("config/x.json".to_owned());
        let error = Dependency::try_from(value).expect_err("ambiguous");
        assert_eq!(error.code(), "invalid_manifest");
    }

    #[test]
    fn repository_origin_needs_a_path_and_no_project_id() {
        let mut value = wire(Some(true), None);
        value.provider = None;
        value.project_id = None;
        value.version = None;
        value.source = Some(DependencySourceTag::Repository);
        let error = Dependency::try_from(value.clone()).expect_err("missing path");
        assert_eq!(error.code(), "invalid_manifest");

        value.path = Some("config/x.json".to_owned());
        let dependency = Dependency::try_from(value).expect("valid");
        assert_eq!(dependency.origin.kind_tag(), "repository");
        assert_eq!(dependency.version, None);
    }
}
