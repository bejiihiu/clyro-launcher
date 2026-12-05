//! Per-instance content (mods, packs, datapacks) and world management.
//!
//! Everything here works on the real game directory of an instance. Paths that
//! cross the facade boundary (a relative content path, a world name, a file name
//! from a download URL) go through the same lexical and canonical gates as the
//! rest of the launcher; nothing here trusts a caller-supplied path.
//!
//! Content files are never rewritten in place: a copy lands through
//! [`launcher_utils::copy_atomic`] and a directory is staged next to its final
//! name and renamed in. World backups are ordinary archives with a single-world
//! custom scope, so verification, retention and the archive safety gate are the
//! same code that already protects full instance backups.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use fastnbt::Value;
use launcher_backup::{
    BackupRequest, NoopObserver, WorldRestoreReport, manifest_targets_world, restore_world,
    validate_world_name, world_from_manifest, world_scope,
};
use launcher_core::{InstanceId, InstanceManifest};
use launcher_download::{DownloadPriority, DownloadTask};
use launcher_utils::{
    HashAlgorithm, OperationId, canonicalize_within, copy_atomic, hash_file, remove_dir_all_retry,
    remove_file_retry, safe_join, unique_temp_name, validate_relative_path,
};
use pack_core::LoaderType;
use pack_security::{SourceKind, TrustDecision, TrustViolation};
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::error::{ApiError, ApiErrorCode};
use crate::events::{LauncherEvent, MaintenancePhase};
use crate::launcher::Launcher;
use crate::storage::BackupInfo;

/// Largest level.dat this build will inflate before giving up on its metadata.
const MAX_LEVEL_DAT_BYTES: u64 = 8 * 1024 * 1024;
/// Cap on entries visited while sizing a directory, so a hostile save cannot
/// turn the list action into an unbounded walk.
const MAX_DIR_ENTRIES: usize = 20_000;

/// What a file under the game directory is.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum ContentKind {
    /// `mods/*.jar`.
    Mod,
    /// `resourcepacks/` files or directories.
    ResourcePack,
    /// `shaderpacks/` files or directories.
    ShaderPack,
    /// `datapacks/` and `saves/<world>/datapacks/`.
    Datapack,
    /// A file the launcher does not own; never produced by a scan of known roots.
    #[default]
    Other,
}

impl ContentKind {
    /// Every kind that has a dedicated game folder.
    pub const ALL: [Self; 4] = [
        Self::Mod,
        Self::ResourcePack,
        Self::ShaderPack,
        Self::Datapack,
    ];

    /// Stable wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mod => "mod",
            Self::ResourcePack => "resourcepack",
            Self::ShaderPack => "shaderpack",
            Self::Datapack => "datapack",
            Self::Other => "other",
        }
    }

    /// Human label for the UI.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Mod => "Mod",
            Self::ResourcePack => "Resource pack",
            Self::ShaderPack => "Shader pack",
            Self::Datapack => "Datapack",
            Self::Other => "Other",
        }
    }

    /// Game-relative folder a new file of this kind belongs in.
    pub const fn folder(self) -> Option<&'static str> {
        match self {
            Self::Mod => Some("mods"),
            Self::ResourcePack => Some("resourcepacks"),
            Self::ShaderPack => Some("shaderpacks"),
            Self::Datapack => Some("datapacks"),
            Self::Other => None,
        }
    }

    /// Accepted extension of a file that is installed as this kind.
    pub const fn extension(self) -> Option<&'static str> {
        match self {
            Self::Mod => Some("jar"),
            Self::ResourcePack | Self::ShaderPack | Self::Datapack => Some("zip"),
            Self::Other => None,
        }
    }

    /// Whether this kind may also be installed as a directory.
    pub const fn accepts_directory(self) -> bool {
        matches!(self, Self::ResourcePack | Self::ShaderPack | Self::Datapack)
    }
}

/// One classified file or pack directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContentItem {
    /// Path relative to the game directory, `/` separated.
    pub relative_path: String,
    /// What the folder/extension says this is.
    pub kind: ContentKind,
    /// Regular file size, or the summed size of a pack directory.
    pub size: u64,
    /// Lowercase SHA-256 for a file; `None` for a directory (a folder has no
    /// single content identity and the launcher refuses to invent one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Whether the entry is active (not renamed to `*.disabled`).
    pub enabled: bool,
    /// Name shown to the user, without the `.disabled` suffix.
    pub display_name: String,
    /// Where the entry came from, when the caller knows (a URL host, a local
    /// import label). Scans leave this empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Whether this row is a directory rather than one file.
    #[serde(default)]
    pub directory: bool,
}

/// One file or folder to add.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddContentRequest {
    /// Target instance.
    pub instance_id: String,
    /// Absolute paths of local files or pack directories.
    pub sources: Vec<PathBuf>,
    /// Folder the content belongs to.
    pub kind: ContentKind,
    /// Replace an existing entry with a different file instead of failing.
    #[serde(default)]
    pub replace: bool,
}

/// What an add action changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddContentOutcome {
    /// Entries now present in the game directory.
    pub installed: Vec<ContentItem>,
    /// Relative paths that were overwritten because `replace` was set.
    pub replaced: Vec<String>,
}

/// Trust facts for a content URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContentTrust {
    /// Normalized host.
    pub host: String,
    /// `trusted` or `unknown`.
    pub decision: String,
    /// Non-fatal policy notes (plain HTTP, unknown host, unsigned file).
    pub warnings: Vec<String>,
}

/// Add one content file downloaded from a URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddContentUrlRequest {
    /// Target instance.
    pub instance_id: String,
    /// Absolute http(s) URL.
    pub url: String,
    /// Folder the content belongs to.
    pub kind: ContentKind,
    /// File name to store under. Derived from the last URL segment when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    /// Expected lowercase SHA-256; the transfer fails when it does not match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_sha256: Option<String>,
    /// Replace an existing entry with a different file.
    #[serde(default)]
    pub replace: bool,
}

/// Result of a URL install.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddContentUrlOutcome {
    /// Installed entry.
    pub item: ContentItem,
    /// Policy decision for the source host.
    pub trust: ContentTrust,
}

/// An explicit CurseForge identity for one installed file.
///
/// The launcher never guesses these: a local jar has no CurseForge id until the
/// caller supplies the pair it already knows (for example from a pack manifest).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContentCurseForgeRef {
    /// Installed file, relative to the game directory.
    pub relative_path: String,
    /// Numeric CurseForge project id.
    pub project_id: u64,
    /// Numeric CurseForge file id currently installed.
    pub file_id: u64,
}

