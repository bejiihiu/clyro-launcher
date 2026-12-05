//! Minecraft dependency resolver.
//!
//! This crate turns Mojang version documents and loader profiles into one normalized,
//! deterministic dependency set: classpath libraries in launch order, native jars for the
//! requested platform, the client jar, asset objects and the installer libraries a Forge or
//! NeoForge installation needs before launch.
//!
//! # Layers
//!
//! - [`maven`] — Mojang's `group:artifact:version[:classifier][@ext]` syntax, repository paths,
//!   URL joining and native classifier conventions.
//! - [`rules`] — OS/arch/feature rule evaluation with the metadata crate's engine, wrapped in a
//!   [`rules::ResolveContext`] that never reads the host at resolve time.
//! - [`inherit`] — `inheritsFrom` chain merge plus loader/installer overlays.
//! - [`dependencies`] — rule filtering, duplicate resolution, native selection, exclusions,
//!   hash provenance and classpath order.
//! - [`conflicts`] — typed, deterministic conflict report.
//! - [`assets`] — asset index to plain asset references.
//! - [`error`] — typed resolver errors.
//!
//! # Example
//!
//! ```
//! use launcher_metadata::{Os, Architecture};
//! use launcher_resolver::{ResolveContext, maven::MavenCoordinate};
//!
//! let coordinate = MavenCoordinate::parse("org.ow2.asm:asm:9.10.1").expect("valid coordinate");
//! assert_eq!(
//!     coordinate.path(),
//!     "org/ow2/asm/asm/9.10.1/asm-9.10.1.jar"
//! );
//!
//! let context = ResolveContext::new(Os::Windows, Architecture::X86_64);
//! assert_eq!(context.os.as_str(), "windows");
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod assets;
pub mod conflicts;
pub mod dependencies;
pub mod error;
pub mod inherit;
pub mod maven;
pub mod rules;

pub use assets::{AssetReference, resolve_assets};
pub use conflicts::{Conflict, ConflictKind, ConflictReport, ConflictSeverity};
pub use dependencies::{
    ArtifactScope, ArtifactSource, DependencyResolver, Exclusion, HashProvenance, NativeInfo,
    ResolveRequest, ResolvedArtifact, ResolvedClient, ResolvedDependencies,
};
pub use error::{ErrorCategory, ResolverError, Result};
pub use inherit::{LibrarySource, MergedVersion, Overlay, resolve_version};
pub use maven::{ArtifactKey, MavenCoordinate};
pub use rules::ResolveContext;
