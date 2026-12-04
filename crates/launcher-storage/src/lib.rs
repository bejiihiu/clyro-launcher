//! Content-addressed storage engine.
//!
//! One implementation of the shared object store, assets, libraries, versions,
//! runtimes, instance links, transactional commits and garbage collection. Every
//! artifact is registered only after size and SHA-256 verification.
//!
//! # Layout
//!
//! ```text
//! <data root>/
//!   storage.json                      root configuration
//!   instances/<id>/
//!   storage/objects/<algo>/<ab>/<rest>
//!   storage/assets/objects/<ab>/<rest>
//!   storage/assets/indexes/<id>.json
//!   storage/libraries/<group>/<artifact>/<version>/<file>
//!   storage/versions/vanilla/<id>/
//!   storage/versions/derived/<loader>/<id>/
//!   storage/runtimes/<os>-<arch>/java-<major>/
//!   storage/natives/<instance>/<launch>/
//! ```
//!
//! # Concurrency
//!
//! A put takes a per-hash async lock for tasks in this process and a lock file
//! under the target root for other processes. The file is streamed to a temp
//! name on the same volume, hashed while writing, synced, and only then renamed
//! into its shard. A hash mismatch removes the temp file and never creates a
//! final object.
//!
//! # Scope
//!
//! The crate covers layout, roots, the manager, the CAS, links, references,
//! asset plans and legacy trees, maven libraries, version profiles, managed
//! runtimes, per-launch natives, immutable materialization into instances, a
//! read-only integrity scan, transactional generation commits, garbage
//! collection and transactional storage-root relocation.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod maintenance;

pub mod cas;
pub mod error;
pub mod gc;
pub mod layout;
pub mod links;
pub mod manager;
pub mod migrations;
pub mod references;
pub mod relocate;
pub mod roots;
pub mod transactions;

pub mod assets;
pub mod integrity;
pub mod libraries;
pub mod materialize;
pub mod natives;
pub mod runtimes;
pub mod versions;

pub use assets::{
    ASSET_INDEX_EXTENSION, AssetAvailability, AssetFailure, AssetIndex, AssetMaterialization,
    AssetObject, AssetPlan, AssetRepairPlan, RESOURCES_DIR, TreeStatus, VIRTUAL_DIR, load_index,
    materialize_resources, materialize_virtual, offline_availability, plan, read_index_bytes,
    repair_plan, resources_root, store_index, verify_object, virtual_asset_root,
};
pub use cas::CasStore;
pub use error::{ErrorCategory, ErrorContext, Recoverability, StorageError, SuggestedAction};
pub use gc::{
    GarbageCollector, GcCandidate, GcControl, GcPlan, GcReport, GcSkipReason, GcSkipped,
    RetentionPolicy, hold_maintenance_lock,
};
pub use integrity::{
    ExpectedArtifact, GenerationCheck, IntegrityCode, IntegrityCounts, IntegrityFinding,
    IntegrityReport, IntegrityRequest, IntegrityScanner, RepairAction, RuntimeExpectation,
    Severity,
};
pub use launcher_db::{
    ArtifactRecord, ArtifactReferenceRecord, ArtifactVerificationRecord, RuntimeImageType,
    RuntimeRecord, RuntimeSource, StorageCategory, VerificationStatus,
};
pub use layout::{
    MavenCoordinate, STORAGE_CONFIG_FILE, StorageLayout, VersionKind, asset_index_path,
    asset_index_relative_path, asset_path, asset_relative_path, category_subpath,
    derived_version_path, derived_version_relative_path, instance_path, instance_relative_path,
    library_path, library_relative_path, natives_launch_dir, natives_relative_path, object_path,
    object_relative_path, runtime_path, runtime_platform, runtime_relative_path, version_path,
    version_relative_path,
};
pub use libraries::{
    LibraryArtifact, LibraryCheck, LibraryConflict, LibraryConflictKind, LibraryList,
    LibraryStatus, LibraryVerification, artifact_destination, classifier_from_os_map,
    classpath_paths, dedupe_libraries, legacy_library_candidates, native_classifier,
    native_classifier_candidates, normalize_arch, normalize_os, verify_libraries,
};
pub use links::{LinkMethod, LinkPolicy, link_into, reflink_supported, unlink};
pub use manager::{LocalStorage, StorageManager};
pub use materialize::{
    MaterializeOptions, MaterializeOutcome, OverwriteMode, materialize, materialize_copy,
    materialize_external,
};
pub use migrations::{MigrationAudit, MigrationPlan};
pub use natives::{
    NATIVE_EXTENSIONS, NativeExtractionReport, NativeFile, NativeJarSpec, NativeLimits,
    NativeWorkspace,
};
pub use references::{MAX_OWNER_ID_LEN, MAX_REFERENCE_TOKEN_LEN, ReferenceManager, ReferenceOwner};
pub use relocate::{
    NoopObserver, RelocationEvent, RelocationObserver, RelocationPhase, RelocationPlan,
    RelocationReport, RelocationRequest, Relocator,
};
pub use roots::{
    CURRENT_SCHEMA_VERSION, MAX_ROOT_ID_LEN, MAX_ROOT_NAME_CHARS, RootHealth, StorageConfig,
    StorageRoot, choose_destination, choose_destination_with,
};
pub use runtimes::{
    RUNTIME_MANIFEST_FILE, RUNTIME_MANIFEST_SCHEMA, RegisteredRuntime, RuntimeFile,
    RuntimeManifest, RuntimeRegistration, RuntimeRegistry, RuntimeVerification, find_java_binary,
};
pub use transactions::{
    ACTIVE_GENERATION_FILE, ActiveGeneration, ActiveTransaction, CommitOutcome, GENERATIONS_DIR,
    InstallTransaction, JOURNAL_FILE, JOURNAL_SCHEMA_VERSION, RecoveryAction, RecoveryEntry,
    RecoveryReport, StagedFile, StepState, TRANSACTIONS_DIR, TransactionJournal,
    TransactionManager, TransactionSpec, TransactionState, TransactionStep, active_generation_path,
    generation_dir_path, read_active_generation,
};
pub use versions::{
    StoredVersion, VERSION_ENVELOPE_SCHEMA, VERSION_META_FILE, VERSION_RAW_FILE, VersionEnvelope,
    VersionInventory, VersionLocation, VersionSummary, VersionVerification, list, load, read_raw,
    remove, store, verify,
};
