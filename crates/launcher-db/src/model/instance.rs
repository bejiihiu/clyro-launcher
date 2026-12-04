//! Instance index records: lifecycle state, the installation journal head and settings.

use super::install::InstallationState;
use super::text_enum;

text_enum! {
    /// Lifecycle state of an instance, mirrored from its on-disk manifest.
    pub enum InstanceState {
        /// Created but nothing resolved or downloaded yet.
        Created => "created",
        /// Resolving game and loader metadata.
        Resolving => "resolving",
        /// Downloading artifacts for the current plan.
        Downloading => "downloading",
        /// Running installation steps.
        Installing => "installing",
        /// Checking the installed files.
        Verifying => "verifying",
        /// Installed and launchable.
        Ready => "ready",
        /// Something failed; the error is on the installation head.
        Failed => "failed",
        /// Cancelled by the user.
        Cancelled => "cancelled",
        /// Applying a newer game or loader version.
        Updating => "updating",
        /// Repairing a damaged install.
        Repairing => "repairing",
        /// Install started but did not finish.
        Incomplete => "incomplete",
        /// Locked by another operation or a running process.
        Locked => "locked",
    }
}

/// Index row for one instance. The authoritative manifest still lives on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceRecord {
    /// Stable instance id, also the directory name under `instances/`.
    pub id: String,
    /// User-visible name.
    pub name: String,
    /// Minecraft version, e.g. `1.21.1`.
    pub game_version: String,
    /// Mojang channel: `release`, `snapshot`, `old_beta`, `old_alpha`.
    pub game_channel: String,
    /// Loader id such as `fabric` or `neoforge`; `None` for vanilla.
    pub loader_id: Option<String>,
    /// Loader version, when a loader is used.
    pub loader_version: Option<String>,
    /// Current lifecycle state.
    pub state: InstanceState,
    /// Installation generation the manifest currently points at.
    pub generation: i64,
    /// Unix seconds when the instance was created.
    pub created_at: i64,
    /// Unix seconds of the last row update.
    pub updated_at: i64,
    /// Unix seconds of the last launch, when known.
    pub last_played_at: Option<i64>,
}

/// Head of the installation journal for one instance.
///
/// The full history lives in `installations`; this row answers "what is installed right now".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceInstallationRecord {
    /// Instance this head belongs to (primary key).
    pub instance_id: String,
    /// Latest installation attempt, when one exists.
    pub installation_id: Option<String>,
    /// Live generation. Bumped only after a successful commit.
    pub generation: i64,
    /// State of the live installation.
    pub status: InstallationState,
    /// Unix seconds of the last update.
    pub updated_at: i64,
    /// Unix seconds when this generation was committed.
    pub committed_at: Option<i64>,
    /// Last error, cleared on a successful transition.
    pub error: Option<String>,
}

/// One per-instance setting. The value is an opaque JSON document chosen by the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceSettingRecord {
    /// Owning instance.
    pub instance_id: String,
    /// Setting key, unique per instance.
    pub key: String,
    /// Opaque JSON text.
    pub value_json: String,
    /// Unix seconds of the last write.
    pub updated_at: i64,
}