/// Which content to check for updates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CheckContentUpdatesRequest {
    /// Target instance.
    pub instance_id: String,
    /// CurseForge identities the caller already knows; absent means CurseForge
    /// is not consulted at all.
    #[serde(default)]
    pub curseforge: Vec<ContentCurseForgeRef>,
}

/// Outcome of an update lookup for one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentUpdateStatus {
    /// The installed bytes are the newest matching version.
    UpToDate,
    /// A newer compatible version exists.
    UpdateAvailable,
    /// The file is not known to the checked provider.
    Unknown,
    /// The provider call for this row failed; the message is on the row.
    Failed,
}

impl ContentUpdateStatus {
    /// Stable wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UpToDate => "up_to_date",
            Self::UpdateAvailable => "update_available",
            Self::Unknown => "unknown",
            Self::Failed => "failed",
        }
    }
}

/// One update lookup row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContentUpdateInfo {
    /// Installed file.
    pub relative_path: String,
    /// Installed file name.
    pub display_name: String,
    /// Installed SHA-1 used for the lookup.
    pub sha1: Option<String>,
    /// `modrinth` or `curseforge`.
    pub provider: String,
    /// Provider project id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// Provider project title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_title: Option<String>,
    /// Provider project slug, when published.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_slug: Option<String>,
    /// Version id currently installed, when the provider recognized the hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_version_id: Option<String>,
    /// Version number currently installed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_version: Option<String>,
    /// Newest compatible version id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_version_id: Option<String>,
    /// Newest compatible version number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_version: Option<String>,
    /// Result of the comparison.
    pub status: ContentUpdateStatus,
    /// Per-row failure or policy note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// One world directory under `saves/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorldInfo {
    /// Directory name.
    pub name: String,
    /// Path relative to the game directory.
    pub relative_path: String,
    /// Summed size of the world files.
    pub size: u64,
    /// Newest modification time in Unix seconds, when the filesystem reports one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_at: Option<i64>,
    /// `Data.LevelName` from `level.dat`, when readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level_name: Option<String>,
    /// `Data.LastPlayed` from `level.dat`, when readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_played: Option<i64>,
    /// `Data.GameType` from `level.dat`, when readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_type: Option<i32>,
}

/// One single-world archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorldBackupInfo {
    /// World the archive holds.
    pub world: String,
    /// Archive row.
    #[serde(flatten)]
    pub backup: BackupInfo,
}

/// Result of restoring one world.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorldRestoreOutcome {
    /// Final save directory.
    pub destination: PathBuf,
    /// Files written.
    pub files: u64,
    /// Bytes written.
    pub bytes: u64,
    /// Whether an existing save directory was moved aside.
    pub replaced: bool,
    /// Where the previous save directory was kept, when one was replaced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback: Option<PathBuf>,
}

impl WorldRestoreOutcome {
    fn from_report(report: WorldRestoreReport) -> Self {
        Self {
            destination: report.destination,
            files: report.files,
            bytes: report.bytes,
            replaced: report.replaced,
            rollback: report.rollback,
        }
    }
}

/// Classify a game-relative path by its folder name.
///
/// `Other` means the path is not under a content folder the launcher manages.
pub fn classify_content(relative_path: &str) -> ContentKind {
    let normalized = relative_path.replace('\\', "/");
    let parts: Vec<&str> = normalized
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    match parts.as_slice() {
        ["mods", ..] => ContentKind::Mod,
        ["resourcepacks", ..] => ContentKind::ResourcePack,
        ["shaderpacks", ..] => ContentKind::ShaderPack,
        ["datapacks", ..] => ContentKind::Datapack,
        ["saves", _, "datapacks", ..] => ContentKind::Datapack,
        _ => ContentKind::Other,
    }
}

impl Launcher {
    async fn manifest_and_game(
        &self,
        id: &InstanceId,
    ) -> Result<(InstanceManifest, PathBuf), ApiError> {
        let manifest = self.inner.instances.get(id).await?;
        let paths = self.inner.instances.paths(id)?;
        let game = paths.game_dir_for(&manifest.paths.game_directory)?;
        Ok((manifest, game))
    }

    /// Every managed content entry in the instance game directory.
    pub async fn list_content(&self, id: &InstanceId) -> Result<Vec<ContentItem>, ApiError> {
        let (_, game) = self.manifest_and_game(id).await?;
        tokio::task::spawn_blocking(move || scan_content(&game)).await?
    }

    /// Copy local files or pack directories into the matching game folder.
    pub async fn add_content(
        &self,
        request: AddContentRequest,
    ) -> Result<AddContentOutcome, ApiError> {
        let id = InstanceId::parse(&request.instance_id)?;
        let (_, game) = self.manifest_and_game(&id).await?;
        let kind = request.kind;
        let Some(folder) = kind.folder() else {
            return Err(ApiError::invalid("pick a content kind first"));
        };
        if request.sources.is_empty() {
            return Err(ApiError::invalid("no source paths were given"));
        }
        let target_dir = safe_join(&game, folder)?;
        std::fs::create_dir_all(&target_dir).map_err(|error| {
            ApiError::new(ApiErrorCode::Storage, format!("create {folder}: {error}"))
        })?;
        canonicalize_within(&game, &target_dir)?;

        let operation = OperationId::new();
        self.emit(LauncherEvent::Maintenance {
            operation,
            phase: MaintenancePhase::Started,
            done: 0,
            total: request.sources.len() as u64,
            detail: Some(format!("add {} content", kind.label())),
        });

        let sources = request.sources;
        let replace = request.replace;
        let worker = tokio::task::spawn_blocking(move || {
            let mut installed = Vec::new();
            let mut replaced = Vec::new();
            for source in sources {
                let (item, did_replace) = install_path(&game, &target_dir, kind, &source, replace)?;
                if did_replace {
                    replaced.push(item.relative_path.clone());
                }
                installed.push(item);
            }
            Ok::<_, ApiError>((installed, replaced))
        })
        .await;

        match worker {
            Ok(Ok((installed, replaced))) => {
                self.emit(LauncherEvent::Maintenance {
                    operation,
                    phase: MaintenancePhase::Finished,
                    done: installed.len() as u64,
                    total: installed.len() as u64,
                    detail: Some(format!("add {} content", kind.label())),
                });
                Ok(AddContentOutcome {
                    installed,
                    replaced,
                })
            }
            Ok(Err(error)) => {
                self.emit(LauncherEvent::Maintenance {
                    operation,
                    phase: MaintenancePhase::Failed,
                    done: 0,
                    total: 0,
                    detail: Some(error.message.clone()),
                });
                Err(error)
            }
            Err(error) => Err(ApiError::internal(format!(
                "content copy task failed: {error}"
            ))),
        }
    }

