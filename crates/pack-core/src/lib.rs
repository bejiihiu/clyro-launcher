//! Normalized modpack model.
//!
//! The format-independent pack model, its TOML/JSON schema, validation rules and
//! version migrations. Deliberately has no concrete HTTP client or archive
//! dependency, and provider contracts expressed here stay transport-agnostic.
//!
//! The format is two files:
//!
//! - `pack.toml` declares intent: identity, runtime, dependencies, overrides;
//! - `pack.lock.json` records the exact content: artifacts, hashes, sizes, sources
//!   and a canonical digest in the release block.
//!
//! Both are described by [`model`]. [`io`] parses and serializes them, [`schema`]
//! guards the version and capability gates, [`migrations`] moves older documents
//! forward, [`validation`] checks meaning and [`digest`] fingerprints lock content.
//!
//! ```
//! use pack_core::{io, validation};
//!
//! let source = r#"
//! schema_version = 1
//! id = "com.example.demo"
//! name = "Demo"
//! version = "1.0.0"
//!
//! [game]
//! id = "minecraft"
//! version = "1.21.1"
//!
//! [loader]
//! type = "fabric"
//! version = "0.16.9"
//! "#;
//!
//! let parsed = io::parse_manifest(source).expect("manifest parses");
//! validation::validate_manifest(&parsed.manifest).expect("manifest is valid");
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod digest;
pub mod error;
pub mod finalize;
pub mod io;
pub mod migrations;
pub mod model;
pub mod schema;
pub mod validation;

pub use error::{FormatKind, PackError, PathViolation};
pub use finalize::finalize_lock;
pub use model::{
    Artifact, ArtifactHashes, ArtifactId, ArtifactKind, ArtifactMetadata, ArtifactSource,
    ContentProvider, Dependency, DependencyId, DependencyKind, DependencyOrigin,
    DependencyRelation, Distribution, Environment, EnvironmentMatrix, EnvironmentSupport,
    FilePolicy, GameRef, JavaRequirement, Links, LoaderRef, LoaderType, LockStage, LockedPack,
    LockedRuntime, OverrideEntry, OverrideLayout, OverrideSet, PackId, PackLock, PackManifest,
    ReleaseChannel, ReleaseMetadata, Side, VersionConstraint,
};
