//! Minecraft and loader metadata.
//!
//! HTTP clients and parsers for Mojang version/asset metadata, Fabric, Quilt,
//! Forge and NeoForge. Everything that arrives from the network is untrusted
//! input and is validated before it reaches the resolver.
//!
//! # Layers
//!
//! - [`http`] — one reqwest client per process, conditional GET, retry with `Retry-After`.
//! - [`cache`] — persistent bodies and validators in `launcher-db`'s `metadata_cache`.
//! - [`mojang`] — version manifest, version JSON, rules and asset indexes.
//! - [`loader`] — shared Fabric/Quilt loader models, validation and the profile overlay contract.
//! - [`fabric`] / [`quilt`] — meta v2/v3 clients over the shared conditional-GET cache.
//! - [`forge`] / [`neoforge`] — maven descriptors, promotions, installer profile/processor model
//!   and safe installer-jar inspection.
//! - [`source`] — the `MetadataSource` seam shared by every provider.
//!
//! Parsers are pure and never touch the network, so loader crates and the install engine can
//! reuse them on documents that came from a local file or an archive.
//!
//! # Example
//!
//! ```no_run
//! use launcher_db::Database;
//! use launcher_metadata::{MojangConfig, MojangMetadata, VersionId};
//!
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! let db = Database::open("launcher.db")?;
//! let mojang = MojangMetadata::new(db, MojangConfig::default())?;
//! let manifest = mojang.manifest().await?;
//! let version = mojang.version(&manifest.latest.release).await?;
//! println!("{} uses Java {}", version.id, version.java_major());
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod cache;
pub mod error;
pub mod fabric;
mod fetch;
pub mod forge;
pub mod http;
pub mod id;
pub mod loader;
pub mod mojang;
pub mod neoforge;
pub mod quilt;
pub mod source;

pub use cache::{CachedDocument, MetadataCache};
pub use error::{MetadataError, Result};
pub use fabric::{FabricConfig, FabricMetadata};
pub use forge::{
    DataEntry, DataValue, ForgeConfig, ForgeMetadata, InstallProfile, InstallProfileKind,
    InstallProfileLibrary, InstallerArchive, InstallerArtifact, InstallerLimits,
    InstallerVersionJson, LegacyInstall, MavenArtifact, MavenMetadata, Processor, ProcessorOutput,
    ProcessorSide, ProcessorSpec, ProcessorVariable, PromotionChannel, Promotions, ResolvedOutput,
    ResolvedProcessor, Template, TemplateContext, TemplatePart, forge_game_version,
    forge_loader_version, forge_maven_version,
};
pub use http::{
    FetchResult, FetchedBody, HttpConfig, MetadataHttp, NotModified, RetryConfig, USER_AGENT,
    Validators,
};
pub use id::VersionId;
pub use loader::{
    LoaderChannel, LoaderGameVersion, LoaderHashes, LoaderInstaller, LoaderMetadata, LoaderOverlay,
    LoaderProfile, LoaderVersion, ProfileLibrary,
};
pub use mojang::assets::{AssetIndex, AssetLayout, AssetObject, AssetPath};
pub use mojang::manifest::{
    LatestVersions, VersionEntry, VersionManifest, VersionSummary, VersionType,
};
pub use mojang::rules::{
    Architecture, FeatureSet, Os, Rule, RuleAction, RuleContext, RuleFeatures, evaluate_rules,
};
pub use mojang::version::{
    Argument, ArgumentValue, Arguments, AssetIndexRef, DownloadInfo, Downloads, JavaVersion,
    Library, LibraryDownloads, Logging, VersionJson,
};
pub use mojang::{DEFAULT_MANIFEST_URL, MojangConfig, MojangMetadata};
pub use neoforge::{
    NeoForgeConfig, NeoForgeCoordinate, NeoForgeFlavor, NeoForgeMetadata, legacy_game_version,
    neoforge_game_version,
};
pub use quilt::{QuiltConfig, QuiltMetadata};
pub use source::MetadataSource;
