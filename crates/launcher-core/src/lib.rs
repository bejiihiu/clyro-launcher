//! Core instance domain.
//!
//! Holds the instance model, manifest schema, lifecycle state machine and the
//! domain events other crates react to. Persistence goes through `launcher-db`;
//! this crate must not know about HTTP, archives or the UI.
//!
//! # Layout
//!
//! ```text
//! instances/<id>/
//!   instance.json          authoritative manifest
//!   state/
//!     installation.json    installation head written by the install engine
//!     runtime.json         runtime selection written by the runtime manager
//!   game/
//!     mods/ config/ saves/ resourcepacks/ shaderpacks/
//!     screenshots/ logs/ crash-reports/ options.txt
//! ```
//!
//! The manifest is the source of truth. The `instances` row is a derived index
//! for listing and status queries; [`InstanceManager`] writes it after the
//! manifest and never uses it to reconstruct a manifest.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod error;
pub mod events;
pub mod ids;
pub mod manager;
pub mod manifest;
pub mod paths;
pub mod settings;
pub mod state;

pub use error::{ErrorCategory, ErrorContext, InstanceError, Recoverability, SuggestedAction};
pub use events::{BroadcastEventSink, DomainEvent, EventContext, EventSink};
pub use ids::{IdError, InstallationId, InstanceId, MAX_INSTANCE_ID_LEN, TransactionId};
pub use manager::{
    CreateInstanceRequest, INSTANCES_DIR, InstanceManager, InstanceMetadataUpdate, InstanceStatus,
    InstanceSummary, LOCKS_DIR, OWNER_TYPE_INSTANCE, ValidationIssue, ValidationIssueKind,
    ValidationReport,
};
pub use manifest::{
    GameChannel, GameSpec, InstallationSpec, InstanceManifest, LoaderId, LoaderIdError, LoaderSpec,
    MANIFEST_SCHEMA_VERSION, MAX_MEMORY_MIB, MAX_NAME_CHARS, MIN_MEMORY_MIB, ManifestError,
    MemorySpec, PackLink, PackMode, PathsSpec, RuntimeSpec, RuntimeStrategy,
};
pub use paths::{
    GAME_DIR, GAME_SUBDIRS, INSTALLATION_STATE_FILE, InstancePaths, MANIFEST_FILE,
    RUNTIME_STATE_FILE, STATE_DIR,
};
pub use settings::{
    InstanceSettings, MAX_ENV_VALUE_BYTES, MAX_ENV_VARS, MAX_WINDOW_EDGE, SETTINGS_KEY,
    WindowSettings,
};
pub use state::{InstanceState, StateParseError, StateTransitionError};
