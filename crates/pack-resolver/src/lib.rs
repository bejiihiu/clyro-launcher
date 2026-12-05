//! Modpack dependency resolution.
//!
//! This crate turns a validated pack manifest into an exact, reproducible set of
//! files. It owns the provider contract and the resolution algorithm, but no
//! transport: Modrinth, CurseForge, direct HTTP, git and artifact stores implement
//! [`ContentProvider`] in their own crates and register themselves in a
//! [`ProviderRegistry`].
//!
//! # What it decides
//!
//! For every declared or discovered dependency it picks one provider version and
//! one file, or reports why it cannot. The outcome is [`ResolvedPack`], which
//! exposes [`ResolvedPack::lock_parts`] for `pack-lock`'s builder.
//!
//! # Algorithm at a glance
//!
//! Resolution is forward constraint propagation over `(provider, project)` nodes:
//! accumulate constraints from every requester, re-select a node when a new
//! constraint arrives, and let its old edges go before adding the new ones. It is
//! deterministic (ordered maps and total candidate ordering), it collects every
//! conflict in one pass, and it treats dependency cycles as warnings because
//! mutually-referencing mods still install.
//!
//! Selection order is fixed: an explicit pin wins, then an exact constraint, then
//! the highest stable candidate, then the highest version within the allowed
//! channel. A pin overrides version and channel choices but never the runtime
//! (game, loader, Java), the side or the distribution policy.
//!
//! # Example
//!
//! ```no_run
//! use pack_resolver::{ResolveRequest, ProviderRegistry};
//!
//! # async fn run(manifest: pack_core::PackManifest, registry: ProviderRegistry) -> Result<(), pack_resolver::ResolutionError> {
//! let request = ResolveRequest::new(manifest);
//! let pack = request.resolve_with(&registry).await?;
//! let (runtime, artifacts, overrides) = pack.lock_parts();
//! # let _ = (runtime, artifacts, overrides);
//! # Ok(())
//! # }
//! ```
//!
//! # Boundaries
//!
//! Hostile URLs, redirects, authentication, rate limiting, hashing bytes and
//! archive safety belong to the providers and to `pack-security`. This crate
//! consumes already-validated metadata, re-checks the runtime/policy/side rules
//! that belong to resolution, and never executes anything from pack metadata.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod constraint;
pub mod error;
mod graph;
pub mod output;
pub mod plan;
pub mod provider;
pub mod request;
pub mod resolve;

#[cfg(test)]
mod test_support;

pub use constraint::{
    ChannelPolicy, RuntimeTarget, compare_candidates, compare_versions, default_target,
    extension_matches, is_floating_token, merge_sides, sanitize_artifact_id,
};
pub use error::{
    Conflict, ConflictKind, ConflictReport, ProviderError, RegistryError, ResolutionError,
};
pub use output::{Provenance, ResolutionWarning, ResolvedArtifact, ResolvedPack};
pub use plan::{PlanIssue, PlanIssueKind, PlanOptions, PlanSeverity, ResolveReport, plan};
pub use provider::{
    ContentProvider, ProjectRef, ProjectSummary, ProjectType, ProvidedArtifact, ProviderDependency,
    ProviderDependencyKind, ProviderFile, ProviderFileRef, ProviderId, ProviderRegistry,
    SearchQuery, VersionQuery, VersionRef, VersionSummary, check_provided, provider_id_for_source,
    source_tag,
};
pub use request::{OptionalPolicy, PinSet, ResolveMode, ResolveRequest, VersionPin};
pub use resolve::{Resolver, resolve};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_seams_are_reachable() {
        let registry = ProviderRegistry::new();
        assert!(registry.is_empty());
        let report = ConflictReport::default();
        assert!(report.is_empty());
        assert_eq!(OptionalPolicy::default(), OptionalPolicy::Exclude);
        assert_eq!(ResolveMode::default(), ResolveMode::Preview);
        assert!(
            !ResolveRequest::new(
                pack_core::io::parse_manifest(
                    r#"
schema_version = 1
id = "com.example.demo"
name = "Demo"
version = "1.0.0"
[game]
id = "minecraft"
version = "1.21.1"
"#
                )
                .expect("manifest")
                .manifest
            )
            .validate()
            .is_err()
        );
    }
}
