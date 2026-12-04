//! Runtime constraints, channel policy and the deterministic ordering helpers.
//!
//! Minecraft and loader versions are opaque strings; only Java is numeric. Mod
//! versions are usually semver but providers are allowed to publish anything, so
//! every comparison here has a defined fallback rather than an unwrap.

use std::cmp::Ordering;

use pack_core::{
    ArtifactKind, EnvironmentMatrix, EnvironmentSupport, GameRef, JavaRequirement, LoaderRef,
    LoaderType, LockedRuntime, PackManifest, ReleaseChannel, Side,
};
use semver::Version;
use serde::{Deserialize, Serialize};

use crate::provider::VersionSummary;

/// Tokens that mean "whatever is current" and must not enter a lock.
const FLOATING_TOKENS: &[&str] = &[
    "latest",
    "latest-release",
    "latest-snapshot",
    "nightly",
    "head",
    "main",
    "master",
    "any",
    "*",
    "x",
];

/// The runtime a pack is being resolved against.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeTarget {
    /// Target game and exact version.
    pub game: GameRef,
    /// Target loader build, absent for vanilla.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader: Option<LoaderRef>,
    /// Java requirement declared by the pack.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub java: Option<JavaRequirement>,
}

impl RuntimeTarget {
    /// Takes the target from the manifest; the two can never drift.
    pub fn from_manifest(manifest: &PackManifest) -> Self {
        Self {
            game: manifest.game.clone(),
            loader: manifest.loader.clone(),
            java: manifest.java,
        }
    }

    /// Runtime block for a lock.
    pub fn locked_runtime(&self) -> LockedRuntime {
        LockedRuntime {
            game: self.game.clone(),
            loader: self.loader.clone(),
            java: self.java,
        }
    }

    /// Effective Java floor, when the pack declares one.
    pub fn java_floor(&self) -> Option<u32> {
        self.java.map(JavaRequirement::floor)
    }

    /// Whether a version lists the target game version.
    ///
    /// `None` means the provider did not publish the list; the caller keeps the
    /// candidate and emits an "unverified" warning instead of guessing.
    pub fn game_matches(&self, game_versions: &[String]) -> Option<bool> {
        if game_versions.is_empty() {
            return None;
        }
        Some(
            game_versions
                .iter()
                .any(|version| version == &self.game.version),
        )
    }

    /// Whether a version lists the target loader.
    ///
    /// For a vanilla target any loader-specific candidate is a mismatch.
    pub fn loader_matches(&self, loaders: &[LoaderType]) -> Option<bool> {
        match &self.loader {
            Some(loader) => {
                if loaders.is_empty() {
                    None
                } else {
                    Some(loaders.contains(&loader.loader_type))
                }
            }
            None => Some(loaders.is_empty()),
        }
    }

    /// Human description used in conflict details.
    pub fn describe(&self) -> String {
        match &self.loader {
            Some(loader) => format!(
                "{} {} / {} {}",
                self.game.id, self.game.version, loader.loader_type, loader.version
            ),
            None => format!("{} {}", self.game.id, self.game.version),
        }
    }
}

/// Least stable release channel a resolution may pick.
///
/// `Stable` means only stable versions; `Beta` means stable or beta; `Development`
/// allows everything. Custom channels are only allowed by name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelPolicy {
    minimum: ReleaseChannel,
}

impl ChannelPolicy {
    /// Only stable releases.
    pub fn stable() -> Self {
        Self {
            minimum: ReleaseChannel::Stable,
        }
    }

    /// Anything at least as stable as `minimum`.
    pub fn at_least(minimum: ReleaseChannel) -> Self {
        Self { minimum }
    }

    /// The least stable allowed channel.
    pub fn minimum(&self) -> &ReleaseChannel {
        &self.minimum
    }

    /// Whether `channel` is acceptable.
    pub fn allows(&self, channel: &ReleaseChannel) -> bool {
        match (&self.minimum, channel) {
            (ReleaseChannel::Development, _) => true,
            (ReleaseChannel::Custom(allowed), ReleaseChannel::Custom(actual)) => allowed == actual,
            (ReleaseChannel::Custom(_), _) => false,
            (_, ReleaseChannel::Custom(_)) => false,
            (minimum, candidate) => candidate.rank() >= minimum.rank(),
        }
    }
}

impl Default for ChannelPolicy {
    fn default() -> Self {
        Self::stable()
    }
}

/// True for the explicit "give me the current one" tokens.
pub fn is_floating_token(value: &str) -> bool {
    FLOATING_TOKENS
        .iter()
        .any(|token| value.eq_ignore_ascii_case(token))
}