    /// Download one file and install it into the matching game folder.
    pub async fn add_content_from_url(
        &self,
        request: AddContentUrlRequest,
    ) -> Result<AddContentUrlOutcome, ApiError> {
        self.require_online()?;
        let id = InstanceId::parse(&request.instance_id)?;
        let (_, game) = self.manifest_and_game(&id).await?;
        let kind = request.kind;
        let Some(folder) = kind.folder() else {
            return Err(ApiError::invalid("pick a content kind first"));
        };

        let report = self
            .inner
            .modpack
            .trust_policy
            .evaluate_str(
                &request.url,
                SourceKind::DirectHttp,
                &self.inner.modpack.trust_store,
            )
            .map_err(trust_error)?;

        let file_name = request
            .file_name
            .clone()
            .or_else(|| url_file_name(&request.url))
            .ok_or_else(|| ApiError::invalid("the URL has no file name; enter one explicitly"))?;
        validate_relative_path(Path::new(&file_name))?;
        check_extension(kind, &file_name)?;

        let staging_root = self.inner.data_root.join("cache").join("content");
        std::fs::create_dir_all(&staging_root).map_err(|error| {
            ApiError::new(
                ApiErrorCode::Storage,
                format!("create content staging: {error}"),
            )
        })?;
        let staging = staging_root.join(unique_temp_name("content-download"));
        std::fs::create_dir_all(&staging).map_err(|error| {
            ApiError::new(
                ApiErrorCode::Storage,
                format!("create content staging: {error}"),
            )
        })?;
        let download_path = staging.join(&file_name);

        let mut task = DownloadTask::new(request.url.clone(), &download_path)
            .with_priority(DownloadPriority::Normal);
        if let Some(digest) = request.expected_sha256.as_deref() {
            task = task.with_expected_sha256(digest);
        }
        let task_id = task.id.clone();
        self.inner.downloads.enqueue(task).await?;
        let state = self.inner.downloads.wait(&task_id).await?;

        let result = async {
            if state != launcher_download::DownloadState::Completed {
                let detail = self
                    .inner
                    .downloads
                    .snapshot(&task_id)
                    .await
                    .and_then(|progress| progress.error)
                    .unwrap_or_else(|| format!("download ended as {}", state.as_str()));
                return Err(ApiError::new(
                    ApiErrorCode::Network,
                    format!("download failed: {detail}"),
                ));
            }

            let target_dir = safe_join(&game, folder)?;
            std::fs::create_dir_all(&target_dir).map_err(|error| {
                ApiError::new(ApiErrorCode::Storage, format!("create {folder}: {error}"))
            })?;
            canonicalize_within(&game, &target_dir)?;
            let game_for_task = game.clone();
            let target_for_task = target_dir.clone();
            let replace = request.replace;
            let source = download_path.clone();
            let (item, _) = tokio::task::spawn_blocking(move || {
                install_file(&game_for_task, &target_for_task, kind, &source, replace)
            })
            .await??;

            let trust = ContentTrust {
                host: report.host.clone(),
                decision: match report.decision {
                    TrustDecision::Trusted => "trusted".to_owned(),
                    TrustDecision::Unknown => "unknown".to_owned(),
                },
                warnings: report
                    .warnings
                    .iter()
                    .map(std::string::ToString::to_string)
                    .collect(),
            };
            Ok(AddContentUrlOutcome {
                item: ContentItem {
                    source: Some(format!("https://{}", report.host)),
                    ..item
                },
                trust,
            })
        }
        .await;

        let _ = std::fs::remove_dir_all(&staging);
        result
    }

    /// Rename one entry between its active name and `*.disabled`.
    pub async fn toggle_content(
        &self,
        id: &InstanceId,
        relative_path: &str,
    ) -> Result<ContentItem, ApiError> {
        let (_, game) = self.manifest_and_game(id).await?;
        let (absolute, kind) = content_path(&game, relative_path)?;
        let parent = absolute
            .parent()
            .ok_or_else(|| ApiError::invalid("content path has no parent directory"))?
            .to_path_buf();
        let name = absolute
            .file_name()
            .and_then(|value| value.to_str())
            .ok_or_else(|| ApiError::invalid("content path has no file name"))?
            .to_owned();
        let (renamed, enabled) = match strip_disabled(&name) {
            Some(base) => {
                let target = safe_join(&parent, base)?;
                canonicalize_within(&game, &target)?;
                if target.exists() {
                    return Err(ApiError::new(
                        ApiErrorCode::AlreadyExists,
                        format!("`{base}` already exists; delete it first"),
                    ));
                }
                std::fs::rename(&absolute, &target).map_err(|error| {
                    ApiError::new(
                        ApiErrorCode::Storage,
                        format!("enable `{relative_path}`: {error}"),
                    )
                })?;
                (target, true)
            }
            None => {
                let target = safe_join(&parent, format!("{name}.disabled"))?;
                canonicalize_within(&game, &target)?;
                if target.exists() {
                    return Err(ApiError::new(
                        ApiErrorCode::AlreadyExists,
                        format!("`{name}.disabled` already exists"),
                    ));
                }
                std::fs::rename(&absolute, &target).map_err(|error| {
                    ApiError::new(
                        ApiErrorCode::Storage,
                        format!("disable `{relative_path}`: {error}"),
                    )
                })?;
                (target, false)
            }
        };

        let parent_relative = relative_path
            .rsplit_once('/')
            .map(|(parent, _)| parent.to_owned());
        let new_name = renamed
            .file_name()
            .and_then(|value| value.to_str())
            .ok_or_else(|| ApiError::invalid("renamed content has no file name"))?;
        let new_relative = match parent_relative {
            Some(parent) => format!("{parent}/{new_name}"),
            None => new_name.to_owned(),
        };
        item_for_path(&renamed, &new_relative, kind, enabled)?
            .ok_or_else(|| ApiError::internal("renamed content disappeared"))
    }

