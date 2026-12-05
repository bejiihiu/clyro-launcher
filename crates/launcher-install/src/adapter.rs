//! The loader adapter seam.
//!
//! The engine resolves game metadata, then asks one adapter to resolve its
//! loader-specific overlay and compile the plan. Loader names never appear in
//! engine code: adding a new loader means registering another adapter.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use launcher_metadata::{
    Argument, AssetIndex, FabricMetadata, InstallProfile, InstallerArchive, InstallerVersionJson,
    Library, LoaderProfile, LoaderVersion, ProfileLibrary, QuiltMetadata, VersionJson,
};
use launcher_resolver::{MergedVersion, Overlay, ResolvedDependencies};

use crate::error::InstallError;
use crate::fabric::FabricAdapter;
use crate::forge::ForgeAdapter;
use crate::neoforge::NeoForgeAdapter;
use crate::plan::{InstallPlan, PlannedProfile, PlannedRuntime, ProfileKind, flatten_profile};
use crate::quilt::QuiltAdapter;
use crate::request::InstallRequest;
use crate::vanilla::VanillaAdapter;

/// A loader document that overlays the vanilla parent.
#[derive(Debug, Clone)]
pub enum LoaderOverlayDocument {
    /// Fabric/Quilt profile JSON.
    Profile(Box<LoaderProfile>),
    /// Forge/NeoForge installer `version.json`.
    Installer(Box<InstallerVersionJson>),
}

impl LoaderOverlayDocument {
    /// Borrow as the resolver's overlay type.
    pub fn as_overlay(&self) -> Overlay<'_> {
        match self {
            Self::Profile(profile) => Overlay::Loader(profile),
            Self::Installer(version) => Overlay::Installer(version),
        }
    }
}

/// A verified installer archive plus the storage identity it was resolved into.
///
/// Adapters fetch and verify the jar; the engine records only the storage-relative
/// path and digest in the plan, so a resume reopens the same bytes.
#[derive(Debug, Clone)]
pub struct InstallerContext {
    /// Validated installer archive (profile + launch profile + entry checks).
    pub archive: InstallerArchive,
    /// Path relative to the installers storage root, `/` separated.
    pub relative_path: String,
    /// Lowercase SHA-1 the archive was verified against.
    pub sha1: String,
    /// Full Maven version (`1.20.1-47.4.10`, `21.1.268`).
    pub maven_version: String,
}

/// What an adapter resolved before planning.
#[derive(Debug, Clone, Default)]
pub struct ResolvedLoader {
    /// Pinned loader identity, absent for vanilla.
    pub loader: Option<crate::plan::LoaderRef>,
    /// Overlay to merge into the game version, absent for vanilla.
    pub overlay: Option<LoaderOverlayDocument>,
    /// Java major the loader/game pair requires, when the adapter resolved one.
    ///
    /// Vanilla leaves this `None` because its requirement comes straight from the
    /// game document. Loaders pin the same value in their resolution so callers can
    /// inspect a resolved loader without re-reading the game metadata.
    pub java_major: Option<u16>,
    /// Installer archive, for loaders that install through processors.
    pub installer: Option<Box<InstallerContext>>,
}

impl ResolvedLoader {
    /// Vanilla has no overlay.
    pub fn vanilla() -> Self {
        Self::default()
    }

    /// The Fabric/Quilt profile behind this resolution.
    pub fn profile(&self) -> Option<&LoaderProfile> {
        match &self.overlay {
            Some(LoaderOverlayDocument::Profile(profile)) => Some(profile),
            Some(LoaderOverlayDocument::Installer(_)) | None => None,
        }
    }

    /// Main class the loader installs, when the overlay is a loader profile.
    pub fn main_class(&self) -> Option<&str> {
        match &self.overlay {
            Some(LoaderOverlayDocument::Profile(profile)) => Some(profile.main_class.as_str()),
            Some(LoaderOverlayDocument::Installer(version)) => Some(version.main_class.as_str()),
            None => None,
        }
    }