/// Total order used to pick between candidates that already passed the filters.
///
/// Stable before beta, then highest version, then the smallest version id. The
/// final tie-break keeps equal-version builds deterministic across provider order.
pub fn compare_candidates(left: &VersionSummary, right: &VersionSummary) -> Ordering {
    right
        .channel
        .rank()
        .cmp(&left.channel.rank())
        .then_with(|| compare_versions(&right.version_number, &left.version_number))
        .then_with(|| left.version_id.cmp(&right.version_id))
}

/// Compare two version strings, preferring semver and falling back to lexical.
pub fn compare_versions(left: &str, right: &str) -> Ordering {
    match (Version::parse(left), Version::parse(right)) {
        (Ok(left), Ok(right)) => left.cmp(&right),
        (Ok(_), Err(_)) => Ordering::Greater,
        (Err(_), Ok(_)) => Ordering::Less,
        (Err(_), Err(_)) => left.cmp(right),
    }
}

/// Whether a published file name matches the artifact kind's usual extension.
pub fn extension_matches(kind: ArtifactKind, filename: &str) -> bool {
    let lowercase = filename.to_ascii_lowercase();
    match kind {
        ArtifactKind::Mod | ArtifactKind::File => lowercase.ends_with(".jar"),
        ArtifactKind::ResourcePack | ArtifactKind::ShaderPack | ArtifactKind::Datapack => {
            lowercase.ends_with(".zip")
        }
        ArtifactKind::Config => {
            lowercase.ends_with(".json")
                || lowercase.ends_with(".toml")
                || lowercase.ends_with(".cfg")
                || lowercase.ends_with(".txt")
        }
        ArtifactKind::Script | ArtifactKind::Asset | ArtifactKind::Other => true,
    }
}

/// Directory a provider-discovered file installs into when no target was declared.
pub fn default_target(kind: ArtifactKind, filename: &str) -> String {
    let directory = match kind {
        ArtifactKind::Mod => "mods",
        ArtifactKind::ResourcePack => "resourcepacks",
        ArtifactKind::ShaderPack => "shaderpacks",
        ArtifactKind::Datapack => "datapacks",
        ArtifactKind::Config => "config",
        ArtifactKind::Script | ArtifactKind::Asset | ArtifactKind::File | ArtifactKind::Other => "",
    };
    if directory.is_empty() {
        filename.to_owned()
    } else {
        format!("{directory}/{filename}")
    }
}

/// Turn arbitrary project text into a valid artifact id.
///
/// Root dependencies already carry a validated id; this is only for projects the
/// resolver discovers through provider metadata, where ids are often uppercase
/// base62 (Modrinth) or purely numeric (CurseForge).
pub fn sanitize_artifact_id(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut previous_separator = false;
    for character in value.chars() {
        let lowered = character.to_ascii_lowercase();
        if lowered.is_ascii_alphanumeric() {
            out.push(lowered);
            previous_separator = false;
        } else if matches!(lowered, '-' | '_' | '.') {
            if !out.is_empty() && !previous_separator {
                out.push(lowered);
                previous_separator = true;
            }
        } else if !out.is_empty() && !previous_separator {
            out.push('-');
            previous_separator = true;
        }
    }
    while out.ends_with(['-', '_', '.']) {
        out.pop();
    }
    if out.len() > 64 {
        out.truncate(64);
        while out.ends_with(['-', '_', '.']) {
            out.pop();
        }
    }
    if out.is_empty() {
        "artifact".to_owned()
    } else {
        out
    }
}

fn support_rank(support: EnvironmentSupport) -> u8 {
    match support {
        EnvironmentSupport::Required => 2,
        EnvironmentSupport::Optional => 1,
        EnvironmentSupport::Unsupported => 0,
    }
}

fn support_from_rank(rank: u8) -> EnvironmentSupport {
    match rank {
        2 => EnvironmentSupport::Required,
        1 => EnvironmentSupport::Optional,
        _ => EnvironmentSupport::Unsupported,
    }
}