    /// Delete one entry after an explicit confirmation.
    pub async fn delete_content(
        &self,
        id: &InstanceId,
        relative_path: &str,
        confirm: &crate::instance::Confirm,
    ) -> Result<(), ApiError> {
        confirm.check(id)?;
        let (_, game) = self.manifest_and_game(id).await?;
        let (absolute, _) = content_path(&game, relative_path)?;
        let meta = absolute.symlink_metadata().map_err(|error| {
            ApiError::new(
                ApiErrorCode::NotFound,
                format!("`{relative_path}` is not there: {error}"),
            )
        })?;
        if meta.is_dir() {
            remove_dir_all_retry(&absolute).map_err(|error| {
                ApiError::new(
                    ApiErrorCode::Storage,
                    format!("delete `{relative_path}`: {error}"),
                )
            })?;
        } else {
            remove_file_retry(&absolute).map_err(|error| {
                ApiError::new(
                    ApiErrorCode::Storage,
                    format!("delete `{relative_path}`: {error}"),
                )
            })?;
        }
        Ok(())
    }

    /// Look up installed jars against Modrinth (and CurseForge when explicit ids
    /// were supplied) and compare the newest compatible version.
    pub async fn check_content_updates(
        &self,
        request: CheckContentUpdatesRequest,
    ) -> Result<Vec<ContentUpdateInfo>, ApiError> {
        self.require_online()?;
        let id = InstanceId::parse(&request.instance_id)?;
        let (manifest, game) = self.manifest_and_game(&id).await?;
        let items = {
            let game = game.clone();
            tokio::task::spawn_blocking(move || scan_content(&game)).await??
        };

        let loader = manifest.loader.id.as_str().parse::<LoaderType>().ok();
        let game_version = manifest.game.version.clone();

        let mut rows = Vec::new();
        let mut explicit: HashMap<String, &ContentCurseForgeRef> = HashMap::new();
        for reference in &request.curseforge {
            explicit.insert(reference.relative_path.clone(), reference);
        }

        let mut jar_paths: Vec<(String, String, PathBuf)> = Vec::new();
        for item in items.iter().filter(|item| item.kind == ContentKind::Mod) {
            let Some(name) = Path::new(&item.relative_path)
                .file_name()
                .and_then(|v| v.to_str())
            else {
                continue;
            };
            let base = strip_disabled(name).unwrap_or(name);
            if !base.to_ascii_lowercase().ends_with(".jar") {
                continue;
            }
            let path = safe_join(&game, &item.relative_path)?;
            jar_paths.push((item.relative_path.clone(), item.display_name.clone(), path));
        }

        let sha1s = {
            let paths = jar_paths.clone();
            tokio::task::spawn_blocking(move || {
                let mut hashes = Vec::new();
                for (relative, _, path) in paths {
                    if let Ok(sha1) = hash_file(HashAlgorithm::Sha1, &path) {
                        hashes.push((relative, sha1));
                    }
                }
                hashes
            })
            .await?
        };

        let mut by_hash: HashMap<String, provider_modrinth::Version> = HashMap::new();
        let mut failed_hashes: HashSet<String> = HashSet::new();
        for chunk in sha1s.chunks(1000) {
            let hashes: Vec<String> = chunk.iter().map(|(_, sha1)| sha1.clone()).collect();
            if hashes.is_empty() {
                continue;
            }
            match self
                .inner
                .modpack
                .modrinth
                .versions_for_hashes(&hashes, HashAlgorithm::Sha1)
                .await
            {
                Ok(found) => by_hash.extend(found),
                Err(error) => {
                    for (relative, sha1) in chunk {
                        failed_hashes.insert(sha1.clone());
                        rows.push(ContentUpdateInfo {
                            relative_path: relative.clone(),
                            display_name: display_name(relative),
                            sha1: Some(sha1.clone()),
                            provider: "modrinth".to_owned(),
                            project_id: None,
                            project_title: None,
                            project_slug: None,
                            installed_version_id: None,
                            installed_version: None,
                            latest_version_id: None,
                            latest_version: None,
                            status: ContentUpdateStatus::Failed,
                            message: Some(error.to_string()),
                        });
                    }
                }
            }
        }

        let mut projects: HashMap<String, (String, String)> = HashMap::new();
        let mut versions: HashMap<String, Vec<provider_modrinth::Version>> = HashMap::new();
        for (relative, sha1) in &sha1s {
            if failed_hashes.contains(sha1) {
                continue;
            }
            let Some(installed) = by_hash.get(sha1) else {
                rows.push(update_row(
                    relative,
                    Some(sha1.clone()),
                    "modrinth",
                    None,
                    None,
                    ContentUpdateStatus::Unknown,
                    Some("not on Modrinth".to_owned()),
                ));
                continue;
            };
            let project_id = installed.project_id.clone();
            if !projects.contains_key(&project_id) {
                match self.inner.modpack.modrinth.project(&project_id).await {
                    Ok(project) => {
                        projects.insert(
                            project_id.clone(),
                            (project.title.clone(), project.slug.clone()),
                        );
                    }
                    Err(error) => {
                        rows.push(update_row(
                            relative,
                            Some(sha1.clone()),
                            "modrinth",
                            Some(project_id.clone()),
                            Some(installed.version_number.clone()),
                            ContentUpdateStatus::Failed,
                            Some(format!("project lookup failed: {error}")),
                        ));
                        continue;
                    }
                }
            }
            if !versions.contains_key(&project_id) {
                let filters = provider_modrinth::VersionFilters {
                    game_version: Some(game_version.clone()),
                    loader,
                };
                match self
                    .inner
                    .modpack
                    .modrinth
                    .project_versions(&project_id, &filters)
                    .await
                {
                    Ok(list) => {
                        versions.insert(project_id.clone(), list);
                    }
                    Err(error) => {
                        rows.push(update_row(
                            relative,
                            Some(sha1.clone()),
                            "modrinth",
                            Some(project_id.clone()),
                            Some(installed.version_number.clone()),
                            ContentUpdateStatus::Failed,
                            Some(format!("version lookup failed: {error}")),
                        ));
                        continue;
                    }
                }
            }
            let (title, slug) = projects.get(&project_id).cloned().unwrap_or_default();
            let latest = versions.get(&project_id).and_then(|list| list.first());
            let status = if latest.is_some_and(|latest| latest.id != installed.id) {
                ContentUpdateStatus::UpdateAvailable
            } else {
                ContentUpdateStatus::UpToDate
            };
            let mut row = update_row(
                relative,
                Some(sha1.clone()),
                "modrinth",
                Some(project_id.clone()),
                Some(installed.version_number.clone()),
                status,
                None,
            );
            row.project_title = (!title.is_empty()).then_some(title);
            row.project_slug = (!slug.is_empty()).then_some(slug);
            row.installed_version_id = Some(installed.id.clone());
            if let Some(latest) = latest {
                row.latest_version_id = Some(latest.id.clone());
                row.latest_version = Some(latest.version_number.clone());
            }
            rows.push(row);
        }

        for (relative, reference) in explicit {
            let Some(sha1) = sha1s
                .iter()
                .find(|(path, _)| path == &relative)
                .map(|(_, sha1)| sha1.clone())
            else {
                rows.push(update_row(
                    &relative,
                    None,
                    "curseforge",
                    Some(reference.project_id.to_string()),
                    Some(reference.file_id.to_string()),
                    ContentUpdateStatus::Unknown,
                    Some("the installed file is not present".to_owned()),
                ));
                continue;
            };
            match self
                .inner
                .modpack
                .curseforge
                .project(&reference.project_id.to_string())
                .await
            {
                Ok(project) => {
                    let files = self
                        .inner
                        .modpack
                        .curseforge
                        .project_files(
                            reference.project_id,
                            &provider_curseforge::FileFilters {
                                game_version: Some(game_version.clone()),
                                loader,
                            },
                            provider_curseforge::SearchPage {
                                page_size: 20,
                                ..provider_curseforge::SearchPage::default()
                            },
                        )
                        .await;
                    match files {
                        Ok(files) => {
                            let latest =
                                files.data.iter().max_by_key(|file| file.file_date.clone());
                            let status = if latest.is_some_and(|file| file.id != reference.file_id)
                            {
                                ContentUpdateStatus::UpdateAvailable
                            } else {
                                ContentUpdateStatus::UpToDate
                            };
                            let mut row = update_row(
                                &relative,
                                Some(sha1),
                                "curseforge",
                                Some(reference.project_id.to_string()),
                                Some(reference.file_id.to_string()),
                                status,
                                None,
                            );
                            row.project_title =
                                Some(project.name.clone()).filter(|v| !v.is_empty());
                            row.project_slug = Some(project.slug.clone()).filter(|v| !v.is_empty());
                            if let Some(latest) = latest {
                                row.latest_version_id = Some(latest.id.to_string());
                                let label = if !latest.display_name.is_empty() {
                                    latest.display_name.clone()
                                } else {
                                    latest.file_name.clone()
                                };
                                row.latest_version = (!label.is_empty()).then_some(label);
                            }
                            rows.push(row);
                        }
                        Err(error) => rows.push(update_row(
                            &relative,
                            Some(sha1),
                            "curseforge",
                            Some(reference.project_id.to_string()),
                            Some(reference.file_id.to_string()),
                            ContentUpdateStatus::Failed,
                            Some(format!("file lookup failed: {error}")),
                        )),
                    }
                }
                Err(error) => rows.push(update_row(
                    &relative,
                    Some(sha1),
                    "curseforge",
                    Some(reference.project_id.to_string()),
                    Some(reference.file_id.to_string()),
                    ContentUpdateStatus::Failed,
                    Some(format!("project lookup failed: {error}")),
                )),
            }
        }

        rows.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
        Ok(rows)
    }

