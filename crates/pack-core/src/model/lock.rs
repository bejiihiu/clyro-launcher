//! The `pack.lock.json` side of the format: the exact, immutable result of
//! resolution.

use semver::Version;
use serde::{Deserialize, Serialize};

use crate::digest::LockDigest;
use crate::model::artifact::Artifact;
use crate::model::channel::ReleaseChannel;
use crate::model::hashes::ArtifactHashes;
use crate::model::ids::{ArtifactId, PackId};
use crate::model::runtime::LockedRuntime;
use crate::model::side::Environment;
use crate::model::stage::LockStage;

/// Pack identity recorded inside the lock.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockedPack {
    /// Pack id, must match the manifest.
    pub id: PackId,
    /// Exact pack version.
    pub version: Version,
}

/// One file copied from an override directory into the instance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverrideEntry {
    /// Path relative to the override root, also the destination relative to the
    /// instance root.
    pub path: String,
    /// Exact size in bytes.
    pub size: u64,
    /// Verification hashes.
    pub hashes: ArtifactHashes,
}

impl OverrideEntry {
    /// Label used in validation messages.
    pub fn label(&self) -> String {
        format!("override `{}`", self.path)
    }
}

/// Override files split by environment, mirroring the manifest layout.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverrideSet {
    /// Applied everywhere.
    #[serde(default)]
    pub common: Vec<OverrideEntry>,
    /// Applied on top of `common` for clients.
    #[serde(default)]
    pub client: Vec<OverrideEntry>,
    /// Applied on top of `common` for servers.
    #[serde(default)]
    pub server: Vec<OverrideEntry>,
}

impl OverrideSet {
    /// Overrides that apply to `environment`, in apply order.
    pub fn entries_for(&self, environment: Environment) -> impl Iterator<Item = &OverrideEntry> {
        let specific = match environment {
            Environment::Client => &self.client,
            Environment::Server => &self.server,
        };
        self.common.iter().chain(specific)
    }

    /// True when no override was recorded.
    pub fn is_empty(&self) -> bool {
        self.common.is_empty() && self.client.is_empty() && self.server.is_empty()
    }
}

/// Publication facts attached to a lock.
///
/// The digest lives here rather than at the top level so the canonical digest can
/// cover the content and not itself. It is optional only because drafts exist; a
/// published release must carry it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseMetadata {
    /// Pack version this lock represents.
    pub version: Version,
    /// Channel the release was published to.
    pub channel: ReleaseChannel,
    /// Git tag that identifies the release, when published from git.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_tag: Option<String>,
    /// SHA-256 of the canonical lock content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock_digest: Option<LockDigest>,
    /// Oldest launcher version that understands this lock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_launcher_version: Option<Version>,
}

impl ReleaseMetadata {
    /// Builds metadata without a digest; [`crate::digest::compute`] plugs it in.
    pub fn draft(version: Version, channel: ReleaseChannel) -> Self {
        Self {
            version,
            channel,
            git_tag: None,
            lock_digest: None,
            min_launcher_version: None,
        }
    }
}

/// The parsed `pack.lock.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackLock {
    /// Schema version this document was written against.
    pub schema_version: u32,
    /// Draft or final. Older documents have no field and mean final.
    #[serde(default)]
    pub stage: LockStage,
    /// Pack identity.
    pub pack: LockedPack,
    /// Runtime the pack was resolved against.
    pub runtime: LockedRuntime,
    /// Fully resolved content.
    #[serde(default)]
    pub artifacts: Vec<Artifact>,
    /// Override files.
    #[serde(default)]
    pub overrides: OverrideSet,
    /// Publication facts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<ReleaseMetadata>,
}

impl PackLock {
    /// Finds an artifact by id.
    pub fn artifact(&self, id: &str) -> Option<&Artifact> {
        self.artifacts
            .iter()
            .find(|artifact| artifact.id.as_str() == id)
    }

    /// Sum of artifact sizes in bytes.
    pub fn artifact_bytes(&self) -> u64 {
        self.artifacts.iter().map(|artifact| artifact.size).sum()
    }

