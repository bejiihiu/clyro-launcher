//! Fixtures shared by the in-crate tests.

use pack_core::model::artifact::{Artifact, ArtifactKind};
use pack_core::model::dependency::{
    ContentProvider, Dependency, DependencyKind, DependencyOrigin, DependencyRelation,
};
use pack_core::model::hashes::ArtifactHashes;
use pack_core::model::ids::ArtifactId;
use pack_core::model::lock::{LockedPack, OverrideSet, PackLock};
use pack_core::model::manifest::{Distribution, Links, OverrideLayout, PackManifest};
use pack_core::model::runtime::{GameRef, JavaRequirement, LoaderRef, LoaderType, LockedRuntime};
use pack_core::model::side::Side;
use pack_core::model::source::ArtifactSource;
use pack_core::model::stage::LockStage;
use semver::Version;

/// Builds a deterministic 64-character lowercase SHA-256-looking value.
pub(crate) fn sha(seed: u8) -> String {
    format!("{seed:02x}").repeat(32)
}

/// A minimal valid Fabric manifest.
pub(crate) fn manifest() -> PackManifest {
    PackManifest {
        schema_version: 1,
        id: "com.example.pack".parse().expect("id"),
        name: "Example Pack".to_owned(),
        version: Version::new(1, 0, 0),
        summary: Some("A test pack".to_owned()),
        description: None,
        authors: vec!["Tester".to_owned()],
        license: Some("MIT".to_owned()),
        links: Links::default(),
        game: GameRef::minecraft("1.21.1"),
        loader: Some(LoaderRef::new(LoaderType::Fabric, "0.16.9")),
        java: Some(JavaRequirement::exact(21)),
        distribution: Distribution::default(),
        requires: Vec::new(),
        dependencies: Vec::new(),
        overrides: OverrideLayout::default(),
        icon: None,
        screenshots: Vec::new(),
    }
}

/// A manifest with one required Modrinth dependency.
pub(crate) fn manifest_with_dependency(id: &str, target: &str) -> PackManifest {
    let mut manifest = manifest();
    manifest.dependencies.push(Dependency {
        id: id.parse().expect("dependency id"),
        kind: DependencyKind::Mod,
        origin: DependencyOrigin::Provider {
            provider: ContentProvider::Modrinth,
            project_id: format!("project-{id}"),
        },
        version: None,
        target: target.to_owned(),
        side: Side::Both,
        relation: DependencyRelation::Required,
        size: None,
        hashes: ArtifactHashes::default(),
    });
    manifest
}

/// The runtime used by the fixture manifest.
pub(crate) fn runtime() -> LockedRuntime {
    LockedRuntime {
        game: GameRef::minecraft("1.21.1"),
        loader: Some(LoaderRef::new(LoaderType::Fabric, "0.16.9")),
        java: Some(JavaRequirement::exact(21)),
    }
}

/// One resolved mod artifact.
pub(crate) fn artifact(id: &str, target: &str, sha256: &str) -> Artifact {
    Artifact {
        id: ArtifactId::new(id).expect("artifact id"),
        kind: ArtifactKind::Mod,
        target: target.to_owned(),
        side: Side::Both,
        required: true,
        size: 100,
        hashes: ArtifactHashes::from_sha256(sha256),
        source: ArtifactSource::Embedded {
            path: format!("objects/{id}.jar"),
        },
        metadata: None,
    }
}

/// A valid lock with sorted artifacts and no release block.
pub(crate) fn lock_with(mut artifacts: Vec<Artifact>) -> PackLock {
    artifacts.sort_by(|left, right| left.id.cmp(&right.id));
    PackLock {
        schema_version: 1,
        stage: LockStage::Final,
        pack: LockedPack {
            id: "com.example.pack".parse().expect("id"),
            version: Version::new(1, 0, 0),
        },
        runtime: runtime(),
        artifacts,
        overrides: OverrideSet::default(),
        release: None,
    }
}