    /// World directories under `game/saves`.
    pub async fn list_worlds(&self, id: &InstanceId) -> Result<Vec<WorldInfo>, ApiError> {
        let (_, game) = self.manifest_and_game(id).await?;
        tokio::task::spawn_blocking(move || scan_worlds(&game)).await?
    }

    /// Create a zip of exactly one world through the backup manager.
    pub async fn backup_world(
        &self,
        id: &InstanceId,
        world_name: &str,
    ) -> Result<BackupInfo, ApiError> {
        validate_world_name(world_name).map_err(ApiError::from)?;
        let (manifest, game) = self.manifest_and_game(id).await?;
        let paths = self.inner.instances.paths(id)?;
        let world = safe_join(&game, format!("saves/{world_name}"))?;
        let meta = world
            .symlink_metadata()
            .map_err(|error| ApiError::not_found(format!("world `{world_name}`: {error}")))?;
        if meta.file_type().is_symlink() {
            return Err(ApiError::invalid("world directories cannot be symlinks"));
        }
        if !meta.is_dir() {
            return Err(ApiError::not_found(format!(
                "world `{world_name}` is not a directory"
            )));
        }

        let scope =
            world_scope(&manifest.paths.game_directory, world_name).map_err(ApiError::from)?;
        let operation = OperationId::new();
        self.emit(LauncherEvent::Maintenance {
            operation,
            phase: MaintenancePhase::Started,
            done: 0,
            total: 0,
            detail: Some(format!("backup world {world_name}")),
        });
        let summary = self
            .inner
            .backups
            .create(
                paths.root(),
                &manifest,
                BackupRequest {
                    scope,
                    overwrite: false,
                },
                Arc::new(NoopObserver),
            )
            .await
            .map_err(|error| {
                self.emit(LauncherEvent::Maintenance {
                    operation,
                    phase: MaintenancePhase::Failed,
                    done: 0,
                    total: 0,
                    detail: Some(format!("backup world {world_name}: {error}")),
                });
                ApiError::from(error)
            })?;
        self.emit(LauncherEvent::Maintenance {
            operation,
            phase: MaintenancePhase::Finished,
            done: summary.size_bytes.unwrap_or(0),
            total: summary.size_bytes.unwrap_or(0),
            detail: Some(format!("backup world {world_name}")),
        });
        Ok(BackupInfo::from(summary))
    }

    /// Single-world archives of an instance, optionally one world only.
    pub async fn list_world_backups(
        &self,
        id: &InstanceId,
        world: Option<&str>,
    ) -> Result<Vec<WorldBackupInfo>, ApiError> {
        if let Some(world) = world {
            validate_world_name(world).map_err(ApiError::from)?;
        }
        let (manifest, _) = self.manifest_and_game(id).await?;
        let summaries = self.inner.backups.list(Some(id.as_str())).await?;
        let game_dir = manifest.paths.game_directory.clone();
        let wanted = world.map(str::to_owned);
        tokio::task::spawn_blocking(move || {
            let mut rows = Vec::new();
            for summary in summaries {
                let Ok(manifest) = launcher_backup::read_backup_manifest(&summary.path) else {
                    continue;
                };
                let Some(name) = world_from_manifest(&manifest, &game_dir) else {
                    continue;
                };
                if wanted.as_deref().is_some_and(|wanted| wanted != name) {
                    continue;
                }
                rows.push(WorldBackupInfo {
                    world: name,
                    backup: BackupInfo::from(summary),
                });
            }
            rows.sort_by_key(|row| std::cmp::Reverse(row.backup.created_at));
            Ok::<_, ApiError>(rows)
        })
        .await?
    }