    /// Sum of override sizes in bytes.
    pub fn override_bytes(&self) -> u64 {
        self.overrides
            .common
            .iter()
            .chain(self.overrides.client.iter())
            .chain(self.overrides.server.iter())
            .map(|entry| entry.size)
            .sum()
    }

    /// Total download size estimate in bytes.
    pub fn total_bytes(&self) -> u64 {
        self.artifact_bytes() + self.override_bytes()
    }

    /// Artifacts that apply to `environment`.
    pub fn artifacts_for(&self, environment: Environment) -> impl Iterator<Item = &Artifact> {
        self.artifacts
            .iter()
            .filter(move |artifact| artifact.side.applies_to(environment))
    }

    /// Ids in the order the canonical writer emits them.
    pub fn canonical_artifact_order(&self) -> Vec<ArtifactId> {
        let mut ids: Vec<_> = self
            .artifacts
            .iter()
            .map(|artifact| artifact.id.clone())
            .collect();
        ids.sort();
        ids
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::hashes::ArtifactHashes;
    use crate::model::side::{EnvironmentMatrix, Side};

    fn entry(path: &str, size: u64) -> OverrideEntry {
        OverrideEntry {
            path: path.to_owned(),
            size,
            hashes: ArtifactHashes::from_sha256("a".repeat(64)),
        }
    }

    #[test]
    fn override_sets_chain_common_then_specific() {
        let mut set = OverrideSet::default();
        set.common.push(entry("config/a.json", 1));
        set.client.push(entry("options.txt", 2));
        set.server.push(entry("server.properties", 3));

        let client: Vec<_> = set
            .entries_for(Environment::Client)
            .map(|e| e.path.as_str())
            .collect();
        assert_eq!(client, ["config/a.json", "options.txt"]);
        let server: Vec<_> = set
            .entries_for(Environment::Server)
            .map(|e| e.path.as_str())
            .collect();
        assert_eq!(server, ["config/a.json", "server.properties"]);
    }

    #[test]
    fn sizes_add_up() {
        let lock = PackLock {
            schema_version: 1,
            stage: LockStage::Final,
            pack: LockedPack {
                id: "com.example.pack".parse().expect("id"),
                version: Version::new(1, 0, 0),
            },
            runtime: LockedRuntime {
                game: crate::model::runtime::GameRef::minecraft("1.21.1"),
                loader: None,
                java: None,
            },
            artifacts: Vec::new(),
            overrides: OverrideSet {
                common: vec![entry("a", 10)],
                client: vec![entry("b", 5)],
                server: Vec::new(),
            },
            release: None,
        };
        assert_eq!(lock.override_bytes(), 15);
        assert_eq!(lock.total_bytes(), 15);
        assert!(lock.artifact("missing").is_none());
    }

    #[test]
    fn artifact_filter_follows_the_side_matrix() {
        use crate::model::artifact::{Artifact, ArtifactKind};
        use crate::model::ids::ArtifactId;
        use crate::model::source::ArtifactSource;

        let make = |id: &str, side: Side| Artifact {
            id: ArtifactId::new(id).expect("id"),
            kind: ArtifactKind::Mod,
            target: format!("mods/{id}.jar"),
            side,
            required: true,
            size: 1,
            hashes: ArtifactHashes::from_sha256("a".repeat(64)),
            source: ArtifactSource::Embedded { path: "x".into() },
            metadata: None,
        };

        let mut lock = PackLock {
            schema_version: 1,
            stage: LockStage::Final,
            pack: LockedPack {
                id: "com.example.pack".parse().expect("id"),
                version: Version::new(1, 0, 0),
            },
            runtime: LockedRuntime {
                game: crate::model::runtime::GameRef::minecraft("1.21.1"),
                loader: None,
                java: None,
            },
            artifacts: vec![
                make("client-mod", Side::Client),
                make("server-mod", Side::Server),
                make("optional-both", Side::Optional(EnvironmentMatrix::both())),
            ],
            overrides: OverrideSet::default(),
            release: None,
        };

        let client: Vec<_> = lock
            .artifacts_for(Environment::Client)
            .map(|a| a.id.as_str())
            .collect();
        assert_eq!(client, ["client-mod", "optional-both"]);
        lock.artifacts.clear();
        assert_eq!(lock.total_bytes(), 0);
    }
}
