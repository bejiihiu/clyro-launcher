//! The normalized pack model: manifests, locks and the pieces they share.
//!
//! Nothing here knows about HTTP, providers, archives or the filesystem. External
//! formats and providers translate into these types; the rest of the pack island
//! works on them.

pub mod artifact;
pub mod channel;
pub mod dependency;
pub mod hashes;
pub mod ids;
pub mod lock;
pub mod manifest;
pub mod policy;
pub mod runtime;
pub mod side;
pub mod source;
pub mod stage;

pub use artifact::{Artifact, ArtifactKind, ArtifactMetadata};
pub use channel::ReleaseChannel;
pub use dependency::{
    ContentProvider, Dependency, DependencyKind, DependencyOrigin, DependencyRelation,
    VersionConstraint,
};
pub use hashes::ArtifactHashes;
pub use ids::{ArtifactId, DependencyId, PackId};
pub use lock::{LockedPack, OverrideEntry, OverrideSet, PackLock, ReleaseMetadata};
pub use manifest::{Distribution, Links, OverrideLayout, PackManifest};
pub use policy::FilePolicy;
pub use runtime::{GameRef, JavaRequirement, LoaderRef, LoaderType, LockedRuntime};
pub use side::{Environment, EnvironmentMatrix, EnvironmentSupport, Side};
pub use source::ArtifactSource;
pub use stage::LockStage;