    /// Restore one world from its archive, staging and verifying first.
    pub async fn restore_world(
        &self,
        id: &InstanceId,
        world_name: &str,
        backup_id: &str,
    ) -> Result<WorldRestoreOutcome, ApiError> {
        validate_world_name(world_name).map_err(ApiError::from)?;
        let (manifest, _) = self.manifest_and_game(id).await?;
        let paths = self.inner.instances.paths(id)?;
        let summaries = self.inner.backups.list(Some(id.as_str())).await?;
        let summary = summaries
            .into_iter()
            .find(|summary| summary.id == backup_id)
            .ok_or_else(|| ApiError::not_found(format!("backup `{backup_id}` was not found")))?;
        let archive = summary.path.clone();
        let root = paths.root().to_path_buf();
        let game_dir = manifest.paths.game_directory.clone();
        let world = world_name.to_owned();
        let backup_for_task = backup_id.to_owned();

        let report = tokio::task::spawn_blocking(move || {
            let manifest = launcher_backup::read_backup_manifest(&archive)?;
            if !manifest_targets_world(&manifest, &game_dir, &world)? {
                return Err(launcher_backup::BackupError::invalid_archive(format!(
                    "archive `{backup_for_task}` is not a backup of world `{world}`"
                )));
            }
            restore_world(&archive, &root, &game_dir, &world, &NoopObserver)
        })
        .await??;
        Ok(WorldRestoreOutcome::from_report(report))
    }

    /// Open one world folder through the operating system.
    pub async fn open_world_folder(
        &self,
        id: &InstanceId,
        world_name: &str,
    ) -> Result<(), ApiError> {
        validate_world_name(world_name).map_err(ApiError::from)?;
        let (_, game) = self.manifest_and_game(id).await?;
        let world = safe_join(&game, format!("saves/{world_name}"))?;
        let world = canonicalize_within(&game, &world)?;
        if !world.is_dir() {
            return Err(ApiError::not_found(format!(
                "world `{world_name}` is not a directory"
            )));
        }
        crate::instance::open_path(&world)
    }
}

fn trust_error(error: TrustViolation) -> ApiError {
    let message = match error {
        // the original value is a whole signed URL; never echo it back
        TrustViolation::InvalidUrl { .. } => "the URL could not be parsed".to_owned(),
        other => other.to_string(),
    };
    ApiError::new(
        ApiErrorCode::PackTrust,
        format!("content source rejected: {message}"),
    )
}

fn update_row(
    relative: &str,
    sha1: Option<String>,
    provider: &str,
    project_id: Option<String>,
    installed_version: Option<String>,
    status: ContentUpdateStatus,
    message: Option<String>,
) -> ContentUpdateInfo {
    ContentUpdateInfo {
        relative_path: relative.to_owned(),
        display_name: display_name(relative),
        sha1,
        provider: provider.to_owned(),
        project_id,
        project_title: None,
        project_slug: None,
        installed_version_id: None,
        installed_version,
        latest_version_id: None,
        latest_version: None,
        status,
        message,
    }
}

fn display_name(relative: &str) -> String {
    let name = Path::new(relative)
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or(relative);
    strip_disabled(name).unwrap_or(name).to_owned()
}

fn strip_disabled(name: &str) -> Option<&str> {
    let lower = name.to_ascii_lowercase();
    lower
        .strip_suffix(".disabled")
        .map(|_| &name[..name.len() - ".disabled".len()])
}

fn url_file_name(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let name = parsed.path_segments()?.rfind(|part| !part.is_empty())?;
    (!name.is_empty()).then(|| name.to_owned())
}

fn check_extension(kind: ContentKind, name: &str) -> Result<(), ApiError> {
    let Some(expected) = kind.extension() else {
        return Ok(());
    };
    let extension = Path::new(name)
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase);
    if extension.as_deref() == Some(expected) {
        Ok(())
    } else {
        Err(ApiError::invalid(format!(
            "{} expects a .{expected} file, got `{name}`",
            kind.label()
        )))
    }
}

/// Resolve a caller-supplied content path inside a known content folder.
fn content_path(game: &Path, relative_path: &str) -> Result<(PathBuf, ContentKind), ApiError> {
    validate_relative_path(Path::new(relative_path))?;
    let kind = classify_content(relative_path);
    if kind == ContentKind::Other {
        return Err(ApiError::invalid(format!(
            "`{relative_path}` is not inside a content folder"
        )));
    }
    let absolute = safe_join(game, relative_path)?;
    if absolute
        .symlink_metadata()
        .is_ok_and(|meta| meta.file_type().is_symlink())
    {
        return Err(ApiError::invalid("content entries cannot be symlinks"));
    }
    let absolute = canonicalize_within(game, &absolute)?;
    let meta = absolute
        .symlink_metadata()
        .map_err(|error| ApiError::not_found(format!("`{relative_path}` is not there: {error}")))?;
    if meta.file_type().is_symlink() {
        return Err(ApiError::invalid("content entries cannot be symlinks"));
    }
    Ok((absolute, kind))
}

fn scan_content(game: &Path) -> Result<Vec<ContentItem>, ApiError> {
    let mut items = Vec::new();
    for (root, kind) in [
        ("mods", ContentKind::Mod),
        ("resourcepacks", ContentKind::ResourcePack),
        ("shaderpacks", ContentKind::ShaderPack),
        ("datapacks", ContentKind::Datapack),
    ] {
        let directory = game.join(root);
        if directory.is_dir() {
            scan_root(game, &directory, kind, &mut items)?;
        }
    }

    let saves = game.join("saves");
    if let Ok(entries) = std::fs::read_dir(&saves) {
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() || !file_type.is_dir() {
                continue;
            }
            let datapacks = entry.path().join("datapacks");
            if datapacks.is_dir() {
                scan_root(game, &datapacks, ContentKind::Datapack, &mut items)?;
            }
        }
    }

    items.sort_by(|left, right| {
        left.kind
            .cmp(&right.kind)
            .then_with(|| left.relative_path.cmp(&right.relative_path))
    });
    Ok(items)
}

