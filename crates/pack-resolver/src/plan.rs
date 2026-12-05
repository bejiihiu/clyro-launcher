//! Pre-download validation of a resolved pack.
//!
//! Resolution answers "which exact files"; planning answers "will these files fit,
//! collide, or be fetchable at all". It is pure, synchronous and returns a
//! structured report instead of a boolean so the install review can render each
//! problem next to the file it belongs to.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use launcher_utils::format_bytes;
use pack_core::{Environment, Side};
use serde::{Deserialize, Serialize};

use crate::output::ResolvedPack;
use crate::provider::{PROVIDER_EMBEDDED, provider_id_for_source};

/// Inputs that do not live in the resolved pack.
#[derive(Clone, Debug)]
pub struct PlanOptions {
    /// Environment being installed.
    pub environment: Environment,
    /// Free bytes on the target volume, when known.
    pub available_bytes: Option<u64>,
    /// Providers the launcher actually has registered.
    pub known_providers: Option<BTreeSet<String>>,
}

impl Default for PlanOptions {
    fn default() -> Self {
        Self {
            environment: Environment::Client,
            available_bytes: None,
            known_providers: None,
        }
    }
}

impl PlanOptions {
    /// Client plan with no disk figure.
    pub fn new(environment: Environment) -> Self {
        Self {
            environment,
            ..Self::default()
        }
    }

    /// Adds a disk-space budget.
    pub fn with_available_bytes(mut self, bytes: u64) -> Self {
        self.available_bytes = Some(bytes);
        self
    }

    /// Declares which providers are registered.
    pub fn with_known_providers(mut self, providers: impl IntoIterator<Item = String>) -> Self {
        self.known_providers = Some(providers.into_iter().collect());
        self
    }
}

/// Severity of a plan issue.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanSeverity {
    /// Blocks the install.
    Error,
    /// Worth showing but does not block.
    Warning,
}

impl PlanSeverity {
    /// Wire token.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
        }
    }
}

/// One pre-download finding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum PlanIssueKind {
    /// Two artifacts claim the same case-insensitive destination.
    DuplicateTarget {
        /// Destination as written.
        target: String,
        /// First artifact id.
        first: String,
        /// Second artifact id.
        second: String,
    },
    /// Two artifacts share an id.
    DuplicateId {
        /// The duplicated id.
        id: String,
    },
    /// An artifact and an override write the same file.
    OverrideCollision {
        /// Instance-relative path.
        target: String,
        /// Artifact id.
        artifact: String,
        /// Override path.
        override_path: String,
    },
    /// The download does not fit on disk.
    DiskInsufficient {
        /// Bytes needed.
        required: u64,
        /// Bytes available.
        available: u64,
        /// Difference.
        shortfall: u64,
    },
    /// A source's provider is not registered.
    UnknownSource {
        /// Artifact id.
        id: String,
        /// Provider that should handle it.
        provider: String,
    },
    /// A network artifact has no download URL.
    MissingDownloadUrl {
        /// Artifact id.
        id: String,
    },
    /// A required artifact is not installable in the target environment.
    UnsupportedSide {
        /// Artifact id.
        id: String,
        /// Side it declares.
        side: Side,
        /// Environment being installed.
        environment: Environment,
    },
    /// An artifact has a zero size.
    InvalidSize {
        /// Artifact id.
        id: String,
    },
    /// An artifact carries no hash at all.
    MissingHash {
        /// Artifact id.
        id: String,
    },
    /// Two destinations share bytes; useful information, not a failure.
    SharedObject {
        /// SHA-256 of the shared object.
        sha256: String,
        /// First destination.
        first: String,
        /// Second destination.
        second: String,
    },
}

impl PlanIssueKind {
    /// Stable machine code.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::DuplicateTarget { .. } => "duplicate_target",
            Self::DuplicateId { .. } => "duplicate_id",
            Self::OverrideCollision { .. } => "override_collision",
            Self::DiskInsufficient { .. } => "disk_insufficient",
            Self::UnknownSource { .. } => "unknown_source",
            Self::MissingDownloadUrl { .. } => "missing_download_url",
            Self::UnsupportedSide { .. } => "unsupported_side",
            Self::InvalidSize { .. } => "invalid_size",
            Self::MissingHash { .. } => "missing_hash",
            Self::SharedObject { .. } => "shared_object",
        }
    }

    /// Whether this issue blocks the install.
    pub const fn severity(&self) -> PlanSeverity {
        match self {
            Self::SharedObject { .. } => PlanSeverity::Warning,
            _ => PlanSeverity::Error,
        }
    }
}