    /// Loader game arguments to append after the vanilla ones.
    pub fn game_arguments(&self) -> &[Argument] {
        match &self.overlay {
            Some(LoaderOverlayDocument::Profile(profile)) => &profile.arguments.game,
            Some(LoaderOverlayDocument::Installer(version)) => version
                .arguments
                .as_ref()
                .map_or(&[], |arguments| arguments.game.as_slice()),
            None => &[],
        }
    }

    /// Loader JVM arguments to append after the vanilla ones.
    pub fn jvm_arguments(&self) -> &[Argument] {
        match &self.overlay {
            Some(LoaderOverlayDocument::Profile(profile)) => &profile.arguments.jvm,
            Some(LoaderOverlayDocument::Installer(version)) => version
                .arguments
                .as_ref()
                .map_or(&[], |arguments| arguments.jvm.as_slice()),
            None => &[],
        }
    }

    /// Loader profile libraries, in document order.
    pub fn libraries(&self) -> &[ProfileLibrary] {
        match &self.overlay {
            Some(LoaderOverlayDocument::Profile(profile)) => &profile.libraries,
            Some(LoaderOverlayDocument::Installer(_)) | None => &[],
        }
    }

    /// Installer launch libraries, in document order.
    pub fn installer_libraries(&self) -> &[Library] {
        match &self.overlay {
            Some(LoaderOverlayDocument::Installer(version)) => &version.libraries,
            Some(LoaderOverlayDocument::Profile(_)) | None => &[],
        }
    }

    /// Vanilla version the overlay inherits from.
    pub fn inherits_from(&self) -> Option<&str> {
        match &self.overlay {
            Some(LoaderOverlayDocument::Profile(profile)) => Some(profile.inherits_from.as_str()),
            Some(LoaderOverlayDocument::Installer(version)) => version.inherits_from.as_deref(),
            None => None,
        }
    }

    /// Java major the resolved loader needs, when known.
    pub fn java_requirement(&self) -> Option<u16> {
        self.java_major
    }

    /// Installer archive behind this resolution, when the loader installs through one.
    pub fn installer(&self) -> Option<&InstallerContext> {
        self.installer.as_deref()
    }

    /// Parsed `install_profile.json`.
    pub fn install_profile(&self) -> Option<&InstallProfile> {
        self.installer
            .as_deref()
            .map(|installer| installer.archive.install_profile())
    }

    /// Installer launch profile.
    pub fn installer_version(&self) -> Option<&InstallerVersionJson> {
        self.installer
            .as_deref()
            .map(|installer| installer.archive.version_json())
    }
}

/// Everything the adapter needs to compile a plan.
pub struct PlanContext<'a> {
    /// Original request.
    pub request: &'a InstallRequest,
    /// Generation the commit will produce.
    pub generation: u64,
    /// Raw game document.
    pub game: &'a VersionJson,
    /// Inheritance/overlay merged version.
    pub merged: &'a MergedVersion,
    /// Resolver output.
    pub dependencies: &'a ResolvedDependencies,
    /// Asset index, when the side needs assets.
    pub asset_index: Option<&'a AssetIndex>,
    /// Java requirement derived from metadata plus the request.
    pub runtime: &'a PlannedRuntime,
    /// Flattened profile document to store.
    pub profile: &'a PlannedProfile,
    /// What the adapter resolved.
    pub resolved: &'a ResolvedLoader,
    /// Host that serves asset objects.
    pub resources_base: &'a str,
}

/// One loader implementation.
#[async_trait]
pub trait LoaderAdapter: Send + Sync {
    /// Stable adapter id (`vanilla`, `fabric`, ...).
    fn id(&self) -> &'static str;

    /// Loader releases supported for one game version, newest first.
    ///
    /// Vanilla has no secondary versions, so its implementation returns an empty
    /// list rather than a fake entry.
    async fn available_versions(
        &self,
        game_version: &str,
    ) -> Result<Vec<LoaderVersion>, InstallError>;

    /// Resolve the adapter's metadata against a parsed game version.
    async fn resolve(
        &self,
        request: &InstallRequest,
        game: &VersionJson,
    ) -> Result<ResolvedLoader, InstallError>;