fn scan_root(
    game: &Path,
    directory: &Path,
    kind: ContentKind,
    items: &mut Vec<ContentItem>,
) -> Result<(), ApiError> {
    if kind == ContentKind::Mod {
        // loaders scan nested mod folders; keep that working
        for entry in WalkDir::new(directory)
            .follow_links(false)
            .max_depth(8)
            .into_iter()
            .filter_map(Result::ok)
        {
            if !entry.file_type().is_file() || entry.file_type().is_symlink() {
                continue;
            }
            let Some(relative) = relative_path(game, entry.path()) else {
                continue;
            };
            if ignored_name(&relative) {
                continue;
            }
            let enabled = !is_disabled(&relative);
            if let Some(item) = item_for_path(entry.path(), &relative, kind, enabled)? {
                items.push(item);
            }
        }
        return Ok(());
    }

    let Ok(entries) = std::fs::read_dir(directory) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let Some(relative) = relative_path(game, &entry.path()) else {
            continue;
        };
        if ignored_name(&relative) {
            continue;
        }
        let enabled = !is_disabled(&relative);
        if let Some(item) = item_for_path(&entry.path(), &relative, kind, enabled)? {
            items.push(item);
        }
    }
    Ok(())
}

fn item_for_path(
    absolute: &Path,
    relative: &str,
    kind: ContentKind,
    enabled: bool,
) -> Result<Option<ContentItem>, ApiError> {
    let meta = match absolute.symlink_metadata() {
        Ok(meta) => meta,
        Err(_) => return Ok(None),
    };
    if meta.file_type().is_symlink() {
        return Ok(None);
    }
    let (size, sha256, directory) = if meta.is_dir() {
        (directory_size(absolute), None, true)
    } else if meta.is_file() {
        let size = meta.len();
        let sha256 = hash_file(HashAlgorithm::Sha256, absolute).ok();
        (size, sha256, false)
    } else {
        return Ok(None);
    };
    Ok(Some(ContentItem {
        relative_path: relative.to_owned(),
        kind,
        size,
        sha256,
        enabled,
        display_name: display_name(relative),
        source: None,
        directory,
    }))
}

fn directory_size(path: &Path) -> u64 {
    let mut total = 0_u64;
    let mut seen = 0_usize;
    for entry in WalkDir::new(path)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
    {
        if entry.file_type().is_symlink() {
            continue;
        }
        if entry.file_type().is_file() {
            seen += 1;
            if seen > MAX_DIR_ENTRIES {
                break;
            }
            total = total.saturating_add(entry.metadata().map(|meta| meta.len()).unwrap_or(0));
        }
    }
    total
}

fn relative_path(game: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(game).ok()?;
    let text = relative.to_str()?;
    Some(text.replace('\\', "/"))
}

fn ignored_name(relative: &str) -> bool {
    relative
        .rsplit('/')
        .next()
        .is_some_and(|name| name.starts_with(".clyro-tmp-") || name == "desktop.ini")
}

fn is_disabled(relative: &str) -> bool {
    Path::new(relative)
        .file_name()
        .and_then(|value| value.to_str())
        .is_some_and(|name| strip_disabled(name).is_some())
}

fn install_path(
    game: &Path,
    target_dir: &Path,
    kind: ContentKind,
    source: &Path,
    replace: bool,
) -> Result<(ContentItem, bool), ApiError> {
    let meta = source
        .symlink_metadata()
        .map_err(|error| ApiError::not_found(format!("source `{}`: {error}", source.display())))?;
    if meta.file_type().is_symlink() {
        return Err(ApiError::invalid("source paths cannot be symlinks"));
    }
    if meta.is_file() {
        install_file(game, target_dir, kind, source, replace)
    } else if meta.is_dir() && kind.accepts_directory() {
        install_directory(game, target_dir, kind, source, replace)
    } else {
        Err(ApiError::invalid(format!(
            "`{}` is not a file the launcher can install as {}",
            source.display(),
            kind.label()
        )))
    }
}

fn install_file(
    game: &Path,
    target_dir: &Path,
    kind: ContentKind,
    source: &Path,
    replace: bool,
) -> Result<(ContentItem, bool), ApiError> {
    let name = source
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| ApiError::invalid("source path has no file name"))?;
    validate_relative_path(Path::new(name))?;
    check_extension(kind, name)?;

    let destination = safe_join(target_dir, name)?;
    canonicalize_within(game, &destination)?;
    let mut replaced = false;
    if destination.exists() {
        let meta = destination.symlink_metadata().map_err(|error| {
            ApiError::new(
                ApiErrorCode::Storage,
                format!("inspect `{}`: {error}", destination.display()),
            )
        })?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(ApiError::new(
                ApiErrorCode::AlreadyExists,
                format!("`{name}` already exists and is not a file"),
            ));
        }
        if !replace {
            let same = match hash_file(HashAlgorithm::Sha256, source) {
                Ok(source_hash) => hash_file(HashAlgorithm::Sha256, &destination)
                    .is_ok_and(|existing| existing == source_hash),
                Err(_) => false,
            };
            if same {
                let relative = relative_from(game, &destination)?;
                let item = item_for_path(&destination, &relative, kind, true)?
                    .ok_or_else(|| ApiError::internal("installed file disappeared"))?;
                return Ok((item, false));
            }
            return Err(ApiError::new(
                ApiErrorCode::AlreadyExists,
                format!("`{name}` already exists with different bytes; pass replace to overwrite"),
            ));
        }
        replaced = true;
    }

    copy_atomic(source, &destination).map_err(|error| {
        ApiError::new(
            ApiErrorCode::Storage,
            format!("copy `{name}` into the game directory: {error}"),
        )
    })?;
    let relative = relative_from(game, &destination)?;
    let item = item_for_path(&destination, &relative, kind, true)?
        .ok_or_else(|| ApiError::internal("installed file disappeared"))?;
    Ok((item, replaced))
}