impl fmt::Display for PlanIssueKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateTarget {
                target,
                first,
                second,
            } => write!(
                formatter,
                "artifacts `{first}` and `{second}` both install to `{target}`"
            ),
            Self::DuplicateId { id } => write!(formatter, "artifact id `{id}` is used twice"),
            Self::OverrideCollision {
                target,
                artifact,
                override_path,
            } => write!(
                formatter,
                "override `{override_path}` collides with artifact `{artifact}` at `{target}`"
            ),
            Self::DiskInsufficient {
                required,
                available,
                shortfall,
            } => write!(
                formatter,
                "{} needed, {} available, {} short",
                format_bytes(*required),
                format_bytes(*available),
                format_bytes(*shortfall)
            ),
            Self::UnknownSource { id, provider } => {
                write!(
                    formatter,
                    "`{id}` needs provider `{provider}`, which is not registered"
                )
            }
            Self::MissingDownloadUrl { id } => {
                write!(formatter, "`{id}` has no download URL")
            }
            Self::UnsupportedSide {
                id,
                side,
                environment,
            } => write!(
                formatter,
                "`{id}` is declared as {side:?} but is required on {environment:?}"
            ),
            Self::InvalidSize { id } => write!(formatter, "`{id}` has size zero"),
            Self::MissingHash { id } => write!(formatter, "`{id}` has no hash to verify"),
            Self::SharedObject {
                sha256,
                first,
                second,
            } => write!(
                formatter,
                "`{first}` and `{second}` share object {}",
                &sha256[..sha256.len().min(12)]
            ),
        }
    }
}

/// One issue plus its severity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanIssue {
    /// Blocking or informational.
    pub severity: PlanSeverity,
    /// Structured finding.
    pub kind: PlanIssueKind,
}

impl PlanIssue {
    fn new(kind: PlanIssueKind) -> Self {
        Self {
            severity: kind.severity(),
            kind,
        }
    }

    /// Stable machine code.
    pub const fn code(&self) -> &'static str {
        self.kind.code()
    }
}

impl fmt::Display for PlanIssue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.kind.fmt(formatter)
    }
}

/// Structured result of pre-download validation.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveReport {
    /// Number of artifacts considered.
    pub artifact_count: usize,
    /// Sum of all artifact sizes, including other sides.
    pub total_bytes: u64,
    /// Sum of unique objects that will actually be fetched.
    pub unique_bytes: u64,
    /// Issues in stable order.
    pub issues: Vec<PlanIssue>,
}

impl ResolveReport {
    /// True when nothing blocks the install.
    pub fn is_ok(&self) -> bool {
        !self
            .issues
            .iter()
            .any(|issue| issue.severity == PlanSeverity::Error)
    }

    /// Blocking issues only.
    pub fn errors(&self) -> impl Iterator<Item = &PlanIssue> {
        self.issues
            .iter()
            .filter(|issue| issue.severity == PlanSeverity::Error)
    }

    /// Informational issues only.
    pub fn warnings(&self) -> impl Iterator<Item = &PlanIssue> {
        self.issues
            .iter()
            .filter(|issue| issue.severity == PlanSeverity::Warning)
    }

    /// Stable codes in report order.
    pub fn codes(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.issues.iter().map(PlanIssue::code)
    }
}