    /// Build the version document that is written into the version store.
    ///
    /// Vanilla writes the flattened merged document. Loader adapters override this
    /// to write an overlay-only derived profile whose `inheritsFrom` still points at
    /// the vanilla version, so the launch side merges parent arguments and libraries
    /// exactly once and keeps loader libraries first on the classpath.
    fn profile(
        &self,
        request: &InstallRequest,
        _game: &VersionJson,
        merged: &MergedVersion,
        resolved: &ResolvedLoader,
    ) -> Result<PlannedProfile, InstallError> {
        let kind = if resolved.overlay.is_some() {
            ProfileKind::Derived
        } else {
            ProfileKind::Vanilla
        };
        let loader = request.loader.as_ref().map(|loader| loader.id.as_str());
        let source = if request.loader.is_some() {
            self.id()
        } else {
            "mojang"
        };
        flatten_profile(merged, kind, loader, source)
    }

    /// Compile the deterministic installation plan.
    fn plan(&self, context: &PlanContext<'_>) -> Result<InstallPlan, InstallError>;
}

/// Adapter registry keyed by stable id.
#[derive(Clone)]
pub struct LoaderRegistry {
    adapters: BTreeMap<&'static str, Arc<dyn LoaderAdapter>>,
}

impl Default for LoaderRegistry {
    fn default() -> Self {
        let mut registry = Self {
            adapters: BTreeMap::new(),
        };
        registry.register(Arc::new(VanillaAdapter::new()));
        registry
    }
}

impl LoaderRegistry {
    /// A registry with the vanilla adapter already registered.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register the Fabric adapter.
    #[must_use]
    pub fn with_fabric(mut self, metadata: Arc<FabricMetadata>) -> Self {
        self.register(Arc::new(FabricAdapter::new(metadata)));
        self
    }

    /// Register the Quilt adapter.
    #[must_use]
    pub fn with_quilt(mut self, metadata: Arc<QuiltMetadata>) -> Self {
        self.register(Arc::new(QuiltAdapter::new(metadata)));
        self
    }

    /// Register the Forge adapter.
    ///
    /// Forge installs through its installer jar, so the adapter needs the shared
    /// downloader and storage to fetch, verify and place it.
    #[must_use]
    pub fn with_forge(
        mut self,
        metadata: Arc<launcher_metadata::ForgeMetadata>,
        downloads: Arc<launcher_download::DownloadManager>,
        storage: launcher_storage::LocalStorage,
    ) -> Self {
        self.register(Arc::new(ForgeAdapter::new(metadata, downloads, storage)));
        self
    }

    /// Register the NeoForge adapter.
    #[must_use]
    pub fn with_neoforge(
        mut self,
        metadata: Arc<launcher_metadata::NeoForgeMetadata>,
        downloads: Arc<launcher_download::DownloadManager>,
        storage: launcher_storage::LocalStorage,
    ) -> Self {
        self.register(Arc::new(NeoForgeAdapter::new(metadata, downloads, storage)));
        self
    }

    /// Register or replace an adapter. Returns the previous one, if any.
    pub fn register(&mut self, adapter: Arc<dyn LoaderAdapter>) -> Option<Arc<dyn LoaderAdapter>> {
        self.adapters.insert(adapter.id(), adapter)
    }

    /// Look up an adapter by id.
    pub fn get(&self, id: &str) -> Option<Arc<dyn LoaderAdapter>> {
        self.adapters.get(id).cloned()
    }

    /// Look up an adapter or return a typed unsupported error.
    pub fn require(&self, id: &str) -> Result<Arc<dyn LoaderAdapter>, InstallError> {
        self.get(id)
            .ok_or_else(|| InstallError::unsupported(format!("loader `{id}`")))
    }

    /// Registered ids in stable order.
    pub fn ids(&self) -> Vec<&'static str> {
        self.adapters.keys().copied().collect()
    }

    /// Number of registered adapters.
    pub fn len(&self) -> usize {
        self.adapters.len()
    }

    /// True when the registry is empty (it never is with the default constructor).
    pub fn is_empty(&self) -> bool {
        self.adapters.is_empty()
    }
}
