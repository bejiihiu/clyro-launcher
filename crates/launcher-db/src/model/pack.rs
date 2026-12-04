//! Modpack aggregate: packs, releases, per-instance installs, sync state and remotes.

use super::text_enum;

text_enum! {
    /// Where a pack was imported from.
    pub enum PackSourceType {
        /// Authored locally.
        Local => "local",
        /// Backed by a Git repository.
        Git => "git",
        /// Imported from Modrinth.
        Modrinth => "modrinth",
        /// Imported from CurseForge.
        Curseforge => "curseforge",
        /// Imported from a Prism/MultiMC instance.
        Prism => "prism",
        /// Imported from a packwiz project.
        Packwiz => "packwiz",
    }
}

text_enum! {
    /// Release channel of a pack release.
    pub enum PackChannel {
        /// Recommended build.
        Stable => "stable",
        /// Public test build.
        Beta => "beta",
        /// Early build.
        Alpha => "alpha",
        /// Local/dev build.
        Dev => "dev",
    }
}

text_enum! {
    /// How an instance follows its pack.
    pub enum PackInstallMode {
        /// Imported once, no tracking.
        Snapshot => "snapshot",
        /// Checks for updates, applies only after confirmation.
        Track => "track",
        /// Applies managed-file updates automatically with a rollback snapshot.
        AutoUpdate => "auto_update",
    }
}

text_enum! {
    /// State of an instance's pack subscription.
    pub enum PackInstallState {
        /// Install plan is running.
        Installing => "installing",
        /// Installed and in sync with the base release.
        Ready => "ready",
        /// Update or sync in progress.
        Updating => "updating",
        /// Last operation failed.
        Failed => "failed",
    }
}

text_enum! {
    /// Merge policy for one file during sync.
    pub enum FilePolicy {
        /// Owned by the pack; updates overwrite local copies.
        Managed => "managed",
        /// Owned by the user; never touched.
        UserData => "user_data",
        /// Three-way merge when both sides changed.
        Mergeable => "mergeable",
        /// Keep the local copy, no matter what the pack says.
        Preserve => "preserve",
        /// Recreated from runtime metadata (assets, libraries).
        Generated => "generated",
    }
}

text_enum! {
    /// Three-way sync outcome for one file.
    pub enum SyncState {
        /// Base, local and remote agree.
        InSync => "in_sync",
        /// Only the local copy changed.
        LocalChanged => "local_changed",
        /// Only the remote copy changed.
        RemoteChanged => "remote_changed",
        /// Both changed differently; the user must choose.
        Conflict => "conflict",
        /// Recorded but not compared yet.
        Pending => "pending",
    }
}

text_enum! {
    /// Kinds of remote a pack can be published to.
    pub enum RepositoryProviderKind {
        /// Plain Git remote.
        Git => "git",
        /// GitHub release repository.
        Github => "github",
        /// GitLab release repository.
        Gitlab => "gitlab",
    }
}

/// A pack in the local library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackRecord {
    /// Opaque pack id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// URL-safe identifier, unique when set.
    pub slug: Option<String>,
    /// Long description.
    pub description: Option<String>,
    /// Where the pack came from.
    pub source_type: PackSourceType,
    /// Remote URL or local path the pack tracks.
    pub source_url: Option<String>,
    /// Unix seconds when the pack was added.
    pub created_at: i64,
    /// Unix seconds of the last metadata update.
    pub updated_at: i64,
}

/// A published (or draft) release of a pack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackReleaseRecord {
    /// Opaque release id.
    pub id: String,
    /// Owning pack.
    pub pack_id: String,
    /// Semver version.
    pub version: String,
    /// Release channel.
    pub channel: PackChannel,
    /// Git tag or commit this release was built from.
    pub commit_ref: Option<String>,
    /// Digest of the lockfile shipped with the release.
    pub lock_digest: Option<String>,
    /// Frozen pack manifest, opaque JSON.
    pub manifest_json: Option<String>,
    /// Unix seconds when the release was published.
    pub published_at: Option<i64>,
    /// Unix seconds when the row was created.
    pub created_at: i64,
}

/// The subscription head linking an instance to a pack.
///
/// `base_release_id` is the "base" leg of the next three-way sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackInstallRecord {
    /// Opaque install id.
    pub id: String,
    /// Instance this subscription belongs to; unique, one pack per instance.
    pub instance_id: String,
    /// Pack being followed.
    pub pack_id: String,
    /// Release currently installed.
    pub release_id: Option<String>,
    /// Release the local files were last known to match.
    pub base_release_id: Option<String>,
    /// Tracking mode.
    pub mode: PackInstallMode,
    /// Current state.
    pub state: PackInstallState,
    /// Digest of the installed lockfile.
    pub lock_digest: Option<String>,
    /// Unix seconds when the pack was installed.
    pub installed_at: i64,
    /// Unix seconds of the last sync/update.
    pub updated_at: i64,
}

/// Per-file sync bookkeeping for one pack install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackSyncStateRecord {
    /// Opaque row id.
    pub id: String,
    /// Owning pack install.
    pub pack_install_id: String,
    /// Path relative to the instance game directory.
    pub file_path: String,
    /// Merge policy for this file.
    pub policy: FilePolicy,
    /// Hash recorded for the base release.
    pub base_hash: Option<String>,
    /// Hash currently on disk.
    pub local_hash: Option<String>,
    /// Hash in the new remote release.
    pub remote_hash: Option<String>,
    /// Comparison result.
    pub state: SyncState,
    /// Unix seconds of the last comparison.
    pub updated_at: i64,
}

/// A remote a pack is published to or fetched from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackRepositoryRecord {
    /// Opaque repository link id.
    pub id: String,
    /// Pack this remote belongs to.
    pub pack_id: String,
    /// Provider kind.
    pub provider: RepositoryProviderKind,
    /// Remote URL.
    pub url: String,
    /// Branch used when none is selected.
    pub default_branch: Option<String>,
    /// Credential-store lookup key; never the secret itself.
    pub credential_ref: Option<String>,
    /// Unix seconds of the last successful fetch/publish.
    pub last_synced_at: Option<i64>,
    /// Unix seconds when the link was added.
    pub created_at: i64,
}