/// Merge two sides by taking the union of the environments they cover.
///
/// A client-only requester and a server-only requester of the same file mean the
/// file is needed on both sides, not that they conflict.
pub fn merge_sides(left: Side, right: Side) -> Side {
    if left == right {
        return left;
    }
    if left == Side::Both || right == Side::Both {
        return Side::Both;
    }
    let left = left.matrix();
    let right = right.matrix();
    let matrix = EnvironmentMatrix::new(
        support_from_rank(support_rank(left.client).max(support_rank(right.client))),
        support_from_rank(support_rank(left.server).max(support_rank(right.server))),
    );
    if matrix == EnvironmentMatrix::both() {
        Side::Both
    } else if matrix == EnvironmentMatrix::client_only() {
        Side::Client
    } else if matrix == EnvironmentMatrix::server_only() {
        Side::Server
    } else {
        Side::Optional(matrix)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pack_core::{Environment, EnvironmentMatrix};

    fn version(id: &str, number: &str, channel: ReleaseChannel) -> VersionSummary {
        VersionSummary {
            provider: crate::provider::ProviderId::internal("modrinth"),
            project_id: "project".into(),
            version_id: id.into(),
            version_number: number.into(),
            channel,
            game_versions: vec!["1.21.1".into()],
            loaders: vec![LoaderType::Fabric],
            dependencies: Vec::new(),
            files: Vec::new(),
        }
    }

    #[test]
    fn channel_policy_orders_by_stability() {
        assert!(ChannelPolicy::stable().allows(&ReleaseChannel::Stable));
        assert!(!ChannelPolicy::stable().allows(&ReleaseChannel::Beta));
        assert!(ChannelPolicy::at_least(ReleaseChannel::Beta).allows(&ReleaseChannel::Beta));
        assert!(ChannelPolicy::at_least(ReleaseChannel::Beta).allows(&ReleaseChannel::Stable));
        assert!(!ChannelPolicy::at_least(ReleaseChannel::Beta).allows(&ReleaseChannel::Alpha));
        assert!(
            ChannelPolicy::at_least(ReleaseChannel::Development).allows(&ReleaseChannel::Alpha)
        );
        assert!(
            ChannelPolicy::at_least(ReleaseChannel::Custom("snapshot".into()))
                .allows(&ReleaseChannel::Custom("snapshot".into()))
        );
        assert!(
            !ChannelPolicy::at_least(ReleaseChannel::Custom("snapshot".into()))
                .allows(&ReleaseChannel::Stable)
        );
    }

    #[test]
    fn candidate_order_prefers_stable_then_highest() {
        let stable_old = version("a", "1.0.0", ReleaseChannel::Stable);
        let stable_new = version("b", "2.0.0", ReleaseChannel::Stable);
        let beta_newer = version("c", "9.0.0", ReleaseChannel::Beta);
        let mut all = [beta_newer, stable_old, stable_new];
        all.sort_by(compare_candidates);
        let order: Vec<_> = all.iter().map(|item| item.version_id.as_str()).collect();
        assert_eq!(order, ["b", "a", "c"]);
    }

    #[test]
    fn opaque_versions_fall_back_to_lexical_order() {
        assert_eq!(
            compare_versions("1.20.1-47.2.0", "1.20.1-47.10.0"),
            Ordering::Less
        );
        assert_eq!(compare_versions("1.0.0", "snapshot-a"), Ordering::Greater);
    }

    #[test]
    fn runtime_matching_reports_unknown_lists() {
        let target = RuntimeTarget {
            game: GameRef::minecraft("1.21.1"),
            loader: Some(LoaderRef::new(LoaderType::Fabric, "0.16.9")),
            java: Some(JavaRequirement::exact(21)),
        };
        assert_eq!(target.game_matches(&["1.21.1".into()]), Some(true));
        assert_eq!(target.game_matches(&["1.20.1".into()]), Some(false));
        assert_eq!(target.game_matches(&[]), None);
        assert_eq!(target.loader_matches(&[LoaderType::Fabric]), Some(true));
        assert_eq!(target.loader_matches(&[LoaderType::Forge]), Some(false));
        assert_eq!(target.loader_matches(&[]), None);
        assert_eq!(target.java_floor(), Some(21));
    }

    #[test]
    fn vanilla_target_rejects_loader_specific_candidates() {
        let target = RuntimeTarget {
            game: GameRef::minecraft("1.21.1"),
            loader: None,
            java: None,
        };
        assert_eq!(target.loader_matches(&[]), Some(true));
        assert_eq!(target.loader_matches(&[LoaderType::Fabric]), Some(false));
    }

    #[test]
    fn ids_are_sanitized_for_arbitrary_projects() {
        assert_eq!(sanitize_artifact_id("AANobbMI"), "aanobbmi");
        assert_eq!(sanitize_artifact_id("Sodium Extra"), "sodium-extra");
        assert_eq!(sanitize_artifact_id("..//"), "artifact");
        assert_eq!(sanitize_artifact_id("--a--b--"), "a-b");
    }

    #[test]
    fn sides_are_merged_by_union() {
        assert_eq!(merge_sides(Side::Client, Side::Client), Side::Client);
        assert_eq!(merge_sides(Side::Client, Side::Server), Side::Both);
        assert_eq!(merge_sides(Side::Client, Side::Both), Side::Both);
        let optional = Side::Optional(EnvironmentMatrix::new(
            EnvironmentSupport::Optional,
            EnvironmentSupport::Required,
        ));
        assert_eq!(merge_sides(Side::Client, optional), Side::Both);
    }

    #[test]
    fn env_applicability_uses_the_matrix() {
        let side = Side::Optional(EnvironmentMatrix::client_only());
        assert!(side.applies_to(Environment::Client));
        assert!(!side.applies_to(Environment::Server));
    }
}