fn install_directory(
    game: &Path,
    target_dir: &Path,
    kind: ContentKind,
    source: &Path,
    replace: bool,
) -> Result<(ContentItem, bool), ApiError> {
    let name = source
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| ApiError::invalid("source directory has no name"))?;
    validate_relative_path(Path::new(name))?;

    let staging = target_dir.join(unique_temp_name("content"));
    std::fs::create_dir_all(&staging).map_err(|error| {
        ApiError::new(ApiErrorCode::Storage, format!("stage `{name}`: {error}"))
    })?;

    let copied = copy_tree(source, &staging);
    if let Err(error) = copied {
        let _ = remove_dir_all_retry(&staging);
        return Err(error);
    }

    let destination = safe_join(target_dir, name)?;
    canonicalize_within(game, &destination)?;
    let mut replaced = false;
    if destination.exists() {
        if !replace {
            let _ = remove_dir_all_retry(&staging);
            return Err(ApiError::new(
                ApiErrorCode::AlreadyExists,
                format!("`{name}` already exists; pass replace to overwrite it"),
            ));
        }
        let rollback = target_dir.join(unique_temp_name("content-old"));
        std::fs::rename(&destination, &rollback).map_err(|error| {
            let _ = remove_dir_all_retry(&staging);
            ApiError::new(
                ApiErrorCode::Storage,
                format!("move `{name}` aside: {error}"),
            )
        })?;
        if let Err(error) = std::fs::rename(&staging, &destination) {
            let _ = std::fs::rename(&rollback, &destination);
            let _ = remove_dir_all_retry(&staging);
            return Err(ApiError::new(
                ApiErrorCode::Storage,
                format!("install `{name}`: {error}"),
            ));
        }
        let _ = remove_dir_all_retry(&rollback);
        replaced = true;
    } else if let Err(error) = std::fs::rename(&staging, &destination) {
        let _ = remove_dir_all_retry(&staging);
        return Err(ApiError::new(
            ApiErrorCode::Storage,
            format!("install `{name}`: {error}"),
        ));
    }

    let relative = relative_from(game, &destination)?;
    let item = item_for_path(&destination, &relative, kind, true)?
        .ok_or_else(|| ApiError::internal("installed directory disappeared"))?;
    Ok((item, replaced))
}

fn copy_tree(source: &Path, destination: &Path) -> Result<(), ApiError> {
    for entry in WalkDir::new(source)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
    {
        let path = entry.path();
        if path == source {
            continue;
        }
        let relative = path
            .strip_prefix(source)
            .map_err(|_| ApiError::invalid("source directory walked outside itself"))?;
        let relative_text = relative.to_string_lossy().replace('\\', "/");
        validate_relative_path(Path::new(&relative_text))?;
        let target = safe_join(destination, &relative_text)?;
        let file_type = entry.file_type();
        if file_type.is_symlink() {
            return Err(ApiError::invalid(format!(
                "`{relative_text}` is a symlink; pack folders cannot contain symlinks"
            )));
        }
        if file_type.is_dir() {
            std::fs::create_dir_all(&target).map_err(|error| {
                ApiError::new(
                    ApiErrorCode::Storage,
                    format!("create `{relative_text}`: {error}"),
                )
            })?;
        } else if file_type.is_file() {
            copy_atomic(path, &target).map_err(|error| {
                ApiError::new(
                    ApiErrorCode::Storage,
                    format!("copy `{relative_text}`: {error}"),
                )
            })?;
        } else {
            return Err(ApiError::invalid(format!(
                "`{relative_text}` is not a regular file"
            )));
        }
    }
    Ok(())
}

fn relative_from(game: &Path, path: &Path) -> Result<String, ApiError> {
    let relative = path
        .strip_prefix(game)
        .map_err(|_| ApiError::invalid("content escaped the game directory"))?;
    Ok(relative.to_string_lossy().replace('\\', "/"))
}

fn scan_worlds(game: &Path) -> Result<Vec<WorldInfo>, ApiError> {
    let saves = game.join("saves");
    let mut worlds = Vec::new();
    let Ok(entries) = std::fs::read_dir(&saves) else {
        return Ok(worlds);
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() || !file_type.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if validate_world_name(&name).is_err() {
            continue;
        }
        let directory = entry.path();
        let level = read_level_dat(&directory.join("level.dat"));
        let size = directory_size(&directory);
        let modified_at = newest_mtime(&directory);
        worlds.push(WorldInfo {
            relative_path: format!("saves/{name}"),
            name,
            size,
            modified_at,
            level_name: level.as_ref().and_then(|level| level.level_name.clone()),
            last_played: level.as_ref().and_then(|level| level.last_played),
            game_type: level.as_ref().and_then(|level| level.game_type),
        });
    }
    worlds.sort_by(|left, right| {
        right
            .last_played
            .unwrap_or(0)
            .cmp(&left.last_played.unwrap_or(0))
            .then_with(|| left.name.cmp(&right.name))
    });
    Ok(worlds)
}

fn newest_mtime(directory: &Path) -> Option<i64> {
    let mut newest: Option<SystemTime> = None;
    let mut seen = 0_usize;
    for entry in WalkDir::new(directory)
        .follow_links(false)
        .max_depth(4)
        .into_iter()
        .filter_map(Result::ok)
    {
        seen += 1;
        if seen > 512 {
            break;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if newest.is_none_or(|current| modified > current) {
            newest = Some(modified);
        }
    }
    newest.and_then(|time| {
        time.duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|duration| i64::try_from(duration.as_secs()).ok())
    })
}

/// Only the `Data` fields the list needs, so an unknown tag type elsewhere in
/// level.dat cannot fail the whole row.
#[derive(Debug, Default, Deserialize)]
struct LevelRoot {
    #[serde(rename = "Data", default)]
    data: LevelData,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct LevelData {
    #[serde(default)]
    level_name: Option<String>,
    #[serde(default)]
    last_played: Option<i64>,
    #[serde(default)]
    game_type: Option<i32>,
    #[serde(default, flatten)]
    _other: BTreeMap<String, Value>,
}

fn read_level_dat(path: &Path) -> Option<LevelData> {
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    let mut reader = std::io::BufReader::new(file);
    {
        use std::io::Read;
        let mut decoder = flate2::read::GzDecoder::new(&mut reader);
        let mut limited = (&mut decoder).take(MAX_LEVEL_DAT_BYTES + 1);
        limited.read_to_end(&mut bytes).ok()?;
    }
    if bytes.len() as u64 > MAX_LEVEL_DAT_BYTES {
        return None;
    }
    fastnbt::from_bytes::<LevelRoot>(&bytes)
        .ok()
        .map(|root| root.data)
}

/// Public re-export used by the UI to display the current file count of content.
pub fn content_counts(items: &[ContentItem]) -> BTreeMap<ContentKind, usize> {
    let mut counts = BTreeMap::new();
    for item in items {
        *counts.entry(item.kind).or_insert(0) += 1;
    }
    counts
}

/// Number of active and disabled content entries.
pub fn enabled_counts(items: &[ContentItem]) -> (usize, usize) {
    let enabled = items.iter().filter(|item| item.enabled).count();
    (enabled, items.len().saturating_sub(enabled))
}