/// Validate a resolved pack before any download starts.
pub fn plan(pack: &ResolvedPack, options: &PlanOptions) -> ResolveReport {
    let mut issues = Vec::new();
    let applicable: Vec<_> = pack.artifacts_for(options.environment).collect();

    let mut targets: BTreeMap<String, String> = BTreeMap::new();
    let mut ids = BTreeSet::new();
    let mut objects: BTreeMap<String, String> = BTreeMap::new();
    let mut total_bytes = 0u64;
    let mut unique_bytes = 0u64;
    let mut counted_objects = BTreeSet::new();

    for artifact in &pack.artifacts {
        total_bytes = total_bytes.saturating_add(artifact.size);
        match artifact.sha256() {
            Some(hash) => {
                if counted_objects.insert(hash.to_owned()) {
                    unique_bytes = unique_bytes.saturating_add(artifact.size);
                }
            }
            None => unique_bytes = unique_bytes.saturating_add(artifact.size),
        }
    }

    for artifact in &applicable {
        let id = artifact.id.to_string();
        if !ids.insert(id.clone()) {
            issues.push(PlanIssue::new(PlanIssueKind::DuplicateId {
                id: id.clone(),
            }));
        }

        let key = artifact.target.to_ascii_lowercase();
        if let Some(first) = targets.insert(key, id.clone()) {
            issues.push(PlanIssue::new(PlanIssueKind::DuplicateTarget {
                target: artifact.target.clone(),
                first,
                second: id.clone(),
            }));
        }

        if artifact.size == 0 {
            issues.push(PlanIssue::new(PlanIssueKind::InvalidSize {
                id: id.clone(),
            }));
        }
        if artifact.hashes.is_empty() {
            issues.push(PlanIssue::new(PlanIssueKind::MissingHash {
                id: id.clone(),
            }));
        }
        if let Some(hash) = artifact.sha256()
            && let Some(first) = objects.insert(hash.to_owned(), artifact.target.clone())
            && first != artifact.target
        {
            issues.push(PlanIssue::new(PlanIssueKind::SharedObject {
                sha256: hash.to_owned(),
                first,
                second: artifact.target.clone(),
            }));
        }

        let provider = provider_id_for_source(&artifact.source);
        if provider.as_str() != PROVIDER_EMBEDDED {
            if let Some(known) = &options.known_providers
                && !known.contains(provider.as_str())
            {
                issues.push(PlanIssue::new(PlanIssueKind::UnknownSource {
                    id: id.clone(),
                    provider: provider.to_string(),
                }));
            }
            if artifact
                .provider_file
                .url
                .as_deref()
                .is_none_or(str::is_empty)
                && artifact.provider_file.local_path.is_none()
            {
                issues.push(PlanIssue::new(PlanIssueKind::MissingDownloadUrl {
                    id: id.clone(),
                }));
            }
        }
    }

    for artifact in &pack.artifacts {
        if artifact.required && !artifact.side.applies_to(options.environment) {
            issues.push(PlanIssue::new(PlanIssueKind::UnsupportedSide {
                id: artifact.id.to_string(),
                side: artifact.side,
                environment: options.environment,
            }));
        }
    }

    for entry in pack.overrides.entries_for(options.environment) {
        let key = entry.path.to_ascii_lowercase();
        if let Some(artifact) = targets.get(&key) {
            issues.push(PlanIssue::new(PlanIssueKind::OverrideCollision {
                target: entry.path.clone(),
                artifact: artifact.clone(),
                override_path: entry.path.clone(),
            }));
        }
    }

    if let Some(available) = options.available_bytes
        && unique_bytes > available
    {
        issues.push(PlanIssue::new(PlanIssueKind::DiskInsufficient {
            required: unique_bytes,
            available,
            shortfall: unique_bytes - available,
        }));
    }

    issues.sort_by(|left, right| {
        right
            .severity
            .cmp(&left.severity)
            .then_with(|| left.code().cmp(right.code()))
            .then_with(|| left.to_string().cmp(&right.to_string()))
    });
    issues.dedup();

    ResolveReport {
        artifact_count: applicable.len(),
        total_bytes,
        unique_bytes,
        issues,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::{Provenance, ResolvedArtifact};
    use crate::provider::{ProjectRef, ProviderFile, ProviderId, VersionRef};
    use pack_core::{
        ArtifactHashes, ArtifactId, ArtifactKind, ArtifactSource, EnvironmentMatrix, GameRef,
        LoaderRef, LoaderType, LockedRuntime, OverrideEntry, OverrideSet, ReleaseChannel,
    };

    fn file(sha256: &str, url: Option<&str>) -> ProviderFile {
        ProviderFile {
            provider: ProviderId::internal("modrinth"),
            project: ProjectRef {
                project_id: "p".into(),
                slug: None,
                title: "P".into(),
                authors: Vec::new(),
                license: None,
                project_url: None,
            },
            version: VersionRef {
                version_id: "v".into(),
                version_number: "1.0.0".into(),
                channel: ReleaseChannel::Stable,
                game_versions: vec!["1.21.1".into()],
                loaders: vec![LoaderType::Fabric],
            },
            file_id: "f".into(),
            filename: "p.jar".into(),
            size: 100,
            hashes: ArtifactHashes::from_sha256(sha256),
            distribution_allowed: true,
            url: url.map(str::to_owned),
            local_path: None,
            side: Side::Both,
        }
    }

    fn artifact(id: &str, target: &str, sha256: &str, side: Side) -> ResolvedArtifact {
        let provider_file = file(sha256, Some("https://cdn.example.org/p.jar"));
        ResolvedArtifact {
            id: ArtifactId::new(id).expect("id"),
            kind: ArtifactKind::Mod,
            target: target.into(),
            side,
            required: true,
            size: 100,
            hashes: provider_file.hashes.clone(),
            source: ArtifactSource::Modrinth {
                project_id: "p".into(),
                version_id: "v".into(),
                file_id: "f".into(),
            },
            sources: vec![ArtifactSource::Modrinth {
                project_id: "p".into(),
                version_id: "v".into(),
                file_id: "f".into(),
            }],
            provider_file,
            provenance: Provenance {
                provider: ProviderId::internal("modrinth"),
                project_id: "p".into(),
                version_id: "v".into(),
                version_number: "1.0.0".into(),
                channel: ReleaseChannel::Stable,
                requested_by: Vec::new(),
            },
        }
    }

    fn pack(artifacts: Vec<ResolvedArtifact>) -> ResolvedPack {
        ResolvedPack {
            runtime: LockedRuntime {
                game: GameRef::minecraft("1.21.1"),
                loader: Some(LoaderRef::new(LoaderType::Fabric, "0.16.9")),
                java: None,
            },
            artifacts,
            overrides: OverrideSet::default(),
            warnings: Vec::new(),
        }
    }

    #[test]
    fn clean_pack_reports_ok_and_sizes() {
        let pack = pack(vec![artifact(
            "a",
            "mods/a.jar",
            &"a".repeat(64),
            Side::Both,
        )]);
        let report = plan(&pack, &PlanOptions::new(Environment::Client));
        assert!(report.is_ok());
        assert_eq!(report.artifact_count, 1);
        assert_eq!(report.total_bytes, 100);
        assert_eq!(report.unique_bytes, 100);
    }

    #[test]
    fn duplicate_and_collision_targets_are_errors() {
        let pack = pack(vec![
            artifact("a", "mods/A.jar", &"a".repeat(64), Side::Both),
            artifact("b", "mods/a.jar", &"b".repeat(64), Side::Both),
        ]);
        let report = plan(&pack, &PlanOptions::new(Environment::Client));
        assert!(!report.is_ok());
        assert!(report.codes().any(|code| code == "duplicate_target"));
    }

    #[test]
    fn disk_budget_is_checked_against_unique_bytes() {
        let pack = pack(vec![
            artifact("a", "mods/a.jar", &"a".repeat(64), Side::Both),
            artifact("b", "mods/b.jar", &"a".repeat(64), Side::Both),
        ]);
        let report = plan(
            &pack,
            &PlanOptions::new(Environment::Client).with_available_bytes(50),
        );
        assert!(report.codes().any(|code| code == "disk_insufficient"));
        assert_eq!(report.unique_bytes, 100);
    }

    #[test]
    fn unknown_provider_and_missing_url_are_reported() {
        let mut artifact = artifact("a", "mods/a.jar", &"a".repeat(64), Side::Both);
        artifact.provider_file.url = None;
        let pack = pack(vec![artifact]);
        let report = plan(
            &pack,
            &PlanOptions::new(Environment::Client).with_known_providers(Vec::<String>::new()),
        );
        assert!(report.codes().any(|code| code == "unknown_source"));
        assert!(report.codes().any(|code| code == "missing_download_url"));
    }

    #[test]
    fn local_file_without_url_is_installable() {
        // a Git blob or local artifact store resolves to local_path and no url
        let mut artifact = artifact("a", "mods/a.jar", &"a".repeat(64), Side::Both);
        artifact.provider_file.url = None;
        artifact.provider_file.local_path = Some(std::path::PathBuf::from("C:/cache/blob"));
        let pack = pack(vec![artifact]);
        let report = plan(&pack, &PlanOptions::new(Environment::Client));
        assert!(
            !report.codes().any(|code| code == "missing_download_url"),
            "{:?}",
            report.issues
        );
    }

    #[test]
    fn required_artifact_on_the_wrong_side_is_an_error() {
        let pack = pack(vec![artifact(
            "a",
            "mods/a.jar",
            &"a".repeat(64),
            Side::Optional(EnvironmentMatrix::server_only()),
        )]);
        let report = plan(&pack, &PlanOptions::new(Environment::Client));
        assert!(report.codes().any(|code| code == "unsupported_side"));
    }

    #[test]
    fn override_collision_is_reported() {
        let mut pack = pack(vec![artifact(
            "a",
            "mods/a.jar",
            &"a".repeat(64),
            Side::Both,
        )]);
        pack.overrides = OverrideSet {
            common: vec![OverrideEntry {
                path: "mods/a.jar".into(),
                size: 1,
                hashes: ArtifactHashes::from_sha256("b".repeat(64)),
            }],
            ..OverrideSet::default()
        };
        let report = plan(&pack, &PlanOptions::new(Environment::Client));
        assert!(report.codes().any(|code| code == "override_collision"));
    }
}
