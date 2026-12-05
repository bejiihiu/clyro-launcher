//! app state and the behaviour the launcher actually has.
//!
//! every side effect goes through [`LauncherClient`]; this module only decides what
//! the user sees, which command to send, and how a typed result lands back in
//! [`AppState`]. there is no mock service and no seed data: the first frame is a real
//! loading state, an empty library is a real empty library.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{Context, Keystroke, Pixels, Point, Window};
use launcher_api::CancelToken;
use launcher_api::{
    AddContentRequest, AddContentUrlRequest, AddStorageRootRequest, ApiError, ApiErrorCode,
    BackupRetentionRequest, BackupScope, CheckContentUpdatesRequest, CloneInstanceRequest, Confirm,
    ContentKind, CreateBackupRequest, CreateInstanceRequest, DeviceCodePrompt,
    DownloadPriorityView, DownloadRequest, ExportInstanceRequest, ExportMode, GameRef,
    ImportInstanceRequest, InstallOptions, InstallRequest, InstallSide, InstanceId,
    JavaInstallRequest, JavaVendor, LaunchOptions, LoaderRequest, MemorySpec, NetworkUpdate,
    PackExportOptions, PackForkRequest, PackInstallPackRequest, PackPublishRepository,
    PackPublishRequest, PackRemoteLink, PackReviewOptions, PackSearchRequest, PackSyncRequest,
    PackSyncResult, ProcessorConsent, RelocateRequest, RestoreBackupRequest, RestoreTarget,
    RuntimePreference, StorageCategory, UpdateStorageRootRequest,
};
use std::path::PathBuf;
use uuid::Uuid;

pub use crate::app_state::ToastTone;
use crate::app_state::{
    self, Account, AppState, Download, GameVersion, InstallationJob, InstallationJobKind, Instance,
    IntegrityView, LoadState, Loader, LogLevelFilter, PackDetectionRow, PackExportState,
    PackForkDraft, PackImportState, PackInstallState, PackProjectRow, PackPublishDraft,
    PackUpdateRow, PackVersionRow, Refresh, Snapshot, VersionChannel, VersionPrefill, error_text,
};
use crate::client::{LauncherClient, MicrosoftLogin, NetworkDraft};
use crate::icons;

/// Sidebar destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nav {
    Instances,
    Installations,
    Downloads,
    Modpacks,
    Versions,
    Java,
    Accounts,
    Storage,
    Backups,
    Diagnostics,
    Settings,
}

impl Nav {
    pub const LIBRARY: [Nav; 3] = [Nav::Instances, Nav::Installations, Nav::Downloads];
    pub const MANAGE: [Nav; 4] = [Nav::Modpacks, Nav::Versions, Nav::Java, Nav::Accounts];
    pub const SYSTEM: [Nav; 3] = [Nav::Storage, Nav::Backups, Nav::Diagnostics];

    pub fn label(self) -> &'static str {
        match self {
            Nav::Instances => "Instances",
            Nav::Installations => "Installations",
            Nav::Downloads => "Downloads",
            Nav::Modpacks => "Modpacks",
            Nav::Versions => "Versions",
            Nav::Java => "Java",
            Nav::Accounts => "Accounts",
            Nav::Storage => "Storage",
            Nav::Backups => "Backups",
            Nav::Diagnostics => "Diagnostics",
            Nav::Settings => "Settings",
        }
    }

    pub fn icon(self) -> &'static [u8] {
        match self {
            Nav::Instances => icons::GRID,
            Nav::Installations => icons::FORK,
            Nav::Downloads => icons::DOWNLOAD,
            Nav::Modpacks => icons::LAYERS,
            Nav::Versions => icons::CUBE,
            Nav::Java => icons::PLAY,
            Nav::Accounts => icons::USER,
            Nav::Storage => icons::LAYERS,
            Nav::Backups => icons::CLOCK,
            Nav::Diagnostics => icons::INFO,
            Nav::Settings => icons::SETTINGS,
        }
    }

    pub fn blurb(self) -> &'static str {
        match self {
            Nav::Instances => "Your Minecraft environments.",
            Nav::Installations => "Every installed environment and its launch state.",
            Nav::Downloads => "Real transfers from the launcher download queue.",
            Nav::Modpacks => "Pack import, sync and publishing.",
            Nav::Versions => "Game and loader catalogs published by the metadata services.",
            Nav::Java => "Discovered, managed and custom Java runtimes.",
            Nav::Accounts => "Microsoft accounts and offline profiles.",
            Nav::Storage => "Storage roots, relocation and garbage collection.",
            Nav::Backups => "Instance archives, exports, imports and integrity repair.",
            Nav::Diagnostics => "Logs, metrics and a redacted support bundle.",
            Nav::Settings => "How Clyro launches, stores and maintains your library.",
        }
    }
}

/// Card grid or dense list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewMode {
    Grid,
    List,
}

/// Focused control.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    None,
    Search,
    VersionSearch,
    DiagSearch,
    Proxy,
    Modal(Field),
    Account,
    ClientId,
    Pack(PackField),
    Aux(AuxField),
}

/// Which modpack surface is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackTab {
    Discover,
    Installed,
    Publish,
}

impl PackTab {
    /// Tab label.
    pub fn label(self) -> &'static str {
        match self {
            PackTab::Discover => "Discover",
            PackTab::Installed => "Installed",
            PackTab::Publish => "Publish",
        }
    }
}

/// Which details-panel surface is open.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DetailsTab {
    #[default]
    Overview,
    Content,
    Worlds,
}

impl DetailsTab {
    /// Tab label.
    pub fn label(self) -> &'static str {
        match self {
            DetailsTab::Overview => "Overview",
            DetailsTab::Content => "Content",
            DetailsTab::Worlds => "Worlds",
        }
    }
}

/// Floating pack dialogs, each rendered from the state it belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackOverlay {
    Review,
    Consent,
    Export,
    Update,
    Fork,
}

/// Text fields on the maintenance dialogs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuxField {
    DownloadUrl,
    DownloadTarget,
    DownloadSize,
    DownloadSha1,
    DownloadSha256,
    ContentSource,
    ContentUrl,
    ContentFileName,
    RootName,
    RootPath,
    RelocateTargetId,
    RelocatePath,
    ExportDestination,
    ImportSource,
    BundleDestination,
}

impl AuxField {
    pub fn label(self) -> &'static str {
        match self {
            AuxField::DownloadUrl => "URL",
            AuxField::DownloadTarget => "Destination path",
            AuxField::DownloadSize => "Expected size (bytes)",
            AuxField::DownloadSha1 => "SHA-1",
            AuxField::DownloadSha256 => "SHA-256",
            AuxField::ContentSource => "File or folder path",
            AuxField::ContentUrl => "File URL",
            AuxField::ContentFileName => "Stored file name",
            AuxField::RootName => "Root name",
            AuxField::RootPath => "Absolute path",
            AuxField::RelocateTargetId => "New root id",
            AuxField::RelocatePath => "New absolute path",
            AuxField::ExportDestination => "Archive path",
            AuxField::ImportSource => "Archive or directory",
            AuxField::BundleDestination => "Bundle path",
        }
    }

    pub fn placeholder(self) -> &'static str {
        match self {
            AuxField::DownloadUrl => "https://example.invalid/file.jar",
            AuxField::DownloadTarget => "C:\\Users\\me\\Downloads\\file.jar",
            AuxField::DownloadSize => "optional, bytes",
            AuxField::DownloadSha1 => "optional, 40 hex characters",
            AuxField::DownloadSha256 => "optional, 64 hex characters",
            AuxField::ContentSource => "C:\\Users\\me\\Downloads\\cool-mod.jar",
            AuxField::ContentUrl => "https://example.invalid/cool-mod.jar",
            AuxField::ContentFileName => "optional; taken from the URL",
            AuxField::RootName => "Extra objects",
            AuxField::RootPath => "D:\\clyro\\objects",
            AuxField::RelocateTargetId => "objects-moved",
            AuxField::RelocatePath => "E:\\clyro\\objects",
            AuxField::ExportDestination => "D:\\exports\\survival.zip",
            AuxField::ImportSource => "D:\\exports\\survival.zip",
            AuxField::BundleDestination => "D:\\diagnostics\\bundle.zip",
        }
    }

    pub fn mono(self) -> bool {
        !matches!(self, AuxField::RootName)
    }
}

/// Numeric network knobs edited by steppers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetworkField {
    Global,
    PerHost,
    Connect,
    Request,
    Redirects,
}

/// Which screen sent a network draft; only decides where an error lands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NetworkEditor {
    Downloads,
    Settings,
}

/// Human summary of a facade network update.
fn network_update_text(update: &NetworkUpdate) -> String {
    let label = |settings: &[launcher_api::NetworkSetting]| {
        settings
            .iter()
            .map(|setting| setting.label())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let live = label(&update.live);
    let restart = label(&update.restart_required);
    match (live.is_empty(), restart.is_empty()) {
        (true, true) => "Network settings unchanged".to_owned(),
        (false, true) => format!("Applied live: {live}"),
        (true, false) => format!("Saved. Restart required for: {restart}"),
        (false, false) => format!("Applied live: {live}. Restart required for: {restart}"),
    }
}

/// Which maintenance dialog is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuxDialog {
    AddDownload,
    AddRoot,
    AddContentFile,
    AddContentUrl,
    JavaInstall,
    ExportInstance,
    ImportInstance,
    Bundle,
}

/// Everything the maintenance dialogs collect.
#[derive(Clone, Debug)]
pub struct AuxForm {
    pub url: String,
    pub target: String,
    pub size: String,
    pub sha1: String,
    pub sha256: String,
    pub content_source: String,
    pub content_url: String,
    pub content_file_name: String,
    pub content_kind: ContentKind,
    pub priority: DownloadPriorityView,
    pub root_name: String,
    pub root_path: String,
    pub root_category: StorageCategory,
    pub root_priority: i64,
    pub relocate_source: Option<String>,
    pub relocate_target_id: String,
    pub relocate_path: String,
    pub java_major: u16,
    pub java_vendor: JavaVendor,
    pub export_mode: ExportMode,
    pub export_destination: String,
    pub import_source: String,
    pub bundle_destination: String,
    pub busy: bool,
    pub error: Option<String>,
}

impl Default for AuxForm {
    fn default() -> Self {
        Self {
            url: String::new(),
            target: String::new(),
            size: String::new(),
            sha1: String::new(),
            sha256: String::new(),
            content_source: String::new(),
            content_url: String::new(),
            content_file_name: String::new(),
            content_kind: ContentKind::Mod,
            priority: DownloadPriorityView::Normal,
            root_name: String::new(),
            root_path: String::new(),
            root_category: StorageCategory::Objects,
            root_priority: 100,
            relocate_source: None,
            relocate_target_id: String::new(),
            relocate_path: String::new(),
            java_major: 21,
            java_vendor: JavaVendor::Managed,
            export_mode: ExportMode::SelfContained,
            export_destination: String::new(),
            import_source: String::new(),
            bundle_destination: String::new(),
            busy: false,
            error: None,
        }
    }
}

impl AuxForm {
    pub fn text(&self, field: AuxField) -> &str {
        match field {
            AuxField::DownloadUrl => &self.url,
            AuxField::DownloadTarget => &self.target,
            AuxField::DownloadSize => &self.size,
            AuxField::DownloadSha1 => &self.sha1,
            AuxField::DownloadSha256 => &self.sha256,
            AuxField::ContentSource => &self.content_source,
            AuxField::ContentUrl => &self.content_url,
            AuxField::ContentFileName => &self.content_file_name,
            AuxField::RootName => &self.root_name,
            AuxField::RootPath => &self.root_path,
            AuxField::RelocateTargetId => &self.relocate_target_id,
            AuxField::RelocatePath => &self.relocate_path,
            AuxField::ExportDestination => &self.export_destination,
            AuxField::ImportSource => &self.import_source,
            AuxField::BundleDestination => &self.bundle_destination,
        }
    }

    fn text_mut(&mut self, field: AuxField) -> Option<&mut String> {
        Some(match field {
            AuxField::DownloadUrl => &mut self.url,
            AuxField::DownloadTarget => &mut self.target,
            AuxField::DownloadSize => &mut self.size,
            AuxField::DownloadSha1 => &mut self.sha1,
            AuxField::DownloadSha256 => &mut self.sha256,
            AuxField::ContentSource => &mut self.content_source,
            AuxField::ContentUrl => &mut self.content_url,
            AuxField::ContentFileName => &mut self.content_file_name,
            AuxField::RootName => &mut self.root_name,
            AuxField::RootPath => &mut self.root_path,
            AuxField::RelocateTargetId => &mut self.relocate_target_id,
            AuxField::RelocatePath => &mut self.relocate_path,
            AuxField::ExportDestination => &mut self.export_destination,
            AuxField::ImportSource => &mut self.import_source,
            AuxField::BundleDestination => &mut self.bundle_destination,
        })
    }
}

/// Destructive action waiting for a second click.
#[derive(Clone, Debug)]
pub enum ConfirmAction {
    RemoveVersion {
        version: String,
        instances: Vec<(String, String)>,
    },
    RemoveRoot {
        id: String,
        name: String,
        path: String,
    },
    GcApply {
        candidates: usize,
        bytes: u64,
    },
    RelocateApply,
    RemoveJava {
        id: String,
        label: String,
        path: String,
    },
    RestoreBackup {
        id: String,
        kind: String,
    },
    DeleteBackup {
        id: String,
        kind: String,
    },
    Repair {
        id: String,
        name: String,
    },
    UpdateInstallation {
        id: String,
        name: String,
        processors: bool,
    },
    DeleteContent {
        instance: String,
        relative_path: String,
        name: String,
        directory: bool,
    },
}

impl ConfirmAction {
    pub fn title(&self) -> String {
        match self {
            ConfirmAction::RemoveVersion { version, .. } => format!("Remove {version}?"),
            ConfirmAction::RemoveRoot { name, .. } => format!("Remove storage root {name}?"),
            ConfirmAction::GcApply { candidates, .. } => {
                format!("Delete {candidates} unreferenced object(s)?")
            }
            ConfirmAction::RelocateApply => "Move the storage root?".to_owned(),
            ConfirmAction::RemoveJava { label, .. } => format!("Remove {label}?"),
            ConfirmAction::RestoreBackup { id, .. } => format!("Restore backup {id}?"),
            ConfirmAction::DeleteBackup { id, kind } => {
                format!("Delete the {kind} backup {id}?")
            }
            ConfirmAction::Repair { name, .. } => format!("Repair {name}?"),
            ConfirmAction::UpdateInstallation {
                name, processors, ..
            } => {
                if *processors {
                    format!("Update {name} and run installer processors?")
                } else {
                    format!("Update {name}?")
                }
            }
            ConfirmAction::DeleteContent { name, .. } => format!("Delete {name}?"),
        }
    }

    pub fn body(&self) -> String {
        match self {
            ConfirmAction::RemoveVersion { instances, .. } => format!(
                "This deletes the instance directories pinned to this version and their index rows: {}.",
                instances
                    .iter()
                    .map(|(_, name)| name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            ConfirmAction::RemoveRoot { path, .. } => format!(
                "The root is removed from the configuration and its artifact rows are kept. Files under {path} are not deleted by this action."
            ),
            ConfirmAction::GcApply { bytes, .. } => format!(
                "Only unreferenced objects are deleted. Referenced libraries and assets stay. The plan expects to reclaim {}.",
                app_state::format_bytes(*bytes)
            ),
            ConfirmAction::RelocateApply => {
                "The tree is copied, every object hash is re-checked, and the old root is removed only after the switch. Instances cannot launch while the switch is active.".to_owned()
            }
            ConfirmAction::RemoveJava { path, .. } => format!(
                "The managed runtime directory at {path} is deleted. Instances that pin this runtime will need another one before they can launch."
            ),
            ConfirmAction::RestoreBackup { id, .. } => format!(
                "Backup {id} is extracted into a new instance directory. The archive is verified first; an existing instance with the same id blocks the restore."
            ),
            ConfirmAction::DeleteBackup { id, .. } => {
                format!("The archive file for {id} and its index row are deleted.")
            }
            ConfirmAction::Repair { name, .. } => format!(
                "Missing or invalid game files of {name} are re-fetched from their sources. Worlds, options and other user files are not touched."
            ),
            ConfirmAction::UpdateInstallation { name, processors, .. } => {
                if *processors {
                    format!(
                        "The pinned game and loader plan of {name} is re-run. Forge/NeoForge installer processors run as local Java programs under the installer policy, with their declared inputs; they are third-party code you are choosing to run."
                    )
                } else {
                    format!(
                        "The pinned game and loader plan of {name} is re-run. Files that already match the plan are kept; only missing or changed artifacts are fetched."
                    )
                }
            }
            ConfirmAction::DeleteContent {
                relative_path,
                directory,
                ..
            } => {
                if *directory {
                    format!(
                        "The folder `{relative_path}` and everything inside it is removed from the game directory. This cannot be undone."
                    )
                } else {
                    format!(
                        "The file `{relative_path}` is removed from the game directory. This cannot be undone."
                    )
                }
            }
        }
    }
}

/// Editable pack text fields, all fed by the global keystroke handler.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackField {
    Search,
    GameVersion,
    ImportPath,
    ExportDestination,
    PublishPackId,
    PublishName,
    PublishVersion,
    PublishSummary,
    PublishChangelog,
    PublishOwner,
    PublishRepo,
    PublishBranch,
    PublishTag,
    ForkUpstream,
    ForkBranch,
    ForkName,
    ProviderKey,
}

/// the microsoft device-code dialog has two moments: "asking microsoft" and
/// "here is the code, go type it".
#[derive(Clone, Debug)]
pub enum MsLogin {
    Starting,
    Prompt(DeviceCodePrompt),
}

/// Download filter chips.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadFilter {
    All,
    Active,
    Finished,
    Failed,
}

impl DownloadFilter {
    pub fn label(self) -> &'static str {
        match self {
            DownloadFilter::All => "All",
            DownloadFilter::Active => "Active",
            DownloadFilter::Finished => "History",
            DownloadFilter::Failed => "Failed",
        }
    }

    pub fn matches(self, state: crate::app_state::DownloadState) -> bool {
        use crate::app_state::DownloadState;
        match self {
            DownloadFilter::All => true,
            DownloadFilter::Active => matches!(
                state,
                DownloadState::Active
                    | DownloadState::Queued
                    | DownloadState::Verifying
                    | DownloadState::Paused
            ),
            DownloadFilter::Finished => state.is_terminal(),
            DownloadFilter::Failed => {
                matches!(state, DownloadState::Failed | DownloadState::Cancelled)
            }
        }
    }
}

/// user preferences that actually change behaviour.
pub struct Settings {
    /// Heap passed to the next launch.
    pub memory_mb: u32,
    /// Shorter instance cards.
    pub compact_cards: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            memory_mb: 4096,
            compact_cards: false,
        }
    }
}

/// Create-dialog fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Name,
    Version,
    LoaderVersion,
}

impl Field {
    fn next(self) -> Field {
        match self {
            Field::Name => Field::Version,
            Field::Version => Field::LoaderVersion,
            Field::LoaderVersion => Field::Name,
        }
    }
}

/// name editor for an existing instance.
#[derive(Clone, Debug)]
pub struct EditForm {
    pub id: String,
    pub name: String,
    pub error: Option<String>,
}

/// destructive delete confirmation.
#[derive(Clone, Debug)]
pub struct DeleteConfirm {
    pub id: String,
    pub name: String,
}

/// Everything the create dialog collects.
#[derive(Clone, Debug)]
pub struct NewInstanceForm {
    pub name: String,
    pub game_version: String,
    pub loader: Loader,
    pub loader_version: String,
    pub field: Field,
    pub error: Option<String>,
}

impl NewInstanceForm {
    fn new(game_version: String, loader: Loader, loader_version: String) -> Self {
        Self {
            name: String::new(),
            game_version,
            loader,
            loader_version,
            field: Field::Name,
            error: None,
        }
    }

    pub fn text(&self, field: Field) -> &str {
        match field {
            Field::Name => &self.name,
            Field::Version => &self.game_version,
            Field::LoaderVersion => &self.loader_version,
        }
    }

    pub fn text_mut(&mut self, field: Field) -> &mut String {
        match field {
            Field::Name => &mut self.name,
            Field::Version => &mut self.game_version,
            Field::LoaderVersion => &mut self.loader_version,
        }
    }

    pub fn placeholder(field: Field) -> &'static str {
        match field {
            Field::Name => "Forge Survival",
            Field::Version => "1.21.4",
            Field::LoaderVersion => "0.16.10",
        }
    }

    pub fn label(field: Field) -> &'static str {
        match field {
            Field::Name => "Instance name",
            Field::Version => "Minecraft version",
            Field::LoaderVersion => "Loader version",
        }
    }

    pub fn can_submit(&self) -> bool {
        !self.name.trim().is_empty()
            && !self.game_version.trim().is_empty()
            && (self.loader == Loader::Vanilla || !self.loader_version.trim().is_empty())
    }
}

pub struct Toast {
    pub text: String,
    pub tone: ToastTone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BusyKind {
    Launch,
    Stop,
    Install,
}

pub struct Busy {
    pub id: String,
    pub kind: BusyKind,
}

pub struct ContextMenu {
    pub instance: String,
    pub at: Point<Pixels>,
}

pub struct LauncherApp {
    client: Arc<LauncherClient>,
    pub state: AppState,
    pub nav: Nav,
    pub view: ViewMode,
    pub filter: Option<Loader>,
    pub filter_open: bool,
    pub filter_at: Point<Pixels>,
    pub search: String,
    pub focus: Focus,
    pub selected: Option<String>,
    pub details_open: bool,
    /// which inspector surface is visible
    pub details_tab: DetailsTab,
    /// world whose backup list is open for restore
    pub world_restore_for: Option<String>,
    pub modal: Option<NewInstanceForm>,
    pub edit: Option<EditForm>,
    pub confirm_delete: Option<DeleteConfirm>,
    pub menu: Option<ContextMenu>,
    pub toast: Option<Toast>,
    pub busy: Option<Busy>,
    pub caret_on: bool,
    pub settings: Settings,
    pub download_filter: DownloadFilter,
    pub version_filter: Option<VersionChannel>,
    pub account_form: bool,
    pub account_draft: String,
    /// client id being typed in settings (never loaded from disk into the field)
    pub client_id_draft: String,
    pub ms_login: Option<MsLogin>,
    toast_seq: u64,
    last_instances_refresh: Instant,
    last_downloads_refresh: Instant,
    /// selected instance whose manifest fetch is already in flight (or failed once)
    pending_detail: Option<String>,
    /// which modpack surface is open
    pub pack_tab: PackTab,
    /// floating pack dialog, if any
    pub pack_overlay: Option<PackOverlay>,
    /// cancellation handle of the running pack install
    pub pack_install_cancel: Option<CancelToken>,
    /// cancellation handle of the running pack sync
    pub pack_sync_cancel: Option<CancelToken>,
    /// CurseForge key being typed; never read back from the store
    pub pack_key_draft: String,
    pub pack_key_busy: bool,
    /// instance whose update diff is open
    pub pack_update_instance: Option<String>,
    /// text typed into the versions catalog search
    pub version_search: String,
    /// open maintenance dialog
    pub aux_dialog: Option<AuxDialog>,
    pub aux_form: AuxForm,
    /// destructive action waiting for confirmation
    pub confirm_action: Option<ConfirmAction>,
    /// network policy being edited in settings
    pub network: NetworkDraft,
    pub proxy_draft: String,
    pub network_error: Option<String>,
    pub network_pending_restart: bool,
    pub confirm_maintenance: bool,
    /// selected instance on the backups screen
    pub backup_instance: Option<String>,
    pub backup_scope: BackupScope,
    pub backup_keep: usize,
    /// downloads limits editor
    pub limits_global: usize,
    pub limits_per_host: usize,
    pub limits_rps: Option<u32>,
    pub download_error: Option<String>,
    /// loaded config failure; settings shows it without hiding the app
    pub config_error: Option<String>,
    /// backup restore target name (new instance)
    pub restore_name: String,
    /// relocation plan waiting for apply
    pub relocate_plan: Option<launcher_api::RelocationPlan>,
    /// cancellation handle of the running GC apply
    pub gc_cancel: Option<CancelToken>,
    /// cancellation handle of the running relocation apply
    pub relocate_cancel: Option<CancelToken>,
    /// cancellation handle of the running backup create
    pub backup_cancel: Option<CancelToken>,
    /// cancellation handle of the running integrity repair
    pub repair_cancel: Option<CancelToken>,
}

impl LauncherApp {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let _ = window;
        // the saved launcher.json is the real boot config; fall back to defaults
        // only when it is unreadable so a broken file cannot brick the window.
        let mut config_error = None;
        let config = match launcher_api::LauncherConfig::default().resolved_data_root() {
            Ok(root) => {
                let path = launcher_api::LauncherConfig::path_in(&root);
                match launcher_api::LauncherConfig::load_or_default(&path) {
                    Ok(config) => config,
                    Err(error) => {
                        config_error = Some(error_text(&error));
                        launcher_api::LauncherConfig::default()
                    }
                }
            }
            Err(error) => {
                config_error = Some(error_text(&error));
                launcher_api::LauncherConfig::default()
            }
        };
        let network = NetworkDraft::from_config(&config);
        let proxy_draft = network.proxy.clone().unwrap_or_default();
        let limits_global = network.global;
        let limits_per_host = network.per_host;
        let limits_rps = network.requests_per_second;
        let data_root = config
            .resolved_data_root()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|error| format!("unavailable: {}", error.message));
        let mut state = AppState::new(&config, data_root);
        if let Some(error) = &config_error {
            state.diagnostics.error = Some(error.clone());
        }
        let client = match LauncherClient::start(config) {
            Ok(client) => client,
            Err(reason) => {
                state.load = LoadState::Failed {
                    code: "internal".to_owned(),
                    message: format!("could not start the launcher runtime: {reason}"),
                };
                LauncherClient::failed(ApiError::internal(reason))
            }
        };

        let mut this = Self {
            client,
            state,
            nav: Nav::Instances,
            view: ViewMode::Grid,
            filter: None,
            filter_open: false,
            filter_at: Point::default(),
            search: String::new(),
            focus: Focus::None,
            selected: None,
            details_open: false,
            details_tab: DetailsTab::Overview,
            world_restore_for: None,
            modal: None,
            edit: None,
            confirm_delete: None,
            menu: None,
            toast: None,
            busy: None,
            caret_on: true,
            settings: Settings::default(),
            download_filter: DownloadFilter::All,
            version_filter: None,
            account_form: false,
            account_draft: String::new(),
            client_id_draft: String::new(),
            ms_login: None,
            toast_seq: 0,
            last_instances_refresh: Instant::now() - Duration::from_secs(10),
            last_downloads_refresh: Instant::now() - Duration::from_secs(10),
            pending_detail: None,
            pack_tab: PackTab::Discover,
            pack_overlay: None,
            pack_install_cancel: None,
            pack_sync_cancel: None,
            pack_key_draft: String::new(),
            pack_key_busy: false,
            pack_update_instance: None,
            version_search: String::new(),
            aux_dialog: None,
            aux_form: AuxForm::default(),
            confirm_action: None,
            network,
            proxy_draft,
            network_error: None,
            network_pending_restart: false,
            confirm_maintenance: true,
            backup_instance: None,
            backup_scope: BackupScope::Full,
            backup_keep: 3,
            limits_global,
            limits_per_host,
            limits_rps,
            download_error: None,
            config_error,
            restore_name: String::new(),
            relocate_plan: None,
            gc_cancel: None,
            relocate_cancel: None,
            backup_cancel: None,
            repair_cancel: None,
        };
        this.state.limits = this.client.download_limits();
        this.bootstrap(cx);
        this.start_event_pump(cx);
        this.start_caret_blink(cx);
        this
    }

    // ---- startup ----------------------------------------------------------

    fn bootstrap(&mut self, cx: &mut Context<Self>) {
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let ready = client.ready().await;
            let load = match &ready {
                Ok(()) => LoadState::Ready,
                Err(error) => LoadState::Failed {
                    code: error.code.as_str().to_owned(),
                    message: error_text(error),
                },
            };
            let snapshot = if ready.is_ok() {
                Snapshot::load(&client, Refresh::initial(), None).await
            } else {
                Snapshot::default()
            };
            let limits = client.download_limits();
            let _ = this.update(cx, |this, cx| {
                this.state.load = load;
                this.state.limits = limits;
                this.state.apply(snapshot);
                this.sync_selection(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn start_event_pump(&mut self, cx: &mut Context<Self>) {
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            loop {
                let batch = client.next_events().await;
                if batch.is_empty() {
                    break;
                }
                let Some((effective, trailing, selected)) = this
                    .update(cx, |this, cx| {
                        let result = this.reduce_events(batch, cx);
                        cx.notify();
                        result
                    })
                    .ok()
                else {
                    break;
                };

                if !effective.is_empty() {
                    let snapshot = Snapshot::load(&client, effective, selected.clone()).await;
                    if this
                        .update(cx, |this, cx| {
                            this.state.apply(snapshot);
                            this.sync_selection(cx);
                            cx.notify();
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                if !trailing.is_empty() {
                    cx.background_executor()
                        .timer(Duration::from_millis(300))
                        .await;
                    let snapshot = Snapshot::load(&client, trailing, selected).await;
                    if this
                        .update(cx, |this, cx| {
                            this.state.apply(snapshot);
                            this.sync_selection(cx);
                            cx.notify();
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }
        })
        .detach();
    }

    fn start_caret_blink(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(530))
                    .await;
                if this
                    .update(cx, |this, cx| {
                        this.caret_on = !this.caret_on;
                        if this.focus != Focus::None {
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn reduce_events(
        &mut self,
        events: Vec<launcher_api::LauncherEvent>,
        cx: &mut Context<Self>,
    ) -> (Refresh, Refresh, Option<String>) {
        let mut wanted = Refresh::default();
        for event in &events {
            wanted.merge(self.state.apply_event(event));
        }
        for (text, tone) in self.state.take_toasts() {
            self.notify_toast(text, tone, cx);
        }

        let now = Instant::now();
        let mut effective = wanted;
        let mut trailing = Refresh::default();
        if wanted.instances
            && now.duration_since(self.last_instances_refresh) < Duration::from_millis(350)
        {
            effective.instances = false;
            trailing.instances = true;
        } else if wanted.instances {
            self.last_instances_refresh = now;
        }
        if wanted.downloads
            && now.duration_since(self.last_downloads_refresh) < Duration::from_millis(250)
        {
            effective.downloads = false;
            trailing.downloads = true;
        } else if wanted.downloads {
            self.last_downloads_refresh = now;
        }
        (effective, trailing, self.selected.clone())
    }

    fn sync_selection(&mut self, cx: &mut Context<Self>) {
        if let Some(modal) = &mut self.modal
            && modal.game_version.trim().is_empty()
            && let Some(version) = self
                .state
                .versions
                .iter()
                .find(|version| version.channel == VersionChannel::Release)
        {
            modal.game_version = version.name.clone();
        }
        match self.selected.clone() {
            Some(id) if self.instance(&id).is_some() => {
                let detail_matches = self
                    .state
                    .detail
                    .as_ref()
                    .map(|detail| detail.id == id)
                    .unwrap_or(false);
                if !detail_matches && self.pending_detail.as_deref() != Some(id.as_str()) {
                    self.pending_detail = Some(id);
                    self.refresh(
                        Refresh {
                            detail: true,
                            ..Refresh::default()
                        },
                        cx,
                    );
                }
            }
            _ => {
                let next = self
                    .state
                    .instances
                    .first()
                    .map(|instance| instance.id.clone());
                self.selected = next;
                self.state.detail = None;
                self.pending_detail = None;
                self.details_open = self.selected.is_some();
            }
        }
    }

    fn refresh(&mut self, mask: Refresh, cx: &mut Context<Self>) {
        if mask.is_empty() {
            return;
        }
        let client = self.client.clone();
        let selected = self.selected.clone();
        cx.spawn(async move |this, cx| {
            let snapshot = Snapshot::load(&client, mask, selected).await;
            let _ = this.update(cx, |this, cx| {
                this.state.apply(snapshot);
                if let Some(pending) = this.pending_detail.clone()
                    && this
                        .state
                        .detail
                        .as_ref()
                        .is_some_and(|detail| detail.id == pending)
                {
                    this.pending_detail = None;
                }
                this.sync_selection(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn run_command<T, Fut>(
        &mut self,
        cx: &mut Context<Self>,
        future: Fut,
        on_done: impl FnOnce(&mut Self, Result<T, ApiError>, &mut Context<Self>) + 'static,
    ) where
        T: 'static,
        Fut: Future<Output = Result<T, ApiError>> + 'static,
    {
        cx.spawn(async move |this, cx| {
            let result = future.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = None;
                on_done(this, result, cx);
                cx.notify();
            });
        })
        .detach();
    }

    // ---- data views -------------------------------------------------------

    pub fn instances(&self) -> &[Instance] {
        &self.state.instances
    }

    pub fn instance(&self, id: &str) -> Option<&Instance> {
        self.state
            .instances
            .iter()
            .find(|instance| instance.id == id)
    }

    pub fn selected_instance(&self) -> Option<&Instance> {
        self.selected.as_deref().and_then(|id| self.instance(id))
    }

    pub fn downloads(&self) -> &[Download] {
        &self.state.downloads
    }

    pub fn accounts(&self) -> &[Account] {
        &self.state.accounts
    }

    pub fn active_account(&self) -> Option<&Account> {
        self.accounts().iter().find(|account| account.active)
    }

    pub fn has_microsoft(&self) -> bool {
        self.state.microsoft_configured
    }

    pub fn data_folder(&self) -> &str {
        &self.state.data_root
    }

    pub fn loading(&self) -> bool {
        matches!(self.state.load, LoadState::Loading)
    }

    /// Typed startup failure, when `Launcher::open` failed.
    pub fn startup_error(&self) -> Option<(&str, &str)> {
        match &self.state.load {
            LoadState::Failed { code, message } => Some((code.as_str(), message.as_str())),
            _ => None,
        }
    }

    pub fn modpacks_available(&self) -> bool {
        self.state.modpacks_available
    }

    pub fn version_rows(&self) -> Vec<&GameVersion> {
        self.state.version_rows()
    }

    pub fn version_users(&self, version: &GameVersion) -> usize {
        self.state.version_users(version)
    }

    pub fn filtered(&self) -> Vec<&Instance> {
        let needle = self.search.trim().to_lowercase();
        self.instances()
            .iter()
            .filter(|instance| {
                if let Some(loader) = self.filter
                    && instance.loader != loader
                {
                    return false;
                }
                if needle.is_empty() {
                    return true;
                }
                let haystack = format!(
                    "{} {} {} {}",
                    instance.name,
                    instance.id,
                    instance.loader.label(),
                    instance.mc_version
                )
                .to_lowercase();
                haystack.contains(&needle)
            })
            .collect()
    }

    pub fn attention_count(&self) -> usize {
        self.state.attention_count()
    }

    pub fn is_busy(&self, id: &str, kind: BusyKind) -> bool {
        self.busy
            .as_ref()
            .map(|busy| busy.id == id && busy.kind == kind)
            .unwrap_or(false)
    }

    pub fn any_busy(&self, id: &str) -> bool {
        self.busy
            .as_ref()
            .map(|busy| busy.id == id)
            .unwrap_or(false)
    }

    pub fn running_process(&self, id: &str) -> Option<launcher_api::ProcessId> {
        self.instance(id).and_then(|instance| instance.process)
    }

    // ---- navigation -------------------------------------------------------

    pub fn select(&mut self, id: &str, cx: &mut Context<Self>) {
        self.selected = Some(id.to_owned());
        self.details_open = true;
        self.menu = None;
        self.state.detail = None;
        self.pending_detail = Some(id.to_owned());
        self.world_restore_for = None;
        self.refresh(
            Refresh {
                detail: true,
                ..Refresh::default()
            },
            cx,
        );
        match self.details_tab {
            DetailsTab::Content => self.refresh_content(cx),
            DetailsTab::Worlds => self.refresh_worlds(cx),
            DetailsTab::Overview => {}
        }
        cx.notify();
    }

    pub fn set_nav(&mut self, nav: Nav, cx: &mut Context<Self>) {
        self.nav = nav;
        self.filter_open = false;
        self.focus = Focus::None;
        self.account_form = false;
        self.menu = None;
        self.world_restore_for = None;
        match nav {
            Nav::Instances | Nav::Installations => self.refresh(
                Refresh {
                    instances: true,
                    ..Refresh::default()
                },
                cx,
            ),
            Nav::Downloads => self.refresh(
                Refresh {
                    downloads: true,
                    ..Refresh::default()
                },
                cx,
            ),
            Nav::Versions => {
                self.refresh(
                    Refresh {
                        versions: true,
                        loaders: true,
                        manifests: true,
                        ..Refresh::default()
                    },
                    cx,
                );
                if self.state.loader_catalog.game.is_empty() {
                    self.load_loader_catalog(None, None, cx);
                }
            }
            Nav::Java => self.refresh(
                Refresh {
                    runtimes: true,
                    manifests: true,
                    ..Refresh::default()
                },
                cx,
            ),
            Nav::Storage => self.refresh(
                Refresh {
                    storage: true,
                    ..Refresh::default()
                },
                cx,
            ),
            Nav::Backups => {
                self.refresh(
                    Refresh {
                        backups: true,
                        instances: true,
                        manifests: true,
                        ..Refresh::default()
                    },
                    cx,
                );
                if self.backup_instance.is_none() {
                    self.backup_instance = self.state.instances.first().map(|i| i.id.clone());
                }
            }
            Nav::Diagnostics => {
                self.refresh_metrics(cx);
                self.load_logs(cx);
            }
            Nav::Accounts => self.refresh(
                Refresh {
                    accounts: true,
                    ..Refresh::default()
                },
                cx,
            ),
            Nav::Settings => self.refresh(
                Refresh {
                    storage: true,
                    runtimes: true,
                    manifests: true,
                    ..Refresh::default()
                },
                cx,
            ),
            Nav::Modpacks => {
                self.refresh(
                    Refresh {
                        packs: true,
                        instances: true,
                        ..Refresh::default()
                    },
                    cx,
                );
                self.refresh_provider_key(cx);
                if !self.state.pack_catalog.searched {
                    self.pack_search(cx);
                }
            }
        }
        cx.notify();
    }

    pub fn set_view(&mut self, view: ViewMode, cx: &mut Context<Self>) {
        self.view = view;
        cx.notify();
    }

    pub fn set_filter(&mut self, filter: Option<Loader>, cx: &mut Context<Self>) {
        self.filter = filter;
        self.filter_open = false;
        cx.notify();
    }

    pub fn clear_search(&mut self, cx: &mut Context<Self>) {
        self.search.clear();
        cx.notify();
    }

    // ---- instance creation ------------------------------------------------

    pub fn open_modal(&mut self, cx: &mut Context<Self>) {
        let game_version = self
            .state
            .versions
            .iter()
            .find(|version| version.channel == VersionChannel::Release)
            .map(|version| version.name.clone())
            .unwrap_or_else(|| {
                self.state
                    .instances
                    .first()
                    .map(|instance| instance.mc_version.clone())
                    .unwrap_or_default()
            });
        self.modal = Some(NewInstanceForm::new(
            game_version,
            Loader::Vanilla,
            String::new(),
        ));
        self.edit = None;
        self.focus = Focus::Modal(Field::Name);
        self.menu = None;
        self.refresh(
            Refresh {
                versions: self.state.versions.is_empty(),
                ..Refresh::default()
            },
            cx,
        );
        cx.notify();
    }

    pub fn open_modal_with(&mut self, prefill: VersionPrefill, cx: &mut Context<Self>) {
        self.modal = Some(NewInstanceForm::new(
            prefill.game_version,
            prefill.loader,
            prefill.loader_version.unwrap_or_default(),
        ));
        self.edit = None;
        self.focus = Focus::Modal(Field::Name);
        self.menu = None;
        cx.notify();
    }

    pub fn close_modal(&mut self, cx: &mut Context<Self>) {
        self.modal = None;
        self.focus = Focus::None;
        cx.notify();
    }

    pub fn submit_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let _ = window;
        let Some(form) = self.modal.clone() else {
            return;
        };
        if let Err(error) = validate_form(&form) {
            if let Some(modal) = &mut self.modal {
                modal.error = Some(error);
            }
            cx.notify();
            return;
        }

        let id = self.unique_instance_id(form.name.trim());
        let instance_id = match InstanceId::parse(&id) {
            Ok(value) => value,
            Err(error) => {
                if let Some(modal) = &mut self.modal {
                    modal.error = Some(error.to_string());
                }
                cx.notify();
                return;
            }
        };
        let channel = app_state::channel_for(form.game_version.trim(), &self.state.versions);
        let loader_version = form.loader_version.trim().to_owned();
        let create =
            CreateInstanceRequest::new(id.clone(), form.name.trim(), form.game_version.trim())
                .with_loader(form.loader.to_spec(Some(loader_version.clone())))
                .with_memory(app_state::memory_spec(self.settings.memory_mb));
        let install = InstallRequest {
            instance_id,
            game: GameRef {
                version: form.game_version.trim().to_owned(),
                channel,
            },
            loader: (form.loader != Loader::Vanilla).then(|| LoaderRequest {
                id: form.loader.to_id(),
                version: loader_version,
            }),
            side: InstallSide::Client,
            options: InstallOptions::default(),
            java: RuntimePreference::Auto,
        };

        self.modal = None;
        self.focus = Focus::None;
        self.busy = Some(Busy {
            id: id.clone(),
            kind: BusyKind::Install,
        });
        self.state.installation_job = Some(InstallationJob::starting(
            id.clone(),
            InstallationJobKind::Install,
        ));
        let name = form.name.trim().to_owned();
        let client = self.client.clone();
        self.run_command(
            cx,
            async move {
                let installed = client.create_instance(create).await?;
                let installation = client.install(install).await?;
                Ok((installed, installation))
            },
            move |this, result, cx| match result {
                Ok((instance, installation)) => {
                    this.selected = Some(instance.to_string());
                    this.details_open = true;
                    this.notify_toast(
                        format!("{name} created — installation {installation} queued"),
                        ToastTone::Success,
                        cx,
                    );
                    this.refresh(
                        Refresh {
                            instances: true,
                            detail: true,
                            downloads: true,
                            ..Refresh::default()
                        },
                        cx,
                    );
                }
                Err(error) => {
                    this.state.installation_job = None;
                    this.notify_toast(error_text(&error), tone_for(&error), cx);
                    this.refresh(
                        Refresh {
                            instances: true,
                            ..Refresh::default()
                        },
                        cx,
                    );
                }
            },
        );
    }

    // ---- instance commands ------------------------------------------------

    pub fn launch(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let _ = window;
        if self.any_busy(&id) {
            return;
        }
        if self.running_process(&id).is_some() {
            self.stop(id, cx);
            return;
        }
        let client = self.client.clone();
        // the per-instance override saved in instance settings wins; the default
        // here only applies when the instance never pinned a heap of its own
        let options = LaunchOptions::default();
        let name = self
            .instance(&id)
            .map(|instance| instance.name.clone())
            .unwrap_or_else(|| id.clone());
        self.busy = Some(Busy {
            id: id.clone(),
            kind: BusyKind::Launch,
        });
        self.menu = None;
        cx.notify();
        self.run_command(
            cx,
            {
                let id = id.clone();
                async move { client.launch(id, options).await }
            },
            move |this, result, cx| {
                match result {
                    Ok(process) => this.notify_toast(
                        format!("Launched {name} · process {process}"),
                        ToastTone::Success,
                        cx,
                    ),
                    Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
                }
                this.refresh(
                    Refresh {
                        instances: true,
                        detail: true,
                        ..Refresh::default()
                    },
                    cx,
                );
            },
        );
    }

    pub fn stop(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(process) = self.running_process(&id) else {
            return;
        };
        let client = self.client.clone();
        let name = self
            .instance(&id)
            .map(|instance| instance.name.clone())
            .unwrap_or_else(|| id.clone());
        self.busy = Some(Busy {
            id: id.clone(),
            kind: BusyKind::Stop,
        });
        self.menu = None;
        cx.notify();
        self.run_command(
            cx,
            async move { client.stop_process(process).await },
            move |this, result, cx| match result {
                Ok(()) => this.notify_toast(format!("Stopping {name}"), ToastTone::Info, cx),
                Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
            },
        );
    }

    // ---- install lifecycle ------------------------------------------------

    /// Continue the paused attempt the journal reported for this instance.
    pub fn resume_installation(
        &mut self,
        id: String,
        installation_id: String,
        cx: &mut Context<Self>,
    ) {
        let mut job = InstallationJob::starting(id.clone(), InstallationJobKind::Resume);
        job.installation = Some(installation_id.clone());
        job.phase = "requested".to_owned();
        self.state.installation_job = Some(job);
        let client = self.client.clone();
        let name = self
            .instance(&id)
            .map(|instance| instance.name.clone())
            .unwrap_or_else(|| id.clone());
        self.run_command(
            cx,
            async move { client.resume_installation(installation_id).await },
            move |this, result, cx| {
                match result {
                    Ok(()) => this.notify_toast(format!("Resuming {name}"), ToastTone::Info, cx),
                    Err(error) => {
                        if let Some(job) = &mut this.state.installation_job
                            && job.instance == id
                        {
                            job.running = false;
                            job.failed = true;
                            job.error = Some(error_text(&error));
                        }
                        this.notify_toast(error_text(&error), tone_for(&error), cx);
                    }
                }
                this.refresh(
                    Refresh {
                        instances: true,
                        detail: true,
                        downloads: true,
                        ..Refresh::default()
                    },
                    cx,
                );
            },
        );
    }

    /// Ask the running attempt to stop at its next safe checkpoint.
    pub fn cancel_installation(&mut self, cx: &mut Context<Self>) {
        let Some(installation) = self
            .state
            .installation_job
            .as_ref()
            .and_then(|job| job.installation.clone())
        else {
            self.notify_toast(
                "This installation has no attempt id yet",
                ToastTone::Warn,
                cx,
            );
            return;
        };
        let client = self.client.clone();
        self.run_command(
            cx,
            async move { client.cancel_installation(installation).await },
            |this, result, cx| match result {
                Ok(()) => this.notify_toast("Cancelling the installation", ToastTone::Info, cx),
                Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
            },
        );
    }

    /// Start an update, or ask for Forge/NeoForge processor consent first.
    pub fn request_update_installation(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(instance) = self.instance(&id) else {
            return;
        };
        let name = instance.name.clone();
        let processors = matches!(instance.loader, Loader::Forge | Loader::NeoForge);
        if processors {
            self.confirm_action = Some(ConfirmAction::UpdateInstallation {
                id,
                name,
                processors,
            });
            cx.notify();
        } else {
            self.start_update_installation(id, false, cx);
        }
    }

    pub fn start_update_installation(
        &mut self,
        id: String,
        processors: bool,
        cx: &mut Context<Self>,
    ) {
        if self
            .state
            .installation_job
            .as_ref()
            .is_some_and(|job| job.running)
        {
            self.notify_toast("An installation is already running", ToastTone::Warn, cx);
            return;
        }
        let mut job = InstallationJob::starting(id.clone(), InstallationJobKind::Update);
        job.phase = "requested".to_owned();
        self.state.installation_job = Some(job);
        let consent = ProcessorConsent {
            enabled: processors,
            ..ProcessorConsent::default()
        };
        let client = self.client.clone();
        let name = self
            .instance(&id)
            .map(|instance| instance.name.clone())
            .unwrap_or_else(|| id.clone());
        self.run_command(
            cx,
            {
                let id = id.clone();
                async move { client.update_installation(id, consent).await }
            },
            move |this, result, cx| {
                match result {
                    Ok(installation) => {
                        if let Some(job) = &mut this.state.installation_job
                            && job.instance == id
                        {
                            job.installation = Some(installation.to_string());
                            job.phase = "planning".to_owned();
                        }
                        this.notify_toast(
                            format!("Updating {name} · attempt {installation}"),
                            ToastTone::Info,
                            cx,
                        );
                    }
                    Err(error) => {
                        if let Some(job) = &mut this.state.installation_job
                            && job.instance == id
                        {
                            job.running = false;
                            job.failed = true;
                            job.error = Some(error_text(&error));
                        }
                        this.notify_toast(error_text(&error), tone_for(&error), cx);
                    }
                }
                this.refresh(
                    Refresh {
                        instances: true,
                        detail: true,
                        downloads: true,
                        ..Refresh::default()
                    },
                    cx,
                );
            },
        );
    }

    /// Re-fetch missing or invalid managed files for one instance.
    pub fn repair_installation(&mut self, id: String, cx: &mut Context<Self>) {
        if self
            .state
            .installation_job
            .as_ref()
            .is_some_and(|job| job.running)
        {
            self.notify_toast("An installation is already running", ToastTone::Warn, cx);
            return;
        }
        let name = self
            .instance(&id)
            .map(|instance| instance.name.clone())
            .unwrap_or_else(|| id.clone());
        let token = LauncherClient::cancel_token();
        self.repair_cancel = Some(token.clone());
        self.state.installation_job = Some(InstallationJob::starting(
            id.clone(),
            InstallationJobKind::Repair,
        ));
        self.state.integrity.repairing = true;
        let client = self.client.clone();
        self.run_command(
            cx,
            async move { client.repair_instance_cancellable(id, token).await },
            move |this, result, cx| {
                this.repair_cancel = None;
                this.state.integrity.repairing = false;
                if let Some(job) = &mut this.state.installation_job
                    && job.kind == InstallationJobKind::Repair
                {
                    job.running = false;
                }
                match result {
                    Ok(report) => {
                        let text = format!(
                            "{} · repaired {} of {} · {}",
                            name,
                            report.repaired,
                            report.planned,
                            if report.healthy_after {
                                "healthy"
                            } else {
                                "still needs work"
                            }
                        );
                        this.state.integrity.repair = Some(report);
                        this.notify_toast(text, ToastTone::Success, cx);
                    }
                    Err(error) => this.notify_toast(
                        if error.code == ApiErrorCode::Cancelled {
                            format!("Repair of {name} cancelled")
                        } else {
                            error_text(&error)
                        },
                        if error.code == ApiErrorCode::Cancelled {
                            ToastTone::Info
                        } else {
                            tone_for(&error)
                        },
                        cx,
                    ),
                }
                this.refresh(
                    Refresh {
                        instances: true,
                        detail: true,
                        manifests: true,
                        ..Refresh::default()
                    },
                    cx,
                );
            },
        );
    }

    pub fn cancel_repair(&mut self, cx: &mut Context<Self>) {
        if let Some(token) = &self.repair_cancel {
            token.cancel();
            self.notify_toast("Cancelling the repair", ToastTone::Info, cx);
        }
    }

    pub fn open_folder(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let _ = window;
        let client = self.client.clone();
        self.menu = None;
        self.run_command(
            cx,
            async move { client.open_instance_folder(id).await },
            |this, result, cx| match result {
                Ok(()) => this.notify_toast("Opened the instance folder", ToastTone::Info, cx),
                Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
            },
        );
    }

    pub fn open_game_folder(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let _ = window;
        let client = self.client.clone();
        self.menu = None;
        self.run_command(
            cx,
            async move { client.open_game_folder(id).await },
            |this, result, cx| match result {
                Ok(()) => this.notify_toast("Opened the game folder", ToastTone::Info, cx),
                Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
            },
        );
    }

    pub fn open_logs(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let _ = window;
        let client = self.client.clone();
        self.menu = None;
        self.run_command(
            cx,
            async move { client.open_logs(id).await },
            |this, result, cx| match result {
                Ok(()) => this.notify_toast("Opened the log folder", ToastTone::Info, cx),
                Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
            },
        );
    }

    pub fn open_edit(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(instance) = self.instance(&id) else {
            return;
        };
        self.edit = Some(EditForm {
            id: id.clone(),
            name: instance.name.clone(),
            error: None,
        });
        self.focus = Focus::Modal(Field::Name);
        self.menu = None;
        self.filter_open = false;
        cx.notify();
    }

    pub fn close_edit(&mut self, cx: &mut Context<Self>) {
        self.edit = None;
        self.focus = Focus::None;
        cx.notify();
    }

    /// Step the persisted per-instance heap. Each click writes instance settings.
    pub fn adjust_instance_memory(
        &mut self,
        id: &str,
        min_delta: i32,
        max_delta: i32,
        cx: &mut Context<Self>,
    ) {
        let Some(detail) = self.state.detail.as_mut().filter(|detail| detail.id == id) else {
            return;
        };
        let mut minimum = (detail.memory_min as i32 + min_delta).clamp(512, 65_536) as u32;
        let mut maximum = (detail.memory_max as i32 + max_delta).clamp(512, 65_536) as u32;
        if maximum < minimum {
            if min_delta != 0 {
                maximum = minimum;
            } else {
                minimum = maximum;
            }
        }
        detail.memory_min = minimum;
        detail.memory_max = maximum;
        detail.memory_override = true;
        let client = self.client.clone();
        let target = id.to_owned();
        self.run_command(
            cx,
            async move {
                client
                    .set_instance_memory(target, MemorySpec::new(minimum, maximum))
                    .await
            },
            move |this, result, cx| {
                if let Err(error) = result {
                    this.notify_toast(error_text(&error), tone_for(&error), cx);
                    this.refresh(
                        Refresh {
                            detail: true,
                            ..Refresh::default()
                        },
                        cx,
                    );
                }
                cx.notify();
            },
        );
        cx.notify();
    }

    pub fn submit_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let _ = window;
        let Some(form) = self.edit.clone() else {
            return;
        };
        let name = form.name.trim().to_owned();
        if name.is_empty() {
            if let Some(edit) = &mut self.edit {
                edit.error = Some("Instance name cannot be empty".to_owned());
            }
            cx.notify();
            return;
        }
        let client = self.client.clone();
        let id = form.id.clone();
        let saved = name.clone();
        self.edit = None;
        self.focus = Focus::None;
        self.run_command(
            cx,
            async move { client.rename_instance(id, name).await },
            move |this, result, cx| match result {
                Ok(_) => {
                    this.notify_toast(format!("Saved {saved}"), ToastTone::Success, cx);
                    this.refresh(
                        Refresh {
                            instances: true,
                            detail: true,
                            ..Refresh::default()
                        },
                        cx,
                    );
                }
                Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
            },
        );
    }

    pub fn duplicate_instance(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let _ = window;
        let Some(instance) = self.instance(&id) else {
            return;
        };
        let name = format!("{} copy", instance.name);
        let target = self.unique_instance_id(&name);
        let client = self.client.clone();
        self.menu = None;
        self.run_command(
            cx,
            async move {
                client
                    .clone_instance(CloneInstanceRequest {
                        source: id,
                        target,
                        name: Some(name.clone()),
                    })
                    .await
            },
            move |this, result, cx| match result {
                Ok(instance) => {
                    this.selected = Some(instance.to_string());
                    this.details_open = true;
                    this.notify_toast(format!("Cloned into {}", instance), ToastTone::Success, cx);
                    this.refresh(
                        Refresh {
                            instances: true,
                            detail: true,
                            ..Refresh::default()
                        },
                        cx,
                    );
                }
                Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
            },
        );
    }

    pub fn request_delete(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(instance) = self.instance(&id) else {
            return;
        };
        self.confirm_delete = Some(DeleteConfirm {
            id,
            name: instance.name.clone(),
        });
        self.menu = None;
        cx.notify();
    }

    pub fn cancel_delete(&mut self, cx: &mut Context<Self>) {
        self.confirm_delete = None;
        cx.notify();
    }

    pub fn confirm_delete_now(&mut self, cx: &mut Context<Self>) {
        let Some(confirm) = self.confirm_delete.take() else {
            return;
        };
        let client = self.client.clone();
        let target = confirm.id.clone();
        let name = confirm.name.clone();
        let expected = confirm.id.clone();
        let request = Confirm::new(confirm.id);
        self.run_command(
            cx,
            async move { client.delete_instance(target, request).await },
            move |this, result, cx| match result {
                Ok(true) => {
                    if this.selected.as_deref() == Some(expected.as_str()) {
                        this.selected = None;
                        this.state.detail = None;
                    }
                    this.notify_toast(format!("Deleted {name}"), ToastTone::Info, cx);
                    this.refresh(
                        Refresh {
                            instances: true,
                            ..Refresh::default()
                        },
                        cx,
                    );
                }
                Ok(false) => {
                    this.notify_toast(format!("{name} was not deleted"), ToastTone::Warn, cx)
                }
                Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
            },
        );
    }

    pub fn refresh_instances(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let _ = window;
        self.refresh(
            Refresh {
                instances: true,
                ..Refresh::default()
            },
            cx,
        );
        self.notify_toast("Refreshing the library", ToastTone::Info, cx);
    }

    // ---- downloads --------------------------------------------------------

    pub fn set_download_filter(&mut self, filter: DownloadFilter, cx: &mut Context<Self>) {
        self.download_filter = filter;
        cx.notify();
    }

    pub fn download_toggle(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let _ = window;
        let Some(row) = self.downloads().iter().find(|row| row.id == id) else {
            return;
        };
        let (state, name) = (row.state, row.name.clone());
        let client = self.client.clone();
        let refresh = Refresh {
            downloads: true,
            ..Refresh::default()
        };
        match state {
            crate::app_state::DownloadState::Paused => {
                self.run_command(
                    cx,
                    async move { client.resume_download(id).await },
                    move |this, result, cx| {
                        report(this, result, cx, format!("Resumed {name}"));
                        this.refresh(refresh, cx);
                    },
                );
            }
            crate::app_state::DownloadState::Queued
            | crate::app_state::DownloadState::Active
            | crate::app_state::DownloadState::Verifying => {
                self.run_command(
                    cx,
                    async move { client.pause_download(id).await },
                    move |this, result, cx| {
                        report(this, result, cx, format!("Paused {name}"));
                        this.refresh(refresh, cx);
                    },
                );
            }
            _ => {}
        }
    }

    pub fn download_retry(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let _ = window;
        let name = self
            .downloads()
            .iter()
            .find(|row| row.id == id)
            .map(|row| row.name.clone())
            .unwrap_or_default();
        let client = self.client.clone();
        self.run_command(
            cx,
            async move { client.retry_download(id).await },
            move |this, result, cx| {
                report(this, result, cx, format!("Retrying {name}"));
                this.refresh(
                    Refresh {
                        downloads: true,
                        ..Refresh::default()
                    },
                    cx,
                );
            },
        );
    }

    pub fn download_remove(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let _ = window;
        let Some(row) = self.downloads().iter().find(|row| row.id == id) else {
            return;
        };
        let (terminal, name) = (row.state.is_terminal(), row.name.clone());
        let client = self.client.clone();
        let future = async move {
            if terminal {
                client.remove_download(id).await
            } else {
                client.cancel_download(id).await
            }
        };
        self.run_command(cx, future, move |this, result, cx| {
            report(
                this,
                result,
                cx,
                if terminal {
                    format!("Removed {name}")
                } else {
                    format!("Cancelled {name}")
                },
            );
            this.refresh(
                Refresh {
                    downloads: true,
                    ..Refresh::default()
                },
                cx,
            );
        });
    }

    pub fn clear_finished(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let _ = window;
        let client = self.client.clone();
        self.run_command(
            cx,
            async move { client.clear_finished_downloads().await },
            |this, result, cx| {
                match result {
                    Ok(0) => this.notify_toast(
                        "Nothing has finished downloading yet",
                        ToastTone::Info,
                        cx,
                    ),
                    Ok(count) => this.notify_toast(
                        format!("Cleared {count} finished transfer{}", plural(count)),
                        ToastTone::Success,
                        cx,
                    ),
                    Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
                }
                this.refresh(
                    Refresh {
                        downloads: true,
                        ..Refresh::default()
                    },
                    cx,
                );
            },
        );
    }

    // ---- versions ---------------------------------------------------------

    pub fn set_version_filter(&mut self, filter: Option<VersionChannel>, cx: &mut Context<Self>) {
        self.version_filter = filter;
        cx.notify();
    }

    pub fn use_version(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(row) = self
            .state
            .versions
            .iter()
            .chain(self.state.loaders.iter())
            .find(|row| row.id == id)
        else {
            return;
        };
        let Some(prefill) = row.prefill.clone() else {
            return;
        };
        self.open_modal_with(prefill, cx);
    }

    pub fn refresh_catalog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let _ = window;
        self.refresh(
            Refresh {
                versions: true,
                loaders: true,
                ..Refresh::default()
            },
            cx,
        );
        self.notify_toast("Refreshing the version catalog", ToastTone::Info, cx);
    }

    // ---- modpacks ---------------------------------------------------------
    //
    // the pack surface is split into three tabs: a provider catalog (discover),
    // installed pack links (installed) and a publish/fork wizard. every command
    // is a real facade call; progress arrives through pack events, not polling.

    /// Switch pack tab. Installed needs the manifest links, publish needs them too.
    pub fn set_pack_tab(&mut self, tab: PackTab, cx: &mut Context<Self>) {
        self.pack_tab = tab;
        self.focus = Focus::None;
        if matches!(tab, PackTab::Installed | PackTab::Publish) {
            self.refresh(
                Refresh {
                    packs: true,
                    instances: true,
                    ..Refresh::default()
                },
                cx,
            );
        }
        if tab == PackTab::Publish
            && self.state.pack_publish.instance_id.is_empty()
            && let Some(pack) = self.state.packs.first()
        {
            self.state.pack_publish = PackPublishDraft::for_pack(pack);
        }
        cx.notify();
    }

    // catalog

    /// Run the catalog search with the current filters.
    pub fn pack_search(&mut self, cx: &mut Context<Self>) {
        if self.state.pack_catalog.providers.is_empty() {
            self.notify_toast("Pick at least one source", ToastTone::Warn, cx);
            return;
        }
        let catalog = &mut self.state.pack_catalog;
        catalog.loading = true;
        catalog.error = None;
        catalog.searched = true;
        let request = PackSearchRequest {
            query: catalog.query.trim().to_owned(),
            providers: catalog.providers.clone(),
            game_version: non_empty(&catalog.game_version),
            loader: catalog.loader.clone(),
            project_type: catalog.project_type.clone(),
            limit: catalog.window,
        };
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let result = client.search_pack_projects(request).await;
            let _ = this.update(cx, |this, cx| {
                let catalog = &mut this.state.pack_catalog;
                catalog.loading = false;
                match result {
                    Ok(results) => {
                        catalog.rows = results
                            .projects
                            .iter()
                            .map(PackProjectRow::from_project)
                            .collect();
                        catalog.failures = results
                            .failures
                            .iter()
                            .map(|failure| app_state::PackFailureRow {
                                provider: failure.provider.clone(),
                                message: format!("{}: {}", failure.code, failure.message),
                            })
                            .collect();
                        catalog.error = None;
                    }
                    Err(error) => {
                        catalog.rows.clear();
                        catalog.failures.clear();
                        catalog.error = Some(error_text(&error));
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Toggle a source in the catalog query.
    pub fn pack_toggle_provider(&mut self, provider: &str, cx: &mut Context<Self>) {
        let catalog = &mut self.state.pack_catalog;
        if let Some(index) = catalog.providers.iter().position(|value| value == provider) {
            catalog.providers.remove(index);
        } else {
            catalog.providers.push(provider.to_owned());
        }
        self.pack_search(cx);
    }

    /// Set the loader filter and search again.
    pub fn pack_set_loader(&mut self, loader: Option<&str>, cx: &mut Context<Self>) {
        let next = loader.map(str::to_owned);
        let catalog = &mut self.state.pack_catalog;
        catalog.loader = if catalog.loader == next { None } else { next };
        self.pack_search(cx);
    }

    /// Set the project type filter and search again.
    pub fn pack_set_type(&mut self, project_type: Option<&str>, cx: &mut Context<Self>) {
        let next = project_type.map(str::to_owned);
        let catalog = &mut self.state.pack_catalog;
        catalog.project_type = if catalog.project_type == next {
            None
        } else {
            next
        };
        self.pack_search(cx);
    }

    /// Move the result window one page forward (the facade only exposes a limit).
    pub fn pack_widen(&mut self, cx: &mut Context<Self>) {
        self.state.pack_catalog.widen();
        self.pack_search(cx);
    }

    /// Move the result window one page back.
    pub fn pack_narrow(&mut self, cx: &mut Context<Self>) {
        self.state.pack_catalog.narrow();
        self.pack_search(cx);
    }

    /// Load the version list of a catalog project.
    pub fn pack_open_project(
        &mut self,
        provider: String,
        provider_id: String,
        cx: &mut Context<Self>,
    ) {
        let catalog = &mut self.state.pack_catalog;
        catalog.open = catalog
            .rows
            .iter()
            .find(|row| row.provider == provider && row.provider_id == provider_id)
            .cloned();
        catalog.versions.clear();
        catalog.selected_version = None;
        catalog.versions_loading = true;
        catalog.versions_error = None;
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let result = client
                .pack_project_versions(provider.clone(), provider_id.clone())
                .await;
            let _ = this.update(cx, |this, cx| {
                let catalog = &mut this.state.pack_catalog;
                catalog.versions_loading = false;
                match result {
                    Ok(versions) => {
                        catalog.versions =
                            versions.iter().map(PackVersionRow::from_version).collect();
                        catalog.versions_error = None;
                    }
                    Err(error) => {
                        catalog.versions_error = Some(error_text(&error));
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Close the project detail panel.
    pub fn pack_close_project(&mut self, cx: &mut Context<Self>) {
        let catalog = &mut self.state.pack_catalog;
        catalog.open = None;
        catalog.versions.clear();
        catalog.selected_version = None;
        catalog.versions_error = None;
        cx.notify();
    }

    /// Expand one version row in the detail panel.
    pub fn pack_select_version(&mut self, index: usize, cx: &mut Context<Self>) {
        let catalog = &mut self.state.pack_catalog;
        catalog.selected_version = (catalog.selected_version != Some(index)).then_some(index);
        cx.notify();
    }

    // import review

    /// Probe, import and trust-review the typed path. Nothing is installed.
    pub fn pack_detect(&mut self, cx: &mut Context<Self>) {
        let path = match &self.state.pack_import {
            Some(import) => import.path.trim().to_owned(),
            None => String::new(),
        };
        if path.is_empty() {
            self.notify_toast(
                "Enter a pack file or folder path first",
                ToastTone::Warn,
                cx,
            );
            return;
        }
        if self.state.pack_import.is_none() {
            self.state.pack_import = Some(PackImportState::new(path.clone()));
        }
        let Some(import) = self.state.pack_import.as_mut() else {
            return;
        };
        import.loading = true;
        import.error = None;
        import.review = None;
        import.trust = None;
        import.validation = None;
        import.detections.clear();
        import.best = None;
        import.trust_ack = false;
        self.pack_overlay = Some(PackOverlay::Review);
        self.focus = Focus::None;

        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let detections = client.detect_pack_import(path.clone()).await;
            let review = client
                .review_pack_import(path.clone(), PackReviewOptions::default())
                .await;
            let trust = match &review {
                Ok(_) => client.pack_trust_report(path.clone()).await.ok(),
                Err(_) => None,
            };
            let _ = this.update(cx, |this, cx| {
                let Some(import) = this.state.pack_import.as_mut() else {
                    return;
                };
                import.loading = false;
                match detections {
                    Ok(detections) => {
                        import.best = detections.best.clone();
                        import.detections = detections
                            .detections
                            .iter()
                            .map(|row| PackDetectionRow {
                                format: row.format.clone(),
                                confidence: (row.confidence * 100.).round().clamp(0., 100.) as u8,
                                confident: row.confident,
                            })
                            .collect();
                    }
                    Err(error) => {
                        import.error = Some(error_text(&error));
                    }
                }
                match review {
                    Ok(review) => import.review = Some(review),
                    Err(error) => {
                        import.error = Some(error_text(&error));
                    }
                }
                import.trust = trust;
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Flip the install side (client or server).
    pub fn pack_set_side(&mut self, side: &str, cx: &mut Context<Self>) {
        if let Some(import) = self.state.pack_import.as_mut() {
            import.side = side.to_owned();
        }
        cx.notify();
    }

    /// Flip optional content in the install plan.
    pub fn pack_toggle_optional(&mut self, cx: &mut Context<Self>) {
        if let Some(import) = self.state.pack_import.as_mut() {
            import.include_optional = !import.include_optional;
        }
        cx.notify();
    }

    /// Flip the loss policy of the install plan.
    pub fn pack_toggle_loss(&mut self, cx: &mut Context<Self>) {
        if let Some(import) = self.state.pack_import.as_mut() {
            import.fail_on_loss = !import.fail_on_loss;
        }
        cx.notify();
    }

    /// Acknowledge non-blocking trust warnings.
    pub fn pack_toggle_trust_ack(&mut self, cx: &mut Context<Self>) {
        if let Some(import) = self.state.pack_import.as_mut() {
            import.trust_ack = !import.trust_ack;
        }
        cx.notify();
    }

    /// Run the extra strict validation on demand (archive gate + parsed lock).
    pub fn pack_validate(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self
            .state
            .pack_import
            .as_ref()
            .map(|import| import.path.trim().to_owned())
        else {
            return;
        };
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let result = client.validate_pack(path).await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(validation) => {
                        let invalid = !validation.valid;
                        let message = if invalid {
                            validation
                                .errors
                                .first()
                                .cloned()
                                .unwrap_or_else(|| "validation failed".to_owned())
                        } else {
                            "Pack validated".to_owned()
                        };
                        if let Some(import) = this.state.pack_import.as_mut() {
                            import.validation = Some(validation);
                        }
                        this.notify_toast(
                            message,
                            if invalid {
                                ToastTone::Error
                            } else {
                                ToastTone::Success
                            },
                            cx,
                        );
                    }
                    Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Close the import review and drop the staged review state.
    pub fn pack_close_review(&mut self, cx: &mut Context<Self>) {
        if self
            .state
            .pack_install
            .as_ref()
            .is_some_and(|install| install.running)
        {
            self.notify_toast(
                "Cancel the running install before closing the review",
                ToastTone::Warn,
                cx,
            );
            return;
        }
        self.pack_overlay = None;
        self.state.pack_import = None;
        self.state.pack_install = None;
        cx.notify();
    }

    /// Install the reviewed pack, asking for processor consent first when needed.
    pub fn pack_install(&mut self, cx: &mut Context<Self>) {
        if self
            .state
            .pack_install
            .as_ref()
            .is_some_and(|install| install.running)
        {
            self.notify_toast("An install is already running", ToastTone::Warn, cx);
            return;
        }
        let (block, needs_processors) = match self.state.pack_import.as_ref() {
            Some(import) => (import.install_block(), import.needs_processors()),
            None => return,
        };
        if let Some(reason) = block {
            self.notify_toast(reason, ToastTone::Warn, cx);
            return;
        }
        if needs_processors {
            self.pack_overlay = Some(PackOverlay::Consent);
            cx.notify();
            return;
        }
        self.start_pack_install(None, cx);
    }

    /// Allow installer processors once and continue.
    pub fn pack_allow_processors(&mut self, cx: &mut Context<Self>) {
        self.start_pack_install(Some(ProcessorConsent::default()), cx);
    }

    /// Deny installer processors; the pack is not installed.
    pub fn pack_deny_processors(&mut self, cx: &mut Context<Self>) {
        self.pack_overlay = Some(PackOverlay::Review);
        self.notify_toast(
            "Install cancelled: the pack needs installer processors you have not allowed",
            ToastTone::Warn,
            cx,
        );
    }

    fn start_pack_install(&mut self, consent: Option<ProcessorConsent>, cx: &mut Context<Self>) {
        let Some(import) = self.state.pack_import.as_ref() else {
            return;
        };
        let review = import.review.clone();
        let path = non_empty(&import.path);
        let include_optional = import.include_optional;
        let fail_on_loss = import.fail_on_loss;
        let side = import.side.clone();
        let loader = import.loader();
        let (Some(review), Some(path)) = (review, path) else {
            self.notify_toast("Review the pack before installing it", ToastTone::Warn, cx);
            return;
        };
        let target = self.unique_instance_id(&review.name);
        let name = review.name.clone();
        let game_version = review.game_version.clone();
        let loader_version = review.loader_version.clone();
        let channel = app_state::channel_for(&game_version, &self.state.versions);
        let memory = self.settings.memory_mb;
        let hint = review.format.clone();

        let token = LauncherClient::cancel_token();
        self.pack_install_cancel = Some(token.clone());
        self.state.pack_install = Some(PackInstallState::starting(target.clone(), name.clone()));
        self.pack_overlay = Some(PackOverlay::Review);

        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let install_side = if side == "server" {
                InstallSide::Server
            } else {
                InstallSide::Client
            };
            let instance = match InstanceId::parse(&target) {
                Ok(id) => id,
                Err(error) => {
                    let _ = this.update(cx, |this, cx| {
                        if let Some(install) = this.state.pack_install.as_mut() {
                            install.running = false;
                            install.error = Some(error.to_string());
                        }
                        cx.notify();
                    });
                    return;
                }
            };

            // forge/neoforge installers run processors; the consent block travels on
            // the install request itself, so the base install is done first and the
            // pack install then finds a ready instance and skips that step.
            let mut base_error = None;
            if let Some(consent) = consent {
                let create =
                    CreateInstanceRequest::new(target.clone(), name.clone(), game_version.clone())
                        .with_loader(match loader {
                            Some(loader) => loader.to_spec(loader_version.clone()),
                            None => Loader::Vanilla.to_spec(None),
                        })
                        .with_memory(app_state::memory_spec(memory));
                let install = InstallRequest {
                    instance_id: instance.clone(),
                    game: GameRef {
                        version: game_version.clone(),
                        channel,
                    },
                    loader: loader.and_then(|loader| {
                        (loader != Loader::Vanilla).then(|| LoaderRequest {
                            id: loader.to_id(),
                            version: loader_version.clone().unwrap_or_default(),
                        })
                    }),
                    side: install_side,
                    options: InstallOptions {
                        processors: consent,
                        ..InstallOptions::default()
                    },
                    java: RuntimePreference::Auto,
                };
                match client.create_instance(create).await {
                    Ok(_) => {
                        if let Err(error) = client.install(install).await {
                            base_error = Some(error);
                        }
                    }
                    Err(error) => base_error = Some(error),
                }
            }

            if let Some(error) = base_error {
                let _ = this.update(cx, |this, cx| {
                    if let Some(install) = this.state.pack_install.as_mut() {
                        install.running = false;
                        install.error = Some(error_text(&error));
                    }
                    this.pack_install_cancel = None;
                    this.notify_toast(error_text(&error), tone_for(&error), cx);
                    cx.notify();
                });
                return;
            }

            let request = PackInstallPackRequest {
                source: std::path::PathBuf::from(path),
                instance_id: target.clone(),
                name: Some(name.clone()),
                side,
                include_optional,
                fail_on_loss,
                overwrite_user_data: false,
                concurrency: 4,
                hint: Some(hint),
                remote: None,
            };
            let result = client.install_pack(request, token).await;
            let _ = this.update(cx, |this, cx| {
                this.pack_install_cancel = None;
                match result {
                    Ok(result) => {
                        let artifacts = result.artifacts;
                        let version = result.pack_version.clone();
                        let installed_id = result.instance_id.clone();
                        if let Some(install) = this.state.pack_install.as_mut() {
                            install.running = false;
                            install.progress = 1.0;
                            install.phase = "finished".to_owned();
                            install.result = Some(result);
                        }
                        this.selected = Some(installed_id);
                        this.state.pack_import = None;
                        this.pack_overlay = None;
                        this.notify_toast(
                            format!("{name} {version} installed · {artifacts} artifacts"),
                            ToastTone::Success,
                            cx,
                        );
                        this.refresh(
                            Refresh {
                                packs: true,
                                instances: true,
                                detail: true,
                                ..Refresh::default()
                            },
                            cx,
                        );
                    }
                    Err(error) => {
                        if let Some(install) = this.state.pack_install.as_mut() {
                            install.running = false;
                            install.error = Some(error_text(&error));
                        }
                        this.notify_toast(error_text(&error), tone_for(&error), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Ask the running pack install to stop.
    pub fn pack_cancel_install(&mut self, cx: &mut Context<Self>) {
        if let Some(token) = &self.pack_install_cancel {
            token.cancel();
            self.notify_toast("Stopping the install…", ToastTone::Info, cx);
        }
        cx.notify();
    }

    /// Drop the finished install panel.
    #[allow(dead_code)] // the review modal clears itself on success; kept for a future job tray
    pub fn pack_dismiss_install(&mut self, cx: &mut Context<Self>) {
        if self
            .state
            .pack_install
            .as_ref()
            .is_some_and(|install| install.running)
        {
            return;
        }
        self.state.pack_install = None;
        cx.notify();
    }

    // installed packs

    /// Reload the manifest links.
    pub fn pack_refresh(&mut self, cx: &mut Context<Self>) {
        self.refresh(
            Refresh {
                packs: true,
                instances: true,
                ..Refresh::default()
            },
            cx,
        );
        self.notify_toast("Refreshing installed packs", ToastTone::Info, cx);
    }

    /// Check one instance against its remote and keep the review for the diff dialog.
    pub fn pack_check_update(&mut self, instance_id: String, cx: &mut Context<Self>) {
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let result = client.check_pack_updates(instance_id.clone()).await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(review) => {
                        let row = PackUpdateRow::from_review(&review);
                        let status = row.status_line();
                        this.state.set_pack_update(&instance_id, row);
                        this.notify_toast(status, ToastTone::Info, cx);
                    }
                    Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Check every linked pack against its remote, one after another.
    pub fn pack_check_all(&mut self, cx: &mut Context<Self>) {
        let ids: Vec<String> = self
            .state
            .packs
            .iter()
            .map(|pack| pack.instance_id.clone())
            .collect();
        if ids.is_empty() {
            return;
        }
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let mut failures = 0usize;
            for id in ids {
                let result = client.check_pack_updates(id.clone()).await;
                let _ = this.update(cx, |this, cx| {
                    match result {
                        Ok(review) => {
                            this.state
                                .set_pack_update(&id, PackUpdateRow::from_review(&review));
                        }
                        Err(_) => failures += 1,
                    }
                    cx.notify();
                });
            }
            let _ = this.update(cx, |this, cx| {
                if failures > 0 {
                    this.notify_toast(
                        format!(
                            "{failures} pack check(s) failed; see the rows that stayed unchecked"
                        ),
                        ToastTone::Warn,
                        cx,
                    );
                }
            });
        })
        .detach();
        self.notify_toast("Checking every linked pack…", ToastTone::Info, cx);
    }

    /// Open the diff dialog for a checked instance.
    pub fn pack_open_update(&mut self, instance_id: String, cx: &mut Context<Self>) {
        let checked = self
            .state
            .packs
            .iter()
            .any(|pack| pack.instance_id == instance_id && pack.update.is_some());
        if !checked {
            self.notify_toast("Check for updates first", ToastTone::Warn, cx);
            return;
        }
        self.pack_update_instance = Some(instance_id);
        self.pack_overlay = Some(PackOverlay::Update);
        cx.notify();
    }

    /// Apply the checked update (conflicts are refused by the facade).
    pub fn pack_sync(&mut self, instance_id: String, cx: &mut Context<Self>) {
        if self.pack_sync_cancel.is_some() {
            self.notify_toast("A sync is already running", ToastTone::Warn, cx);
            return;
        }
        let token = LauncherClient::cancel_token();
        self.pack_sync_cancel = Some(token.clone());
        let client = self.client.clone();
        let target = instance_id.clone();
        cx.spawn(async move |this, cx| {
            let result = client
                .sync_pack(target.clone(), PackSyncRequest::default(), token)
                .await;
            let _ = this.update(cx, |this, cx| {
                this.pack_sync_cancel = None;
                this.report_sync(target.clone(), result, cx);
            });
        })
        .detach();
        self.notify_toast("Syncing the pack…", ToastTone::Info, cx);
    }

    fn report_sync(
        &mut self,
        instance_id: String,
        result: Result<PackSyncResult, ApiError>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(result) => {
                let applied = result.applied;
                let to_version = result.to_version.clone();
                if let Some(pack) = self
                    .state
                    .packs
                    .iter_mut()
                    .find(|pack| pack.instance_id == instance_id)
                {
                    pack.release = Some(to_version.clone());
                    pack.update = None;
                }
                if self.pack_update_instance.as_deref() == Some(instance_id.as_str()) {
                    self.pack_update_instance = None;
                    self.pack_overlay = None;
                }
                self.notify_toast(
                    format!("Synced to {to_version} · {applied} file(s) applied"),
                    ToastTone::Success,
                    cx,
                );
                self.refresh(
                    Refresh {
                        packs: true,
                        instances: true,
                        ..Refresh::default()
                    },
                    cx,
                );
            }
            Err(error) => self.notify_toast(error_text(&error), tone_for(&error), cx),
        }
        cx.notify();
    }

    /// Apply an update from the diff dialog.
    pub fn pack_apply_update(&mut self, cx: &mut Context<Self>) {
        let Some(instance_id) = self.pack_update_instance.clone() else {
            return;
        };
        self.pack_sync(instance_id, cx);
    }

    /// Restore the newest saved release.
    pub fn pack_rollback(&mut self, instance_id: String, cx: &mut Context<Self>) {
        let client = self.client.clone();
        let target = instance_id.clone();
        cx.spawn(async move |this, cx| {
            let result = client.rollback_pack(target.clone(), None).await;
            let _ = this.update(cx, |this, cx| {
                this.report_sync(target.clone(), result, cx);
            });
        })
        .detach();
        self.notify_toast("Rolling back to the previous release…", ToastTone::Info, cx);
    }

    /// Stop following the remote. Installed files stay.
    pub fn pack_detach(&mut self, instance_id: String, cx: &mut Context<Self>) {
        let client = self.client.clone();
        let target = instance_id.clone();
        cx.spawn(async move |this, cx| {
            let result = client.detach_pack(target.clone()).await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        if this.pack_update_instance.as_deref() == Some(target.as_str()) {
                            this.pack_update_instance = None;
                            this.pack_overlay = None;
                        }
                        this.notify_toast(
                            "Detached: installed files stay on disk",
                            ToastTone::Info,
                            cx,
                        );
                        this.refresh(
                            Refresh {
                                packs: true,
                                instances: true,
                                ..Refresh::default()
                            },
                            cx,
                        );
                    }
                    Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    // export

    /// Open the export dialog for an installed pack.
    pub fn pack_open_export(
        &mut self,
        instance_id: String,
        instance_name: String,
        cx: &mut Context<Self>,
    ) {
        self.state.pack_export = Some(PackExportState::new(instance_id, instance_name));
        self.pack_overlay = Some(PackOverlay::Export);
        self.focus = Focus::None;
        cx.notify();
    }

    /// Pick an export format; the loss preview is invalidated.
    pub fn pack_set_export_format(&mut self, format: &str, cx: &mut Context<Self>) {
        if let Some(export) = self.state.pack_export.as_mut() {
            export.format = format.to_owned();
            export.preview = None;
            export.saved = None;
            export.error = None;
        }
        cx.notify();
    }

    fn export_options(&self, with_destination: bool) -> PackExportOptions {
        let export = self.state.pack_export.as_ref();
        let fail_on_loss = export.is_some_and(|export| export.fail_on_loss);
        let destination = export
            .filter(|_| with_destination)
            .and_then(|export| non_empty(&export.destination))
            .map(std::path::PathBuf::from);
        PackExportOptions {
            fail_on_loss,
            destination,
            ..PackExportOptions::default()
        }
    }

    /// Build the archive in memory to show the real loss report.
    pub fn pack_export_preview(&mut self, cx: &mut Context<Self>) {
        let Some(export) = self.state.pack_export.as_ref() else {
            return;
        };
        let instance_id = export.instance_id.clone();
        let format = export.format.clone();
        let options = self.export_options(false);
        if let Some(export) = self.state.pack_export.as_mut() {
            export.running = true;
            export.error = None;
            export.saved = None;
        }
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let result = client.export_pack(instance_id, format, options).await;
            let _ = this.update(cx, |this, cx| {
                let Some(export) = this.state.pack_export.as_mut() else {
                    return;
                };
                export.running = false;
                match result {
                    Ok(result) => {
                        export.preview = Some(app_state::PackExportPreview::from_result(&result));
                        export.error = None;
                    }
                    Err(error) => export.error = Some(error_text(&error)),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Write the archive into the chosen directory.
    pub fn pack_export_save(&mut self, cx: &mut Context<Self>) {
        let Some(export) = self.state.pack_export.as_ref() else {
            return;
        };
        if export.destination.trim().is_empty() {
            self.notify_toast("Choose a destination folder first", ToastTone::Warn, cx);
            return;
        }
        let instance_id = export.instance_id.clone();
        let format = export.format.clone();
        let options = self.export_options(true);
        if let Some(export) = self.state.pack_export.as_mut() {
            export.running = true;
            export.error = None;
        }
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let result = client.export_pack(instance_id, format, options).await;
            let _ = this.update(cx, |this, cx| {
                let Some(export) = this.state.pack_export.as_mut() else {
                    return;
                };
                export.running = false;
                match result {
                    Ok(result) => match &result.path {
                        Some(path) => {
                            let saved = path.display().to_string();
                            export.saved = Some(saved.clone());
                            this.notify_toast(
                                format!("Exported to {saved}"),
                                ToastTone::Success,
                                cx,
                            );
                        }
                        None => {
                            export.error =
                                Some("the exporter returned bytes, not a directory".to_owned());
                        }
                    },
                    Err(error) => export.error = Some(error_text(&error)),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Close the export dialog.
    pub fn pack_close_export(&mut self, cx: &mut Context<Self>) {
        if self
            .state
            .pack_export
            .as_ref()
            .is_some_and(|export| export.running)
        {
            return;
        }
        self.state.pack_export = None;
        if self.pack_overlay == Some(PackOverlay::Export) {
            self.pack_overlay = None;
        }
        cx.notify();
    }

    // publish

    /// Pick the instance a publish starts from.
    pub fn pack_publish_instance(&mut self, instance_id: &str, cx: &mut Context<Self>) {
        if let Some(pack) = self
            .state
            .packs
            .iter()
            .find(|pack| pack.instance_id == instance_id)
        {
            let mut draft = PackPublishDraft::for_pack(pack);
            draft.provider = self.state.pack_publish.provider.clone();
            draft.owner = self.state.pack_publish.owner.clone();
            draft.repo = self.state.pack_publish.repo.clone();
            self.state.pack_publish = draft;
        }
        cx.notify();
    }

    /// Pick a git host.
    pub fn pack_publish_provider(&mut self, provider: &str, cx: &mut Context<Self>) {
        self.state.pack_publish.provider = provider.to_owned();
        self.state.pack_publish.preview = None;
        cx.notify();
    }

    /// Pick a release channel.
    pub fn pack_publish_channel(&mut self, channel: &str, cx: &mut Context<Self>) {
        self.state.pack_publish.channel = channel.to_owned();
        cx.notify();
    }

    fn publish_request(&self) -> Result<PackPublishRequest, String> {
        let draft = &self.state.pack_publish;
        if !draft.can_submit() {
            return Err("Fill in the pack id, name, version and repository first".to_owned());
        }
        let hosted = matches!(draft.provider.as_str(), "github" | "gitlab");
        let (owner, name, url) = if hosted {
            (
                Some(draft.owner.trim().to_owned()),
                Some(draft.repo.trim().to_owned()),
                None,
            )
        } else {
            (None, None, Some(draft.repo.trim().to_owned()))
        };
        Ok(PackPublishRequest {
            instance_id: draft.instance_id.clone(),
            pack_id: draft.pack_id.trim().to_owned(),
            name: draft.name.trim().to_owned(),
            version: draft.version.trim().to_owned(),
            summary: non_empty(&draft.summary),
            description: non_empty(&draft.changelog),
            authors: Vec::new(),
            license: None,
            channel: draft.channel.clone(),
            repository: PackPublishRepository {
                provider: draft.provider.clone(),
                owner,
                name,
                url,
                branch: non_empty(&draft.branch),
            },
            author_name: "Clyro Publisher".to_owned(),
            author_email: "publisher@localhost".to_owned(),
            commit_message: None,
            tag: non_empty(&draft.tag),
            release_body: non_empty(&draft.changelog),
            decisions: BTreeMap::new(),
            curseforge_files: BTreeMap::new(),
            max_embedded_bytes: None,
            dry_run: draft.dry_run,
            force: false,
        })
    }

    /// Scan the instance and show the publish plan without writing anything.
    pub fn pack_publish_preview(&mut self, cx: &mut Context<Self>) {
        let request = match self.publish_request() {
            Ok(request) => request,
            Err(reason) => {
                self.notify_toast(reason, ToastTone::Warn, cx);
                return;
            }
        };
        self.state.pack_publish.running = true;
        self.state.pack_publish.error = None;
        self.state.pack_publish.phase = "scanning".to_owned();
        self.state.pack_publish.progress = 0.0;
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let result = client.preview_pack_publish(request).await;
            let _ = this.update(cx, |this, cx| {
                this.state.pack_publish.running = false;
                match result {
                    Ok(preview) => {
                        this.state.pack_publish.preview = Some(preview);
                        this.state.pack_publish.error = None;
                    }
                    Err(error) => {
                        this.state.pack_publish.error = Some(error_text(&error));
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Publish, or dry-run the same request.
    pub fn pack_publish_run(&mut self, dry_run: bool, cx: &mut Context<Self>) {
        let mut request = match self.publish_request() {
            Ok(request) => request,
            Err(reason) => {
                self.notify_toast(reason, ToastTone::Warn, cx);
                return;
            }
        };
        request.dry_run = dry_run;
        self.state.pack_publish.running = true;
        self.state.pack_publish.dry_run = dry_run;
        self.state.pack_publish.error = None;
        self.state.pack_publish.result = None;
        self.state.pack_publish.phase = "layout".to_owned();
        self.state.pack_publish.progress = 0.0;
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let result = client.publish_pack(request).await;
            let _ = this.update(cx, |this, cx| {
                this.state.pack_publish.running = false;
                match result {
                    Ok(published) => {
                        let line = if published.published {
                            match &published.release_url {
                                Some(url) => format!("Published {} · {url}", published.repository),
                                None => format!("Published {}", published.repository),
                            }
                        } else {
                            "Dry run finished: nothing was pushed".to_owned()
                        };
                        let tone = if published.published {
                            ToastTone::Success
                        } else {
                            ToastTone::Info
                        };
                        this.state.pack_publish.preview = Some(published.preview.clone());
                        this.state.pack_publish.result = Some(published);
                        this.notify_toast(line, tone, cx);
                    }
                    Err(error) => {
                        this.state.pack_publish.error = Some(error_text(&error));
                        this.notify_toast(error_text(&error), tone_for(&error), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    // fork / upstream

    /// Open the fork dialog for an installed pack.
    pub fn pack_open_fork(
        &mut self,
        instance_id: String,
        instance_name: String,
        cx: &mut Context<Self>,
    ) {
        self.state.pack_fork = Some(PackForkDraft::new(instance_id, instance_name));
        self.pack_overlay = Some(PackOverlay::Fork);
        self.focus = Focus::None;
        cx.notify();
    }

    fn fork_request(&self) -> Result<PackForkRequest, String> {
        let Some(fork) = self.state.pack_fork.as_ref() else {
            return Err("No fork dialog is open".to_owned());
        };
        if fork.upstream.trim().is_empty() {
            return Err("Paste the upstream Git URL first".to_owned());
        }
        Ok(PackForkRequest {
            upstream_url: fork.upstream.trim().to_owned(),
            branch: non_empty(&fork.branch),
            instance_id: fork.instance_id.clone(),
            new_name: non_empty(&fork.new_name),
        })
    }

    /// Compare the instance with upstream; nothing is changed.
    pub fn pack_fork_compare(&mut self, cx: &mut Context<Self>) {
        let request = match self.fork_request() {
            Ok(request) => request,
            Err(reason) => {
                self.notify_toast(reason, ToastTone::Warn, cx);
                return;
            }
        };
        let instance_id = request.instance_id.clone();
        if let Some(fork) = self.state.pack_fork.as_mut() {
            fork.running = true;
            fork.error = None;
        }
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let result = client.compare_fork(instance_id, request).await;
            let _ = this.update(cx, |this, cx| {
                let Some(fork) = this.state.pack_fork.as_mut() else {
                    return;
                };
                fork.running = false;
                match result {
                    Ok(comparison) => {
                        fork.comparison = Some(comparison);
                        fork.error = None;
                    }
                    Err(error) => fork.error = Some(error_text(&error)),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Clone the instance under a new name and compare it with upstream.
    pub fn pack_fork_clone(&mut self, cx: &mut Context<Self>) {
        let request = match self.fork_request() {
            Ok(request) => request,
            Err(reason) => {
                self.notify_toast(reason, ToastTone::Warn, cx);
                return;
            }
        };
        if request.new_name.is_none() {
            self.notify_toast("Give the fork a name first", ToastTone::Warn, cx);
            return;
        }
        if let Some(fork) = self.state.pack_fork.as_mut() {
            fork.running = true;
            fork.error = None;
        }
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let result = client.fork_pack(request).await;
            let _ = this.update(cx, |this, cx| {
                let Some(fork) = this.state.pack_fork.as_mut() else {
                    return;
                };
                fork.running = false;
                match result {
                    Ok(outcome) => {
                        let target = outcome.instance_id.clone();
                        fork.instance_id = outcome.instance_id;
                        fork.comparison = Some(outcome.comparison);
                        this.notify_toast(format!("Forked into {target}"), ToastTone::Success, cx);
                        this.refresh(
                            Refresh {
                                instances: true,
                                packs: true,
                                ..Refresh::default()
                            },
                            cx,
                        );
                    }
                    Err(error) => fork.error = Some(error_text(&error)),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Follow the compared upstream commit (attach, without touching files).
    pub fn pack_attach_upstream(&mut self, cx: &mut Context<Self>) {
        let Some(fork) = self.state.pack_fork.as_ref() else {
            return;
        };
        let Some(comparison) = fork.comparison.as_ref() else {
            self.notify_toast("Compare with upstream first", ToastTone::Warn, cx);
            return;
        };
        let instance_id = fork.instance_id.clone();
        let remote = PackRemoteLink {
            provider: "git".to_owned(),
            pack_id: None,
            url: comparison.upstream.clone(),
            reference: comparison.commit.clone(),
            tag: None,
            channel: None,
            mode: "track".to_owned(),
        };
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let result = client.attach_pack(instance_id, remote).await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.pack_overlay = None;
                        this.state.pack_fork = None;
                        this.notify_toast("Following the upstream release", ToastTone::Success, cx);
                        this.refresh(
                            Refresh {
                                packs: true,
                                instances: true,
                                ..Refresh::default()
                            },
                            cx,
                        );
                    }
                    Err(error) => {
                        if let Some(fork) = this.state.pack_fork.as_mut() {
                            fork.error = Some(error_text(&error));
                        }
                        this.notify_toast(error_text(&error), tone_for(&error), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Close the fork dialog.
    pub fn pack_close_fork(&mut self, cx: &mut Context<Self>) {
        if self
            .state
            .pack_fork
            .as_ref()
            .is_some_and(|fork| fork.running)
        {
            return;
        }
        self.state.pack_fork = None;
        if self.pack_overlay == Some(PackOverlay::Fork) {
            self.pack_overlay = None;
        }
        cx.notify();
    }

    // provider keys

    /// Read the stored CurseForge key status (never the value).
    pub fn refresh_provider_key(&mut self, cx: &mut Context<Self>) {
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let result = client.has_provider_api_key("curseforge".to_owned()).await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(present) => this.state.provider_key = Some(present),
                    Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Store the typed CurseForge key.
    pub fn pack_save_key(&mut self, cx: &mut Context<Self>) {
        let key = self.pack_key_draft.trim().to_owned();
        if key.is_empty() {
            self.notify_toast("Paste a CurseForge API key first", ToastTone::Warn, cx);
            return;
        }
        self.pack_key_busy = true;
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let result = client
                .set_provider_api_key("curseforge".to_owned(), key)
                .await;
            let _ = this.update(cx, |this, cx| {
                this.pack_key_busy = false;
                match result {
                    Ok(()) => {
                        this.pack_key_draft.clear();
                        this.state.provider_key = Some(true);
                        this.focus = Focus::None;
                        this.notify_toast("CurseForge key stored", ToastTone::Success, cx);
                    }
                    Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Remove the stored CurseForge key.
    pub fn pack_remove_key(&mut self, cx: &mut Context<Self>) {
        self.pack_key_busy = true;
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let result = client
                .remove_provider_api_key("curseforge".to_owned())
                .await;
            let _ = this.update(cx, |this, cx| {
                this.pack_key_busy = false;
                match result {
                    Ok(()) => {
                        this.state.provider_key = Some(false);
                        this.notify_toast("CurseForge key removed", ToastTone::Info, cx);
                    }
                    Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    // field plumbing

    /// Escape closes whichever pack dialog is open.
    pub fn close_pack_overlay(&mut self, cx: &mut Context<Self>) {
        match self.pack_overlay {
            Some(PackOverlay::Review) => self.pack_close_review(cx),
            Some(PackOverlay::Export) => self.pack_close_export(cx),
            Some(PackOverlay::Fork) => self.pack_close_fork(cx),
            Some(PackOverlay::Consent) => {
                self.pack_overlay = Some(PackOverlay::Review);
                cx.notify();
            }
            Some(PackOverlay::Update) => {
                self.pack_update_instance = None;
                self.pack_overlay = None;
                cx.notify();
            }
            None => {}
        }
    }

    fn pack_field_mut(&mut self, field: PackField) -> Option<&mut String> {
        match field {
            PackField::Search => Some(&mut self.state.pack_catalog.query),
            PackField::GameVersion => Some(&mut self.state.pack_catalog.game_version),
            PackField::ImportPath => {
                if self.state.pack_import.is_none() {
                    self.state.pack_import = Some(PackImportState::new(String::new()));
                }
                self.state
                    .pack_import
                    .as_mut()
                    .map(|import| &mut import.path)
            }
            PackField::ExportDestination => self
                .state
                .pack_export
                .as_mut()
                .map(|export| &mut export.destination),
            PackField::PublishPackId => Some(&mut self.state.pack_publish.pack_id),
            PackField::PublishName => Some(&mut self.state.pack_publish.name),
            PackField::PublishVersion => Some(&mut self.state.pack_publish.version),
            PackField::PublishSummary => Some(&mut self.state.pack_publish.summary),
            PackField::PublishChangelog => Some(&mut self.state.pack_publish.changelog),
            PackField::PublishOwner => Some(&mut self.state.pack_publish.owner),
            PackField::PublishRepo => Some(&mut self.state.pack_publish.repo),
            PackField::PublishBranch => Some(&mut self.state.pack_publish.branch),
            PackField::PublishTag => Some(&mut self.state.pack_publish.tag),
            PackField::ForkUpstream => self.state.pack_fork.as_mut().map(|fork| &mut fork.upstream),
            PackField::ForkBranch => self.state.pack_fork.as_mut().map(|fork| &mut fork.branch),
            PackField::ForkName => self.state.pack_fork.as_mut().map(|fork| &mut fork.new_name),
            PackField::ProviderKey => Some(&mut self.pack_key_draft),
        }
    }

    fn pack_field_push(&mut self, field: PackField, text: &str) {
        if let Some(value) = self.pack_field_mut(field) {
            value.push_str(text);
        }
    }

    fn pack_field_backspace(&mut self, field: PackField) {
        if let Some(value) = self.pack_field_mut(field) {
            value.pop();
        }
    }

    fn pack_field_enter(&mut self, field: PackField, cx: &mut Context<Self>) {
        match field {
            PackField::Search | PackField::GameVersion => self.pack_search(cx),
            PackField::ImportPath => self.pack_detect(cx),
            PackField::ExportDestination => self.pack_export_preview(cx),
            PackField::PublishPackId
            | PackField::PublishName
            | PackField::PublishVersion
            | PackField::PublishSummary
            | PackField::PublishChangelog
            | PackField::PublishOwner
            | PackField::PublishRepo
            | PackField::PublishBranch
            | PackField::PublishTag => self.pack_publish_preview(cx),
            PackField::ForkUpstream | PackField::ForkBranch | PackField::ForkName => {
                self.pack_fork_compare(cx)
            }
            PackField::ProviderKey => self.pack_save_key(cx),
        }
    }

    // ---- accounts ---------------------------------------------------------

    pub fn use_account(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let _ = window;
        let Ok(uuid) = Uuid::parse_str(&id) else {
            self.notify_toast("Unknown account id", ToastTone::Error, cx);
            return;
        };
        let name = self
            .accounts()
            .iter()
            .find(|account| account.id == id)
            .map(|account| account.name.clone())
            .unwrap_or_default();
        let client = self.client.clone();
        self.run_command(
            cx,
            async move { client.set_active_account(Some(uuid)).await },
            move |this, result, cx| {
                report(this, result, cx, format!("Now playing as {name}"));
                this.refresh(
                    Refresh {
                        accounts: true,
                        ..Refresh::default()
                    },
                    cx,
                );
            },
        );
    }

    pub fn remove_account(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let _ = window;
        let Ok(uuid) = Uuid::parse_str(&id) else {
            self.notify_toast("Unknown account id", ToastTone::Error, cx);
            return;
        };
        let name = self
            .accounts()
            .iter()
            .find(|account| account.id == id)
            .map(|account| account.name.clone())
            .unwrap_or_default();
        let client = self.client.clone();
        self.run_command(
            cx,
            async move { client.remove_account(uuid).await },
            move |this, result, cx| {
                report(this, result, cx, format!("Removed {name}"));
                this.refresh(
                    Refresh {
                        accounts: true,
                        ..Refresh::default()
                    },
                    cx,
                );
            },
        );
    }

    pub fn open_account_form(&mut self, cx: &mut Context<Self>) {
        self.account_form = true;
        self.account_draft.clear();
        self.focus = Focus::Account;
        cx.notify();
    }

    pub fn close_account_form(&mut self, cx: &mut Context<Self>) {
        self.account_form = false;
        self.account_draft.clear();
        if self.focus == Focus::Account {
            self.focus = Focus::None;
        }
        cx.notify();
    }

    pub fn submit_account(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let _ = window;
        let name = self.account_draft.trim().to_owned();
        if name.chars().count() < 3 {
            self.notify_toast(
                "Profile names need at least 3 characters",
                ToastTone::Warn,
                cx,
            );
            return;
        }
        self.account_form = false;
        self.account_draft.clear();
        self.focus = Focus::None;
        let client = self.client.clone();
        self.run_command(
            cx,
            async move {
                let account = client.add_offline_account(name).await?;
                client.set_active_account(Some(account.id)).await?;
                Ok(account)
            },
            move |this, result, cx| match result {
                Ok(account) => {
                    this.notify_toast(
                        format!("Offline profile {} added", account.username),
                        ToastTone::Success,
                        cx,
                    );
                    this.refresh(
                        Refresh {
                            accounts: true,
                            ..Refresh::default()
                        },
                        cx,
                    );
                }
                Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
            },
        );
    }

    /// full microsoft device-code login. the modal shows the code as soon as
    /// microsoft answers; sign-in itself happens in the browser.
    pub fn start_microsoft_login(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let _ = window;
        if !self.has_microsoft() {
            self.notify_toast(
                "Microsoft sign-in needs a client id — add it in Settings",
                ToastTone::Warn,
                cx,
            );
            return;
        }
        if self.ms_login.is_some() {
            return;
        }
        self.ms_login = Some(MsLogin::Starting);
        self.menu = None;
        self.filter_open = false;
        cx.notify();

        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let login: MicrosoftLogin = client.microsoft_login();
            let (prompt, handle) = login.into_parts();
            if let Ok(prompt) = prompt.await {
                let _ = this.update(cx, |this, cx| {
                    this.ms_login = Some(MsLogin::Prompt(prompt));
                    cx.notify();
                });
            }
            let result = match handle {
                Some(handle) => match handle.await {
                    Ok(result) => result,
                    Err(error) => Err(ApiError::internal(format!(
                        "microsoft login task stopped: {error}"
                    ))),
                },
                None => Err(ApiError::internal("the launcher client is not running")),
            };
            let client = client.clone();
            let result = match result {
                Ok(account) => match client.set_active_account(Some(account.id)).await {
                    Ok(()) => Ok(account),
                    Err(error) => Err(error),
                },
                Err(error) => Err(error),
            };
            let _ = this.update(cx, |this, cx| {
                this.ms_login = None;
                match result {
                    Ok(account) => this.notify_toast(
                        format!("Signed in as {}", account.username),
                        ToastTone::Success,
                        cx,
                    ),
                    Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
                }
                this.refresh(
                    Refresh {
                        accounts: true,
                        ..Refresh::default()
                    },
                    cx,
                );
                cx.notify();
            });
        })
        .detach();
    }

    pub fn save_client_id(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let _ = window;
        let typed = self.client_id_draft.trim().to_owned();
        let candidate = if typed.is_empty() {
            self.client.config().client_id.clone().unwrap_or_default()
        } else {
            typed
        };
        if candidate.trim().is_empty() {
            self.notify_toast("Paste a Microsoft client id first", ToastTone::Warn, cx);
            return;
        }
        match self.client.save_client_id(&candidate) {
            Ok(()) => {
                self.state.client_id_pending_restart = true;
                self.client_id_draft.clear();
                self.focus = Focus::None;
                self.notify_toast(
                    "Client id saved — restart Clyro so the account manager picks it up",
                    ToastTone::Success,
                    cx,
                );
            }
            Err(error) => self.notify_toast(error_text(&error), tone_for(&error), cx),
        }
        cx.notify();
    }

    // ---- settings ---------------------------------------------------------

    pub fn set_memory(&mut self, memory_mb: u32, cx: &mut Context<Self>) {
        self.settings.memory_mb = memory_mb.clamp(1024, 16384);
        cx.notify();
    }

    pub fn toggle_compact_cards(&mut self, cx: &mut Context<Self>) {
        self.settings.compact_cards = !self.settings.compact_cards;
        cx.notify();
    }

    pub fn adjust_java(&mut self, delta: i32, cx: &mut Context<Self>) {
        let next = (i32::from(self.state.default_java) + delta).clamp(1, 255);
        let major = next as u16;
        let client = self.client.clone();
        self.run_command(
            cx,
            async move { client.set_default_java(major).await },
            move |this, result, cx| match result {
                Ok(()) => {
                    this.state.default_java = major;
                    this.notify_toast(
                        format!("Default Java major set to {major}"),
                        ToastTone::Success,
                        cx,
                    );
                }
                Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
            },
        );
    }

    pub fn run_gc_dry_run(&mut self, cx: &mut Context<Self>) {
        let client = self.client.clone();
        self.run_command(
            cx,
            async move { client.gc_plan().await },
            |this, result, cx| match result {
                Ok(plan) => {
                    let summary = app_state::format_bytes(plan.reclaimable_bytes);
                    let count = plan.candidates.len();
                    this.state.gc = Some(crate::app_state::GcSummary {
                        reclaimable_bytes: plan.reclaimable_bytes,
                        candidates: count,
                        considered: plan.considered,
                    });
                    this.state.gc_view.plan = Some(plan);
                    this.notify_toast(
                        format!(
                            "GC dry run: {summary} across {count} object{} (nothing deleted)",
                            plural(count)
                        ),
                        ToastTone::Info,
                        cx,
                    );
                }
                Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
            },
        );
    }

    // ---- versions / loader catalog ---------------------------------------

    /// Re-read the loader releases for one family and game version.
    pub fn load_loader_catalog(
        &mut self,
        loader: Option<Loader>,
        game: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let loader = loader
            .or(self.state.loader_catalog.loader)
            .unwrap_or(Loader::Fabric);
        let explicit_game = game
            .or_else(|| {
                (!self.state.loader_catalog.game.is_empty())
                    .then(|| self.state.loader_catalog.game.clone())
            })
            .or_else(|| {
                self.state
                    .versions
                    .iter()
                    .find(|row| row.channel == VersionChannel::Release)
                    .map(|row| row.name.clone())
            });
        self.state.loader_catalog.loader = Some(loader);
        self.state.loader_catalog.loading = true;
        self.state.loader_catalog.error = None;
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let game = match explicit_game {
                Some(game) => game,
                None => match client.minecraft_versions().await {
                    Ok(list) => match list
                        .iter()
                        .find(|summary| summary.version_type == launcher_api::VersionType::Release)
                    {
                        Some(summary) => summary.id.as_str().to_owned(),
                        None => {
                            let _ = this.update(cx, |this, cx| {
                                this.state.loader_catalog.loading = false;
                                this.state.loader_catalog.error =
                                    Some("The version catalog has no release entry.".to_owned());
                                cx.notify();
                            });
                            return;
                        }
                    },
                    Err(error) => {
                        let text = error_text(&error);
                        let _ = this.update(cx, |this, cx| {
                            this.state.loader_catalog.loading = false;
                            this.state.loader_catalog.error = Some(text);
                            cx.notify();
                        });
                        return;
                    }
                },
            };
            let java = client.java_major_for_version(game.clone()).await;
            let versions = client.loader_versions(loader.to_id(), game.clone()).await;
            let _ = this.update(cx, |this, cx| {
                this.state.loader_catalog.game = game;
                this.state.loader_catalog.java_major = java.ok();
                match versions {
                    Ok(list) => {
                        this.state.loader_catalog.error = None;
                        this.state.loader_catalog.versions = list;
                    }
                    Err(error) => {
                        this.state.loader_catalog.versions.clear();
                        this.state.loader_catalog.error = Some(error_text(&error));
                    }
                }
                this.state.loader_catalog.loading = false;
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Pick a loader family for the catalog.
    pub fn set_loader_family(&mut self, loader: Loader, cx: &mut Context<Self>) {
        self.load_loader_catalog(Some(loader), None, cx);
    }

    /// Pick another game version for the loader catalog.
    pub fn set_loader_game(&mut self, game: String, cx: &mut Context<Self>) {
        self.load_loader_catalog(None, Some(game), cx);
    }

    /// Create an instance pinned to a catalog row and start its install.
    pub fn install_version(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(row) = self
            .state
            .versions
            .iter()
            .chain(self.state.loaders.iter())
            .find(|row| row.id == id)
        else {
            return;
        };
        let Some(prefill) = row.prefill.clone() else {
            return;
        };
        self.install_prefill(prefill, cx);
    }

    /// Prefill the create dialog from one loader release.
    pub fn use_loader_release(&mut self, version: String, cx: &mut Context<Self>) {
        let Some(loader) = self.state.loader_catalog.loader else {
            return;
        };
        let game = self.state.loader_catalog.game.clone();
        if game.is_empty() {
            self.notify_toast("Pick a Minecraft version first", ToastTone::Warn, cx);
            return;
        }
        self.open_modal_with(
            VersionPrefill {
                game_version: game,
                loader,
                loader_version: Some(version),
            },
            cx,
        );
    }

    /// Install one loader release into a fresh instance.
    pub fn install_loader_release(&mut self, version: String, cx: &mut Context<Self>) {
        let Some(loader) = self.state.loader_catalog.loader else {
            return;
        };
        let game = self.state.loader_catalog.game.clone();
        if game.is_empty() {
            self.notify_toast("Pick a Minecraft version first", ToastTone::Warn, cx);
            return;
        }
        self.install_prefill(
            VersionPrefill {
                game_version: game,
                loader,
                loader_version: Some(version),
            },
            cx,
        );
    }

    fn install_prefill(&mut self, prefill: VersionPrefill, cx: &mut Context<Self>) {
        let label = match (&prefill.loader_version, prefill.loader) {
            (Some(version), loader) if loader != Loader::Vanilla => {
                format!(
                    "{} {} for {}",
                    loader.label(),
                    version,
                    prefill.game_version
                )
            }
            _ => format!("Minecraft {}", prefill.game_version),
        };
        let id = self.unique_instance_id(&label);
        let instance_id = match InstanceId::parse(&id) {
            Ok(value) => value,
            Err(error) => {
                self.notify_toast(error.to_string(), ToastTone::Error, cx);
                return;
            }
        };
        let channel = app_state::channel_for(&prefill.game_version, &self.state.versions);
        let loader_version = prefill.loader_version.clone().unwrap_or_default();
        let create =
            CreateInstanceRequest::new(id.clone(), label.clone(), prefill.game_version.clone())
                .with_loader(prefill.loader.to_spec(prefill.loader_version.clone()))
                .with_memory(app_state::memory_spec(self.settings.memory_mb));
        let install = InstallRequest {
            instance_id,
            game: GameRef {
                version: prefill.game_version.clone(),
                channel,
            },
            loader: (prefill.loader != Loader::Vanilla).then(|| LoaderRequest {
                id: prefill.loader.to_id(),
                version: loader_version,
            }),
            side: InstallSide::Client,
            options: InstallOptions::default(),
            java: RuntimePreference::Auto,
        };
        let client = self.client.clone();
        self.busy = Some(Busy {
            id: id.clone(),
            kind: BusyKind::Install,
        });
        self.run_command(
            cx,
            async move {
                client.create_instance(create).await?;
                client.install(install).await
            },
            move |this, result, cx| match result {
                Ok(installation) => {
                    this.notify_toast(
                        format!("{label} — installation {installation} queued"),
                        ToastTone::Success,
                        cx,
                    );
                    this.selected = Some(id.clone());
                    this.refresh(
                        Refresh {
                            instances: true,
                            downloads: true,
                            manifests: true,
                            ..Refresh::default()
                        },
                        cx,
                    );
                }
                Err(error) => {
                    this.notify_toast(error_text(&error), tone_for(&error), cx);
                    this.refresh(
                        Refresh {
                            instances: true,
                            manifests: true,
                            ..Refresh::default()
                        },
                        cx,
                    );
                }
            },
        );
    }

    /// Ask before deleting every instance that pins a catalog row.
    pub fn request_remove_version(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(row) = self
            .state
            .versions
            .iter()
            .chain(self.state.loaders.iter())
            .find(|row| row.id == id)
        else {
            return;
        };
        let (version, instances) = match &row.prefill {
            Some(prefill) if prefill.loader != Loader::Vanilla => (
                format!("{} {}", prefill.loader.label(), prefill.game_version),
                self.state
                    .instances_using_loader(prefill.loader, prefill.loader_version.as_deref())
                    .into_iter()
                    .map(|instance| (instance.id.clone(), instance.name.clone()))
                    .collect::<Vec<_>>(),
            ),
            Some(prefill) => (
                format!("Minecraft {}", prefill.game_version),
                self.state
                    .instances_using_game(&prefill.game_version)
                    .into_iter()
                    .map(|instance| (instance.id.clone(), instance.name.clone()))
                    .collect::<Vec<_>>(),
            ),
            None => return,
        };
        if instances.is_empty() {
            self.notify_toast(
                format!("No instance uses {version}; nothing to remove"),
                ToastTone::Info,
                cx,
            );
            return;
        }
        self.confirm_action = Some(ConfirmAction::RemoveVersion { version, instances });
        cx.notify();
    }

    // ---- Java -------------------------------------------------------------

    pub fn discover_java(&mut self, cx: &mut Context<Self>) {
        let client = self.client.clone();
        self.run_command(
            cx,
            async move { client.discover_java().await },
            |this, result, cx| match result {
                Ok(list) => {
                    let count = list.len();
                    this.state.runtimes = list;
                    this.notify_toast(
                        format!("Discovery finished: {count} runtime{}", plural(count)),
                        ToastTone::Success,
                        cx,
                    );
                }
                Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
            },
        );
    }

    pub fn open_java_install(&mut self, cx: &mut Context<Self>) {
        self.open_java_install_for(self.state.default_java.max(8), cx);
    }

    pub fn open_java_install_for(&mut self, major: u16, cx: &mut Context<Self>) {
        self.aux_form = AuxForm {
            java_major: major.max(8),
            java_vendor: JavaVendor::Managed,
            ..AuxForm::default()
        };
        self.aux_dialog = Some(AuxDialog::JavaInstall);
        self.focus = Focus::None;
        cx.notify();
    }

    pub fn request_remove_java(
        &mut self,
        id: String,
        label: String,
        path: String,
        cx: &mut Context<Self>,
    ) {
        self.confirm_action = Some(ConfirmAction::RemoveJava { id, label, path });
        cx.notify();
    }

    pub fn verify_java(&mut self, id: String, cx: &mut Context<Self>) {
        let client = self.client.clone();
        self.run_command(
            cx,
            async move { client.verify_java(id).await },
            |this, result, cx| match result {
                Ok(check) => this.notify_toast(
                    check.detail,
                    if check.healthy {
                        ToastTone::Success
                    } else {
                        ToastTone::Warn
                    },
                    cx,
                ),
                Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
            },
        );
    }

    pub fn set_default_java_major(&mut self, major: u16, cx: &mut Context<Self>) {
        let client = self.client.clone();
        self.run_command(
            cx,
            async move { client.set_default_java(major).await },
            move |this, result, cx| match result {
                Ok(()) => {
                    this.state.default_java = major;
                    this.notify_toast(
                        format!("Default Java major set to {major}"),
                        ToastTone::Success,
                        cx,
                    );
                }
                Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
            },
        );
    }

    // ---- storage roots, relocation, GC ----------------------------------

    pub fn open_add_root(&mut self, cx: &mut Context<Self>) {
        self.aux_form = AuxForm::default();
        self.aux_dialog = Some(AuxDialog::AddRoot);
        self.focus = Focus::None;
        cx.notify();
    }

    pub fn toggle_root(&mut self, id: String, enabled: bool, cx: &mut Context<Self>) {
        let client = self.client.clone();
        let request = UpdateStorageRootRequest {
            id: id.clone(),
            enabled: Some(enabled),
            priority: None,
        };
        self.run_command(
            cx,
            async move { client.update_storage_root(request).await },
            move |this, result, cx| match result {
                Ok(_) => {
                    this.notify_toast(
                        format!(
                            "Storage root {}",
                            if enabled { "enabled" } else { "disabled" }
                        ),
                        ToastTone::Success,
                        cx,
                    );
                    this.refresh(
                        Refresh {
                            storage: true,
                            ..Refresh::default()
                        },
                        cx,
                    );
                }
                Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
            },
        );
    }

    pub fn request_remove_root(
        &mut self,
        id: String,
        name: String,
        path: String,
        cx: &mut Context<Self>,
    ) {
        self.confirm_action = Some(ConfirmAction::RemoveRoot { id, name, path });
        cx.notify();
    }

    pub fn set_relocate_source(&mut self, id: String, cx: &mut Context<Self>) {
        self.aux_form.relocate_source = Some(id.clone());
        self.aux_form.relocate_target_id = format!("{id}-moved");
        self.relocate_plan = None;
        cx.notify();
    }

    pub fn relocate_estimate(&mut self, cx: &mut Context<Self>) {
        let Some(source) = self.aux_form.relocate_source.clone() else {
            self.aux_form.error = Some("Pick a source root first.".to_owned());
            cx.notify();
            return;
        };
        let target_id = self.aux_form.relocate_target_id.trim().to_owned();
        let path = self.aux_form.relocate_path.trim().to_owned();
        if target_id.is_empty() {
            self.aux_form.error = Some("The new root id cannot be empty.".to_owned());
            cx.notify();
            return;
        }
        if target_id == source {
            self.aux_form.error =
                Some("The target root id must differ from the source.".to_owned());
            cx.notify();
            return;
        }
        if path.is_empty() {
            self.aux_form.error = Some("Enter the new absolute path.".to_owned());
            cx.notify();
            return;
        }
        if !PathBuf::from(&path).is_absolute() {
            self.aux_form.error = Some("The new path must be absolute.".to_owned());
            cx.notify();
            return;
        }
        self.aux_form.error = None;
        self.aux_form.busy = true;
        let client = self.client.clone();
        self.run_command(
            cx,
            async move {
                client
                    .relocate_plan(RelocateRequest {
                        source_root_id: source,
                        target_root_id: target_id,
                        target_path: PathBuf::from(path),
                    })
                    .await
            },
            |this, result, cx| {
                this.aux_form.busy = false;
                match result {
                    Ok(plan) => {
                        this.aux_form.error = None;
                        this.relocate_plan = Some(plan);
                    }
                    Err(error) => this.aux_form.error = Some(error_text(&error)),
                }
                cx.notify();
            },
        );
    }

    pub fn request_relocate_apply(&mut self, cx: &mut Context<Self>) {
        let Some(plan) = &self.relocate_plan else {
            self.notify_toast("Estimate the move first", ToastTone::Warn, cx);
            return;
        };
        if !plan.is_ready() {
            self.notify_toast(
                "The plan has blockers; fix them before applying",
                ToastTone::Warn,
                cx,
            );
            return;
        }
        self.confirm_action = Some(ConfirmAction::RelocateApply);
        if !self.confirm_maintenance {
            self.confirm_action_now(cx);
        } else {
            cx.notify();
        }
    }

    pub fn gc_plan_full(&mut self, cx: &mut Context<Self>) {
        self.state.gc_view.busy = true;
        let client = self.client.clone();
        self.run_command(
            cx,
            async move { client.gc_plan().await },
            |this, result, cx| {
                this.state.gc_view.busy = false;
                match result {
                    Ok(plan) => {
                        this.state.gc = Some(app_state::GcSummary {
                            reclaimable_bytes: plan.reclaimable_bytes,
                            candidates: plan.candidates.len(),
                            considered: plan.considered,
                        });
                        this.state.gc_view.error = None;
                        this.state.gc_view.plan = Some(plan);
                    }
                    Err(error) => this.state.gc_view.error = Some(error_text(&error)),
                }
                cx.notify();
            },
        );
    }

    pub fn request_gc_apply(&mut self, cx: &mut Context<Self>) {
        let Some(plan) = &self.state.gc_view.plan else {
            self.notify_toast("Run the dry run first", ToastTone::Warn, cx);
            return;
        };
        if plan.candidates.is_empty() {
            self.notify_toast("Nothing is eligible for collection", ToastTone::Info, cx);
            return;
        }
        self.confirm_action = Some(ConfirmAction::GcApply {
            candidates: plan.candidates.len(),
            bytes: plan.reclaimable_bytes,
        });
        cx.notify();
    }

    // ---- downloads --------------------------------------------------------

    pub fn open_add_download(&mut self, cx: &mut Context<Self>) {
        self.aux_form = AuxForm::default();
        self.aux_dialog = Some(AuxDialog::AddDownload);
        self.focus = Focus::Aux(AuxField::DownloadUrl);
        cx.notify();
    }

    pub fn set_download_priority(
        &mut self,
        priority: DownloadPriorityView,
        cx: &mut Context<Self>,
    ) {
        self.aux_form.priority = priority;
        cx.notify();
    }

    pub fn adjust_limit_global(&mut self, delta: i32, cx: &mut Context<Self>) {
        let next = (self.limits_global as i32 + delta).clamp(1, 64) as usize;
        self.limits_global = next;
        if self.limits_per_host > next {
            self.limits_per_host = next;
        }
        self.download_error = None;
        cx.notify();
    }

    pub fn adjust_limit_per_host(&mut self, delta: i32, cx: &mut Context<Self>) {
        let next = (self.limits_per_host as i32 + delta).clamp(1, 64) as usize;
        self.limits_per_host = next.min(self.limits_global);
        self.download_error = None;
        cx.notify();
    }

    /// Step the per-host request rate. `None` means no request-rate gate.
    pub fn adjust_limit_rps(&mut self, delta: i32, cx: &mut Context<Self>) {
        self.limits_rps = match (self.limits_rps, delta) {
            (None, d) if d > 0 => Some(1),
            (None, _) => None,
            (Some(rate), d) if d < 0 && rate == 1 => None,
            (Some(rate), d) => Some((rate as i32 + d).clamp(1, 100) as u32),
        };
        self.download_error = None;
        cx.notify();
    }

    pub fn save_download_limits(&mut self, cx: &mut Context<Self>) {
        if self.limits_per_host > self.limits_global {
            self.download_error =
                Some("Per-host concurrency cannot exceed the global limit.".to_owned());
            cx.notify();
            return;
        }
        let mut draft = self.network.clone();
        draft.global = self.limits_global;
        draft.per_host = self.limits_per_host;
        draft.requests_per_second = self.limits_rps;
        self.submit_network(draft, NetworkEditor::Downloads, cx);
    }

    /// Send one network draft through the facade and report live vs restart.
    fn submit_network(
        &mut self,
        draft: NetworkDraft,
        editor: NetworkEditor,
        cx: &mut Context<Self>,
    ) {
        let network = draft.to_network_config();
        let client = self.client.clone();
        let saved = draft.clone();
        self.run_command(
            cx,
            async move { client.update_network_settings(network).await },
            move |this, result, cx| match result {
                Ok(update) => {
                    match editor {
                        NetworkEditor::Downloads => this.download_error = None,
                        NetworkEditor::Settings => this.network_error = None,
                    }
                    this.network = saved;
                    this.network_pending_restart = !update.restart_required.is_empty();
                    if let Some(limits) = this.client.download_limits() {
                        this.state.limits = Some(limits);
                        this.limits_global = limits.global;
                        this.limits_per_host = limits.per_host;
                        this.limits_rps = limits.requests_per_second;
                    }
                    this.notify_toast(network_update_text(&update), ToastTone::Success, cx);
                }
                Err(error) => {
                    let text = error_text(&error);
                    match editor {
                        NetworkEditor::Downloads => this.download_error = Some(text),
                        NetworkEditor::Settings => this.network_error = Some(text),
                    }
                }
            },
        );
        cx.notify();
    }

    // ---- backups / integrity ---------------------------------------------

    pub fn set_backup_instance(&mut self, id: String, cx: &mut Context<Self>) {
        self.backup_instance = Some(id);
        self.state.integrity = IntegrityView::default();
        cx.notify();
    }

    pub fn set_backup_scope(&mut self, scope: BackupScope, cx: &mut Context<Self>) {
        self.backup_scope = scope;
        cx.notify();
    }

    pub fn create_backup(&mut self, cx: &mut Context<Self>) {
        let Some(instance) = self.backup_instance.clone() else {
            self.notify_toast("Pick an instance first", ToastTone::Warn, cx);
            return;
        };
        let scope = self.backup_scope.clone();
        let client = self.client.clone();
        self.state.backups.busy = true;
        let token = LauncherClient::cancel_token();
        self.backup_cancel = Some(token.clone());
        self.run_command(
            cx,
            async move {
                client
                    .backup_create_cancellable(
                        CreateBackupRequest {
                            instance_id: instance,
                            scope,
                            overwrite: false,
                        },
                        token,
                    )
                    .await
            },
            |this, result, cx| {
                this.state.backups.busy = false;
                this.backup_cancel = None;
                match result {
                    Ok(backup) => {
                        this.notify_toast(
                            format!("Backup {} written", backup.id),
                            ToastTone::Success,
                            cx,
                        );
                        this.refresh(
                            Refresh {
                                backups: true,
                                ..Refresh::default()
                            },
                            cx,
                        );
                    }
                    Err(error) if error.code == ApiErrorCode::Cancelled => {
                        this.notify_toast(
                            "Backup cancelled; no archive was kept",
                            ToastTone::Info,
                            cx,
                        );
                        this.refresh(
                            Refresh {
                                backups: true,
                                ..Refresh::default()
                            },
                            cx,
                        );
                    }
                    Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
                }
                cx.notify();
            },
        );
    }

    pub fn cancel_gc(&mut self, cx: &mut Context<Self>) {
        if let Some(token) = &self.gc_cancel {
            token.cancel();
            self.notify_toast("Cancelling garbage collection", ToastTone::Info, cx);
        }
    }

    pub fn cancel_relocation(&mut self, cx: &mut Context<Self>) {
        if let Some(token) = &self.relocate_cancel {
            token.cancel();
            self.notify_toast("Cancelling relocation", ToastTone::Info, cx);
        }
    }

    pub fn cancel_backup(&mut self, cx: &mut Context<Self>) {
        if let Some(token) = &self.backup_cancel {
            token.cancel();
            self.notify_toast("Cancelling the backup", ToastTone::Info, cx);
        }
    }

    pub fn refresh_backups(&mut self, cx: &mut Context<Self>) {
        self.state.backups.loading = true;
        self.refresh(
            Refresh {
                backups: true,
                ..Refresh::default()
            },
            cx,
        );
    }

    pub fn verify_backup(&mut self, id: String, cx: &mut Context<Self>) {
        let client = self.client.clone();
        self.run_command(
            cx,
            async move { client.backup_verify(id).await },
            |this, result, cx| match result {
                Ok(check) => {
                    let valid = check.is_valid();
                    let detail = format!(
                        "{} files · {} · {} problem(s)",
                        check.files_checked,
                        app_state::format_bytes(check.bytes_checked),
                        check.problems.len()
                    );
                    let id = check.manifest.archive_id.clone();
                    this.state.backups.verify = Some((id, valid, detail.clone()));
                    this.notify_toast(
                        if valid {
                            format!("Archive verified: {detail}")
                        } else {
                            format!("Archive has problems: {detail}")
                        },
                        if valid {
                            ToastTone::Success
                        } else {
                            ToastTone::Warn
                        },
                        cx,
                    );
                }
                Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
            },
        );
    }

    pub fn request_restore_backup(&mut self, id: String, kind: String, cx: &mut Context<Self>) {
        self.restore_name = format!("Restored {kind}");
        self.confirm_action = Some(ConfirmAction::RestoreBackup { id, kind });
        cx.notify();
    }

    pub fn request_delete_backup(&mut self, id: String, kind: String, cx: &mut Context<Self>) {
        self.confirm_action = Some(ConfirmAction::DeleteBackup { id, kind });
        cx.notify();
    }

    pub fn adjust_backup_keep(&mut self, delta: i64, cx: &mut Context<Self>) {
        self.backup_keep = (self.backup_keep as i64 + delta).clamp(1, 100) as usize;
        cx.notify();
    }

    pub fn apply_retention(&mut self, cx: &mut Context<Self>) {
        let keep = self.backup_keep.max(1);
        let instance = self.backup_instance.clone();
        let client = self.client.clone();
        self.run_command(
            cx,
            async move {
                client
                    .backup_retention(BackupRetentionRequest {
                        instance_id: instance,
                        keep_latest: keep,
                        max_age_seconds: None,
                        protected: Vec::new(),
                    })
                    .await
            },
            |this, result, cx| match result {
                Ok(report) => {
                    let summary = format!(
                        "kept {} · removed {} · {} failure(s)",
                        report.kept.len(),
                        report.removed.len(),
                        report.failures.len()
                    );
                    this.state.backups.retention = Some(summary.clone());
                    this.notify_toast(summary, ToastTone::Success, cx);
                    this.refresh(
                        Refresh {
                            backups: true,
                            ..Refresh::default()
                        },
                        cx,
                    );
                }
                Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
            },
        );
    }

    pub fn open_export_instance(&mut self, cx: &mut Context<Self>) {
        if self.backup_instance.is_none() {
            self.notify_toast("Pick an instance first", ToastTone::Warn, cx);
            return;
        }
        self.aux_form = AuxForm::default();
        self.aux_dialog = Some(AuxDialog::ExportInstance);
        self.focus = Focus::Aux(AuxField::ExportDestination);
        cx.notify();
    }

    pub fn open_import_instance(&mut self, cx: &mut Context<Self>) {
        self.aux_form = AuxForm::default();
        self.aux_dialog = Some(AuxDialog::ImportInstance);
        self.focus = Focus::Aux(AuxField::ImportSource);
        cx.notify();
    }

    pub fn scan_integrity(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self
            .backup_instance
            .clone()
            .or_else(|| self.selected.clone())
        else {
            self.notify_toast("Pick an instance first", ToastTone::Warn, cx);
            return;
        };
        let name = self
            .instance(&id)
            .map(|instance| instance.name.clone())
            .unwrap_or_else(|| id.clone());
        self.state.integrity.instance = Some(id.clone());
        self.state.integrity.scanning = true;
        self.state.integrity.error = None;
        let client = self.client.clone();
        self.run_command(
            cx,
            async move { client.integrity_scan(id).await },
            move |this, result, cx| {
                this.state.integrity.scanning = false;
                match result {
                    Ok(report) => {
                        let errors = report.has_errors();
                        let findings = report.findings.len();
                        this.state.integrity.report = Some(report);
                        this.state.integrity.error = None;
                        this.notify_toast(
                            if errors {
                                format!("{name}: {findings} finding(s) need repair")
                            } else {
                                format!("{name}: integrity scan is clean")
                            },
                            if errors {
                                ToastTone::Warn
                            } else {
                                ToastTone::Success
                            },
                            cx,
                        );
                    }
                    Err(error) => this.state.integrity.error = Some(error_text(&error)),
                }
                cx.notify();
            },
        );
    }

    pub fn request_repair(&mut self, cx: &mut Context<Self>) {
        let Some(report) = &self.state.integrity.report else {
            self.notify_toast("Run the scan first", ToastTone::Warn, cx);
            return;
        };
        let id = report.instance.to_string();
        let name = self
            .instance(&id)
            .map(|instance| instance.name.clone())
            .unwrap_or_else(|| id.clone());
        self.confirm_action = Some(ConfirmAction::Repair { id, name });
        if !self.confirm_maintenance {
            self.confirm_action_now(cx);
        } else {
            cx.notify();
        }
    }

    // ---- diagnostics ------------------------------------------------------

    pub fn load_logs(&mut self, cx: &mut Context<Self>) {
        let source = self.state.diagnostics.source.clone();
        self.state.diagnostics.loading = true;
        let client = self.client.clone();
        self.run_command(
            cx,
            async move { client.logs_tail(source, 500).await },
            |this, result, cx| {
                this.state.diagnostics.loading = false;
                match result {
                    Ok(lines) => {
                        this.state.diagnostics.error = None;
                        this.state.diagnostics.lines = lines;
                    }
                    Err(error) => this.state.diagnostics.error = Some(error_text(&error)),
                }
                cx.notify();
            },
        );
    }

    pub fn set_log_source(&mut self, source: Option<String>, cx: &mut Context<Self>) {
        self.state.diagnostics.source = source;
        self.load_logs(cx);
    }

    pub fn set_log_level(&mut self, level: LogLevelFilter, cx: &mut Context<Self>) {
        self.state.diagnostics.level = level;
        cx.notify();
    }

    pub fn refresh_metrics(&mut self, cx: &mut Context<Self>) {
        self.state.diagnostics.metrics = self.client.metrics_snapshot();
        cx.notify();
    }

    pub fn open_bundle(&mut self, cx: &mut Context<Self>) {
        self.aux_form = AuxForm::default();
        self.aux_dialog = Some(AuxDialog::Bundle);
        self.focus = Focus::Aux(AuxField::BundleDestination);
        cx.notify();
    }

    // ---- maintenance dialogs ---------------------------------------------

    pub fn close_aux(&mut self, cx: &mut Context<Self>) {
        self.aux_dialog = None;
        self.aux_form.busy = false;
        self.focus = Focus::None;
        cx.notify();
    }

    pub fn submit_aux(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = self.aux_dialog else {
            return;
        };
        match dialog {
            AuxDialog::JavaInstall => {
                let major = self.aux_form.java_major;
                let vendor = self.aux_form.java_vendor;
                let label = match vendor {
                    JavaVendor::Managed => "Mojang managed",
                    JavaVendor::Adoptium => "Adoptium Temurin",
                };
                self.state.java_install = Some(app_state::JavaInstallJob {
                    major,
                    vendor: label.to_owned(),
                    phase: "starting".to_owned(),
                    progress: 0.0,
                    running: true,
                    error: None,
                });
                self.aux_dialog = None;
                let client = self.client.clone();
                self.run_command(
                    cx,
                    async move {
                        client
                            .install_java(JavaInstallRequest {
                                major,
                                vendor,
                                component: None,
                            })
                            .await
                    },
                    |this, result, cx| match result {
                        Ok(runtime) => {
                            if let Some(job) = &mut this.state.java_install {
                                job.running = false;
                                job.progress = 1.0;
                                job.phase = "installed".to_owned();
                                job.error = None;
                            }
                            this.notify_toast(
                                format!(
                                    "Java {} installed at {}",
                                    runtime.major,
                                    runtime.home.display()
                                ),
                                ToastTone::Success,
                                cx,
                            );
                            this.refresh(
                                Refresh {
                                    runtimes: true,
                                    ..Refresh::default()
                                },
                                cx,
                            );
                        }
                        Err(error) => {
                            if let Some(job) = &mut this.state.java_install {
                                job.running = false;
                                job.error = Some(error_text(&error));
                            }
                            this.notify_toast(error_text(&error), tone_for(&error), cx);
                        }
                    },
                );
            }
            AuxDialog::AddDownload => self.submit_add_download(cx),
            AuxDialog::AddRoot => self.submit_add_root(cx),
            AuxDialog::AddContentFile => self.submit_add_content(cx),
            AuxDialog::AddContentUrl => self.submit_add_content_url(cx),
            AuxDialog::ExportInstance => self.submit_export_instance(cx),
            AuxDialog::ImportInstance => self.submit_import_instance(cx),
            AuxDialog::Bundle => self.submit_bundle(cx),
        }
    }

    fn submit_add_download(&mut self, cx: &mut Context<Self>) {
        let form = self.aux_form.clone();
        let url = form.url.trim().to_owned();
        let target = form.target.trim().to_owned();
        if url.is_empty() {
            self.aux_form.error = Some("Enter an http(s) URL.".to_owned());
            cx.notify();
            return;
        }
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            self.aux_form.error = Some("Only http(s) URLs are accepted.".to_owned());
            cx.notify();
            return;
        }
        if target.is_empty() {
            self.aux_form.error = Some("Enter the destination path.".to_owned());
            cx.notify();
            return;
        }
        let size = if form.size.trim().is_empty() {
            None
        } else {
            match form.size.trim().parse::<u64>() {
                Ok(value) if value > 0 => Some(value),
                _ => {
                    self.aux_form.error =
                        Some("Expected size must be a positive number of bytes.".to_owned());
                    cx.notify();
                    return;
                }
            }
        };
        let sha1 = form.sha1.trim().to_owned();
        if !sha1.is_empty() && (sha1.len() != 40 || !sha1.chars().all(|c| c.is_ascii_hexdigit())) {
            self.aux_form.error = Some("SHA-1 must be 40 hex characters.".to_owned());
            cx.notify();
            return;
        }
        let sha256 = form.sha256.trim().to_owned();
        if !sha256.is_empty()
            && (sha256.len() != 64 || !sha256.chars().all(|c| c.is_ascii_hexdigit()))
        {
            self.aux_form.error = Some("SHA-256 must be 64 hex characters.".to_owned());
            cx.notify();
            return;
        }
        let request = DownloadRequest {
            url,
            destination: PathBuf::from(target),
            expected_size: size,
            expected_sha1: (!sha1.is_empty()).then_some(sha1),
            expected_sha256: (!sha256.is_empty()).then_some(sha256),
            priority: form.priority,
        };
        self.aux_form.busy = true;
        self.aux_form.error = None;
        let client = self.client.clone();
        self.run_command(
            cx,
            async move { client.enqueue_download(request).await },
            |this, result, cx| {
                this.aux_form.busy = false;
                match result {
                    Ok(id) => {
                        this.aux_dialog = None;
                        this.notify_toast(format!("Queued transfer {id}"), ToastTone::Success, cx);
                        this.refresh(
                            Refresh {
                                downloads: true,
                                ..Refresh::default()
                            },
                            cx,
                        );
                    }
                    Err(error) => this.aux_form.error = Some(error_text(&error)),
                }
                cx.notify();
            },
        );
    }

    fn submit_add_root(&mut self, cx: &mut Context<Self>) {
        let form = self.aux_form.clone();
        let name = form.root_name.trim().to_owned();
        let path = form.root_path.trim().to_owned();
        if name.is_empty() {
            self.aux_form.error = Some("Give the root a name.".to_owned());
            cx.notify();
            return;
        }
        if path.is_empty() || !PathBuf::from(&path).is_absolute() {
            self.aux_form.error = Some("The root path must be absolute.".to_owned());
            cx.notify();
            return;
        }
        let id = self.unique_root_id(&name, form.root_category);
        let request = AddStorageRootRequest {
            id,
            name,
            path: PathBuf::from(path),
            category: form.root_category,
            priority: form.root_priority,
        };
        self.aux_form.busy = true;
        self.aux_form.error = None;
        let client = self.client.clone();
        self.run_command(
            cx,
            async move { client.add_storage_root(request).await },
            |this, result, cx| {
                this.aux_form.busy = false;
                match result {
                    Ok(root) => {
                        this.aux_dialog = None;
                        this.notify_toast(
                            format!("Storage root {} added", root.name),
                            ToastTone::Success,
                            cx,
                        );
                        this.refresh(
                            Refresh {
                                storage: true,
                                ..Refresh::default()
                            },
                            cx,
                        );
                    }
                    Err(error) => this.aux_form.error = Some(error_text(&error)),
                }
                cx.notify();
            },
        );
    }

    fn submit_export_instance(&mut self, cx: &mut Context<Self>) {
        let Some(instance) = self.backup_instance.clone() else {
            self.aux_form.error = Some("Pick an instance first.".to_owned());
            cx.notify();
            return;
        };
        let destination = self.aux_form.export_destination.trim().to_owned();
        if destination.is_empty() || !PathBuf::from(&destination).is_absolute() {
            self.aux_form.error = Some("The archive path must be absolute.".to_owned());
            cx.notify();
            return;
        }
        let mode = self.aux_form.export_mode;
        self.aux_form.busy = true;
        self.aux_form.error = None;
        let client = self.client.clone();
        self.run_command(
            cx,
            async move {
                client
                    .export_instance(ExportInstanceRequest {
                        instance_id: instance,
                        destination: PathBuf::from(destination),
                        mode,
                        overwrite: false,
                    })
                    .await
            },
            |this, result, cx| {
                this.aux_form.busy = false;
                match result {
                    Ok(outcome) => {
                        this.aux_dialog = None;
                        this.state.transfer.export = Some(outcome);
                        this.state.transfer.error = None;
                        this.notify_toast("Instance exported", ToastTone::Success, cx);
                    }
                    Err(error) => this.aux_form.error = Some(error_text(&error)),
                }
                cx.notify();
            },
        );
    }

    fn submit_import_instance(&mut self, cx: &mut Context<Self>) {
        let source = self.aux_form.import_source.trim().to_owned();
        if source.is_empty() {
            self.aux_form.error = Some("Enter an archive or directory path.".to_owned());
            cx.notify();
            return;
        }
        self.aux_form.busy = true;
        self.aux_form.error = None;
        let client = self.client.clone();
        self.run_command(
            cx,
            async move {
                client
                    .import_instance(ImportInstanceRequest {
                        source: PathBuf::from(source),
                        name: None,
                        id: None,
                        game_version: None,
                        loader: None,
                        java_major: None,
                    })
                    .await
            },
            |this, result, cx| {
                this.aux_form.busy = false;
                match result {
                    Ok(outcome) => {
                        this.aux_dialog = None;
                        let name = outcome.instance.name.clone();
                        this.state.transfer.import = Some(outcome);
                        this.state.transfer.error = None;
                        this.notify_toast(format!("Imported {name}"), ToastTone::Success, cx);
                        this.refresh(
                            Refresh {
                                instances: true,
                                manifests: true,
                                backups: true,
                                ..Refresh::default()
                            },
                            cx,
                        );
                    }
                    Err(error) => this.aux_form.error = Some(error_text(&error)),
                }
                cx.notify();
            },
        );
    }

    fn submit_bundle(&mut self, cx: &mut Context<Self>) {
        let destination = self.aux_form.bundle_destination.trim().to_owned();
        if destination.is_empty() || !PathBuf::from(&destination).is_absolute() {
            self.aux_form.error = Some("The bundle path must be absolute.".to_owned());
            cx.notify();
            return;
        }
        self.aux_form.busy = true;
        self.aux_form.error = None;
        let client = self.client.clone();
        self.run_command(
            cx,
            async move { client.export_diagnostic_bundle(destination).await },
            |this, result, cx| {
                this.aux_form.busy = false;
                match result {
                    Ok(report) => {
                        this.aux_dialog = None;
                        let text = format!(
                            "{} · {} entries · {}{}",
                            report.path.display(),
                            report.entries.len(),
                            app_state::format_bytes(report.bytes),
                            if report.truncated {
                                " · truncated"
                            } else {
                                ""
                            }
                        );
                        this.state.diagnostics.bundle = Some(text.clone());
                        this.notify_toast(
                            format!("Support bundle written: {text}"),
                            ToastTone::Success,
                            cx,
                        );
                    }
                    Err(error) => this.aux_form.error = Some(error_text(&error)),
                }
                cx.notify();
            },
        );
    }

    // ---- content / worlds -------------------------------------------------

    /// Switch the inspector surface and load its data.
    pub fn set_details_tab(&mut self, tab: DetailsTab, cx: &mut Context<Self>) {
        if self.details_tab == tab {
            return;
        }
        self.details_tab = tab;
        match tab {
            DetailsTab::Content => self.refresh_content(cx),
            DetailsTab::Worlds => self.refresh_worlds(cx),
            DetailsTab::Overview => {}
        }
        cx.notify();
    }

    /// Reload the content list of the selected instance.
    pub fn refresh_content(&mut self, cx: &mut Context<Self>) {
        let Some(instance) = self.selected.clone() else {
            return;
        };
        let client = self.client.clone();
        self.state.content.loading = true;
        cx.spawn(async move |this, cx| {
            let result = client.list_content(instance.clone()).await;
            let _ = this.update(cx, |this, cx| {
                this.state.content.loading = false;
                match result {
                    Ok(items) => this.state.content.apply(&instance, &items),
                    Err(error) => {
                        this.state.content.error = Some(error_text(&error));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Reload worlds and their single-world backups.
    pub fn refresh_worlds(&mut self, cx: &mut Context<Self>) {
        let Some(instance) = self.selected.clone() else {
            return;
        };
        let client = self.client.clone();
        self.state.worlds.loading = true;
        cx.spawn(async move |this, cx| {
            let worlds = client.list_worlds(instance.clone()).await;
            let backups = client.list_world_backups(instance.clone(), None).await;
            let _ = this.update(cx, |this, cx| {
                this.state.worlds.loading = false;
                match (worlds, backups) {
                    (Ok(worlds), Ok(backups)) => {
                        this.state.worlds.apply(&instance, &worlds, &backups);
                    }
                    (Ok(worlds), Err(error)) => {
                        this.state.worlds.apply(&instance, &worlds, &[]);
                        this.state.worlds.error = Some(error_text(&error));
                    }
                    (Err(error), _) => {
                        this.state.worlds.error = Some(error_text(&error));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Open the "add local content" dialog.
    pub fn open_add_content(&mut self, kind: ContentKind, cx: &mut Context<Self>) {
        if self.selected.is_none() {
            self.notify_toast("Pick an instance first", ToastTone::Warn, cx);
            return;
        }
        self.aux_form = AuxForm::default();
        self.aux_form.content_kind = kind;
        self.aux_dialog = Some(AuxDialog::AddContentFile);
        self.focus = Focus::Aux(AuxField::ContentSource);
        cx.notify();
    }

    /// Open the "add content from URL" dialog.
    pub fn open_add_content_url(&mut self, kind: ContentKind, cx: &mut Context<Self>) {
        if self.selected.is_none() {
            self.notify_toast("Pick an instance first", ToastTone::Warn, cx);
            return;
        }
        self.aux_form = AuxForm::default();
        self.aux_form.content_kind = kind;
        self.aux_dialog = Some(AuxDialog::AddContentUrl);
        self.focus = Focus::Aux(AuxField::ContentUrl);
        cx.notify();
    }

    pub fn set_content_kind(&mut self, kind: ContentKind, cx: &mut Context<Self>) {
        self.aux_form.content_kind = kind;
        cx.notify();
    }

    fn submit_add_content(&mut self, cx: &mut Context<Self>) {
        let Some(instance) = self.selected.clone() else {
            return;
        };
        let path = self.aux_form.content_source.trim().to_owned();
        if path.is_empty() {
            self.aux_form.error = Some("Enter a file or folder path.".to_owned());
            cx.notify();
            return;
        }
        let kind = self.aux_form.content_kind;
        self.aux_form.busy = true;
        self.aux_form.error = None;
        let client = self.client.clone();
        self.run_command(
            cx,
            async move {
                client
                    .add_content(AddContentRequest {
                        instance_id: instance,
                        sources: vec![PathBuf::from(path)],
                        kind,
                        replace: false,
                    })
                    .await
            },
            |this, result, cx| {
                this.aux_form.busy = false;
                match result {
                    Ok(outcome) => {
                        this.aux_dialog = None;
                        this.notify_toast(
                            format!("Installed {} content entr(ies)", outcome.installed.len()),
                            ToastTone::Success,
                            cx,
                        );
                        this.refresh_content(cx);
                    }
                    Err(error) => this.aux_form.error = Some(error_text(&error)),
                }
                cx.notify();
            },
        );
    }

    fn submit_add_content_url(&mut self, cx: &mut Context<Self>) {
        let Some(instance) = self.selected.clone() else {
            return;
        };
        let url = self.aux_form.content_url.trim().to_owned();
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            self.aux_form.error = Some("Enter an http(s) URL.".to_owned());
            cx.notify();
            return;
        }
        let sha256 = self.aux_form.sha256.trim().to_owned();
        if !sha256.is_empty()
            && (sha256.len() != 64 || !sha256.chars().all(|c| c.is_ascii_hexdigit()))
        {
            self.aux_form.error = Some("SHA-256 must be 64 hex characters.".to_owned());
            cx.notify();
            return;
        }
        let file_name = self.aux_form.content_file_name.trim().to_owned();
        let kind = self.aux_form.content_kind;
        self.aux_form.busy = true;
        self.aux_form.error = None;
        let client = self.client.clone();
        self.run_command(
            cx,
            async move {
                client
                    .add_content_from_url(AddContentUrlRequest {
                        instance_id: instance,
                        url,
                        kind,
                        file_name: (!file_name.is_empty()).then_some(file_name),
                        expected_sha256: (!sha256.is_empty()).then_some(sha256),
                        replace: false,
                    })
                    .await
            },
            |this, result, cx| {
                this.aux_form.busy = false;
                match result {
                    Ok(outcome) => {
                        this.aux_dialog = None;
                        this.notify_toast(
                            format!(
                                "Installed {} from {}",
                                outcome.item.display_name, outcome.trust.host
                            ),
                            ToastTone::Success,
                            cx,
                        );
                        this.refresh_content(cx);
                    }
                    Err(error) => this.aux_form.error = Some(error_text(&error)),
                }
                cx.notify();
            },
        );
    }

    /// Enable or disable one content entry.
    pub fn toggle_content(&mut self, relative_path: String, cx: &mut Context<Self>) {
        let Some(instance) = self.selected.clone() else {
            return;
        };
        let client = self.client.clone();
        self.run_command(
            cx,
            async move {
                client
                    .toggle_content(instance, relative_path.clone())
                    .await
                    .map(|item| (item, relative_path))
            },
            |this, result, cx| {
                match result {
                    Ok((item, _)) => {
                        this.notify_toast(
                            if item.enabled {
                                format!("Enabled {}", item.display_name)
                            } else {
                                format!("Disabled {}", item.display_name)
                            },
                            ToastTone::Info,
                            cx,
                        );
                        this.refresh_content(cx);
                    }
                    Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
                }
                cx.notify();
            },
        );
    }

    /// Ask for confirmation before deleting one content entry.
    pub fn request_delete_content(
        &mut self,
        relative_path: String,
        name: String,
        directory: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(instance) = self.selected.clone() else {
            return;
        };
        self.confirm_action = Some(ConfirmAction::DeleteContent {
            instance,
            relative_path,
            name,
            directory,
        });
        cx.notify();
    }

    /// Hash-lookup installed jars and merge the answer into the rows.
    pub fn check_content_updates(&mut self, cx: &mut Context<Self>) {
        let Some(instance) = self.selected.clone() else {
            return;
        };
        let client = self.client.clone();
        self.state.content.checking = true;
        cx.spawn(async move |this, cx| {
            let result = client
                .check_content_updates(CheckContentUpdatesRequest {
                    instance_id: instance,
                    curseforge: Vec::new(),
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.state.content.checking = false;
                match result {
                    Ok(updates) => {
                        this.state.content.apply_updates(&updates);
                        let text = this
                            .state
                            .content
                            .last_check
                            .clone()
                            .unwrap_or_else(|| "Checked".to_owned());
                        this.notify_toast(text, ToastTone::Info, cx);
                    }
                    Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Create a single-world archive.
    pub fn backup_world(&mut self, world: String, cx: &mut Context<Self>) {
        let Some(instance) = self.selected.clone() else {
            return;
        };
        let client = self.client.clone();
        self.state.worlds.busy = true;
        self.run_command(
            cx,
            async move { client.backup_world(instance, world).await },
            |this, result, cx| {
                this.state.worlds.busy = false;
                match result {
                    Ok(backup) => {
                        this.notify_toast(
                            format!("World backup {} written", backup.id),
                            ToastTone::Success,
                            cx,
                        );
                        this.refresh_worlds(cx);
                        this.refresh(
                            Refresh {
                                backups: true,
                                ..Refresh::default()
                            },
                            cx,
                        );
                    }
                    Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
                }
                cx.notify();
            },
        );
    }

    /// Load the backups of one world and open the restore chooser.
    pub fn open_world_restore(&mut self, world: String, cx: &mut Context<Self>) {
        let Some(instance) = self.selected.clone() else {
            return;
        };
        let client = self.client.clone();
        self.state.worlds.busy = true;
        let world_for_task = world.clone();
        cx.spawn(async move |this, cx| {
            let result = client
                .list_world_backups(instance, Some(world_for_task.clone()))
                .await;
            let _ = this.update(cx, |this, cx| {
                this.state.worlds.busy = false;
                match result {
                    Ok(backups) => {
                        this.state.worlds.apply_backups(&backups);
                        this.world_restore_for = Some(world_for_task);
                    }
                    Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn close_world_restore(&mut self, cx: &mut Context<Self>) {
        self.world_restore_for = None;
        cx.notify();
    }

    /// Restore one world from a chosen archive.
    pub fn restore_world(&mut self, world: String, backup_id: String, cx: &mut Context<Self>) {
        let Some(instance) = self.selected.clone() else {
            return;
        };
        let client = self.client.clone();
        self.world_restore_for = None;
        self.state.worlds.busy = true;
        self.run_command(
            cx,
            async move { client.restore_world(instance, world, backup_id).await },
            |this, result, cx| {
                this.state.worlds.busy = false;
                match result {
                    Ok(outcome) => {
                        this.notify_toast(
                            format!(
                                "Restored {} file(s) ({})",
                                outcome.files,
                                app_state::format_bytes(outcome.bytes)
                            ),
                            ToastTone::Success,
                            cx,
                        );
                        this.refresh_worlds(cx);
                    }
                    Err(error) => this.notify_toast(error_text(&error), tone_for(&error), cx),
                }
                cx.notify();
            },
        );
    }

    /// Open one world folder in the OS file manager.
    pub fn open_world_folder(&mut self, world: String, cx: &mut Context<Self>) {
        let Some(instance) = self.selected.clone() else {
            return;
        };
        let client = self.client.clone();
        self.run_command(
            cx,
            async move { client.open_world_folder(instance, world).await },
            |this, result, cx| {
                if let Err(error) = result {
                    this.notify_toast(error_text(&error), tone_for(&error), cx);
                }
                cx.notify();
            },
        );
    }

    // ---- confirmations ----------------------------------------------------

    pub fn cancel_confirm_action(&mut self, cx: &mut Context<Self>) {
        self.confirm_action = None;
        cx.notify();
    }

    pub fn confirm_action_now(&mut self, cx: &mut Context<Self>) {
        let Some(action) = self.confirm_action.take() else {
            return;
        };
        let client = self.client.clone();
        match action {
            ConfirmAction::RemoveVersion { version, instances } => {
                let count = instances.len();
                self.run_command(
                    cx,
                    async move {
                        for (id, _) in instances {
                            let confirm = Confirm::new(id.clone());
                            client.delete_instance(id, confirm).await?;
                        }
                        Ok(())
                    },
                    move |this, result, cx| {
                        match result {
                            Ok(()) => this.notify_toast(
                                format!("Removed {count} instance(s) using {version}"),
                                ToastTone::Info,
                                cx,
                            ),
                            Err(error) => {
                                this.notify_toast(error_text(&error), tone_for(&error), cx)
                            }
                        }
                        this.refresh(
                            Refresh {
                                instances: true,
                                manifests: true,
                                versions: true,
                                ..Refresh::default()
                            },
                            cx,
                        );
                    },
                );
            }
            ConfirmAction::RemoveRoot { id, name, .. } => {
                self.run_command(
                    cx,
                    async move { client.remove_storage_root(id).await },
                    move |this, result, cx| {
                        report(this, result, cx, format!("Removed root {name}"));
                        this.refresh(
                            Refresh {
                                storage: true,
                                ..Refresh::default()
                            },
                            cx,
                        );
                    },
                );
            }
            ConfirmAction::GcApply { .. } => {
                let Some(plan) = self.state.gc_view.plan.take() else {
                    return;
                };
                self.state.gc_view.busy = true;
                let token = LauncherClient::cancel_token();
                self.gc_cancel = Some(token.clone());
                self.run_command(
                    cx,
                    async move { client.gc_apply_cancellable(plan, token).await },
                    |this, result, cx| {
                        this.gc_cancel = None;
                        this.state.gc_view.busy = false;
                        match result {
                            Ok(report) => {
                                let text = format!(
                                    "GC removed {} object(s), reclaimed {}",
                                    report.deleted.len(),
                                    app_state::format_bytes(report.reclaimed_bytes)
                                );
                                this.state.gc_view.report = Some(report);
                                this.state.gc_view.plan = None;
                                this.notify_toast(text, ToastTone::Success, cx);
                            }
                            Err(error) if error.code == ApiErrorCode::Cancelled => this
                                .notify_toast(
                                    "Garbage collection cancelled; removed objects stay removed",
                                    ToastTone::Info,
                                    cx,
                                ),
                            Err(error) => {
                                this.notify_toast(error_text(&error), tone_for(&error), cx)
                            }
                        }
                        this.refresh(
                            Refresh {
                                storage: true,
                                ..Refresh::default()
                            },
                            cx,
                        );
                    },
                );
            }
            ConfirmAction::RelocateApply => {
                let Some(plan) = self.relocate_plan.take() else {
                    return;
                };
                self.aux_form.busy = true;
                let token = LauncherClient::cancel_token();
                self.relocate_cancel = Some(token.clone());
                self.run_command(
                    cx,
                    async move { client.relocate_apply_cancellable(plan, token).await },
                    |this, result, cx| {
                        this.aux_form.busy = false;
                        this.relocate_cancel = None;
                        match result {
                            Ok(outcome) => {
                                this.aux_dialog = None;
                                this.relocate_plan = None;
                                this.notify_toast(
                                    format!(
                                        "Moved {} files ({})",
                                        outcome.files,
                                        app_state::format_bytes(outcome.bytes)
                                    ),
                                    ToastTone::Success,
                                    cx,
                                );
                            }
                            Err(error) if error.code == ApiErrorCode::Cancelled => {
                                this.aux_form.error = None;
                                this.notify_toast(
                                    "Relocation cancelled before the copy started",
                                    ToastTone::Info,
                                    cx,
                                );
                            }
                            Err(error) => this.aux_form.error = Some(error_text(&error)),
                        }
                        this.refresh(
                            Refresh {
                                storage: true,
                                ..Refresh::default()
                            },
                            cx,
                        );
                    },
                );
            }
            ConfirmAction::RemoveJava { id, label, .. } => {
                self.run_command(
                    cx,
                    async move { client.remove_java(id).await },
                    move |this, result, cx| {
                        report(this, result, cx, format!("Removed {label}"));
                        this.refresh(
                            Refresh {
                                runtimes: true,
                                manifests: true,
                                ..Refresh::default()
                            },
                            cx,
                        );
                    },
                );
            }
            ConfirmAction::RestoreBackup { id, kind } => {
                let restore_id = self.unique_instance_id(&format!("restored-{id}"));
                let name = if self.restore_name.trim().is_empty() {
                    format!("Restored {kind}")
                } else {
                    self.restore_name.trim().to_owned()
                };
                self.state.backups.busy = true;
                self.run_command(
                    cx,
                    async move {
                        client
                            .restore_backup(RestoreBackupRequest {
                                backup_id: id,
                                target: RestoreTarget::NewInstance {
                                    id: restore_id,
                                    name: Some(name),
                                },
                            })
                            .await
                    },
                    |this, result, cx| {
                        this.state.backups.busy = false;
                        match result {
                            Ok(outcome) => {
                                this.notify_toast(
                                    format!(
                                        "Restored into {} ({} files)",
                                        outcome.destination.display(),
                                        outcome.files
                                    ),
                                    ToastTone::Success,
                                    cx,
                                );
                                this.refresh(
                                    Refresh {
                                        instances: true,
                                        manifests: true,
                                        backups: true,
                                        ..Refresh::default()
                                    },
                                    cx,
                                );
                            }
                            Err(error) => {
                                this.notify_toast(error_text(&error), tone_for(&error), cx)
                            }
                        }
                    },
                );
            }
            ConfirmAction::DeleteBackup { id, .. } => {
                self.run_command(
                    cx,
                    async move { client.delete_backup(id).await },
                    |this, result, cx| {
                        report(this, result, cx, "Deleted the backup".to_owned());
                        this.refresh(
                            Refresh {
                                backups: true,
                                ..Refresh::default()
                            },
                            cx,
                        );
                    },
                );
            }
            ConfirmAction::Repair { id, .. } => {
                self.repair_installation(id, cx);
            }
            ConfirmAction::UpdateInstallation { id, processors, .. } => {
                self.start_update_installation(id, processors, cx);
            }
            ConfirmAction::DeleteContent {
                instance,
                relative_path,
                ..
            } => {
                let confirm = Confirm::new(instance.clone());
                self.run_command(
                    cx,
                    async move {
                        client
                            .delete_content(instance, relative_path, confirm)
                            .await
                    },
                    |this, result, cx| {
                        match result {
                            Ok(()) => {
                                this.notify_toast("Content deleted", ToastTone::Info, cx);
                                this.refresh_content(cx);
                            }
                            Err(error) => {
                                this.notify_toast(error_text(&error), tone_for(&error), cx)
                            }
                        }
                        cx.notify();
                    },
                );
            }
        }
        cx.notify();
    }

    // ---- network settings -------------------------------------------------

    pub fn adjust_network(&mut self, field: NetworkField, delta: i64, cx: &mut Context<Self>) {
        match field {
            NetworkField::Global => {
                self.network.global = (self.network.global as i64 + delta).clamp(1, 64) as usize;
                if self.network.per_host > self.network.global {
                    self.network.per_host = self.network.global;
                }
            }
            NetworkField::PerHost => {
                self.network.per_host = (self.network.per_host as i64 + delta)
                    .clamp(1, self.network.global as i64)
                    as usize;
            }
            NetworkField::Connect => {
                self.network.connect_timeout_ms = (self.network.connect_timeout_ms as i64
                    + delta * 1_000)
                    .clamp(1_000, 600_000) as u64;
            }
            NetworkField::Request => {
                self.network.request_timeout_ms = (self.network.request_timeout_ms as i64
                    + delta * 5_000)
                    .clamp(5_000, 3_600_000)
                    as u64;
            }
            NetworkField::Redirects => {
                self.network.max_redirects =
                    (self.network.max_redirects as i64 + delta).clamp(0, 20) as usize;
            }
        }
        self.network_error = None;
        cx.notify();
    }

    pub fn toggle_offline_setting(&mut self, cx: &mut Context<Self>) {
        self.network.offline = !self.network.offline;
        cx.notify();
    }

    pub fn toggle_confirm_maintenance(&mut self, cx: &mut Context<Self>) {
        self.confirm_maintenance = !self.confirm_maintenance;
        cx.notify();
    }

    pub fn save_network(&mut self, cx: &mut Context<Self>) {
        let mut draft = self.network.clone();
        let proxy = self.proxy_draft.trim().to_owned();
        draft.proxy = (!proxy.is_empty()).then_some(proxy);
        if draft.per_host > draft.global {
            self.network_error =
                Some("Per-host concurrency cannot exceed the global limit.".to_owned());
            cx.notify();
            return;
        }
        self.submit_network(draft, NetworkEditor::Settings, cx);
    }

    // ---- toasts -----------------------------------------------------------

    pub fn show_toast(
        &mut self,
        text: impl Into<String>,
        tone: ToastTone,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.notify_toast(text, tone, cx);
    }

    pub fn notify_toast(
        &mut self,
        text: impl Into<String>,
        tone: ToastTone,
        cx: &mut Context<Self>,
    ) {
        self.toast_seq += 1;
        let seq = self.toast_seq;
        self.toast = Some(Toast {
            text: text.into(),
            tone,
        });
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(4200))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.toast_seq == seq {
                    this.toast = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn open_context_menu(&mut self, id: String, at: Point<Pixels>, cx: &mut Context<Self>) {
        self.selected = Some(id.clone());
        self.details_open = true;
        self.filter_open = false;
        self.menu = Some(ContextMenu { instance: id, at });
        cx.notify();
    }

    // ---- helpers ----------------------------------------------------------

    fn unique_instance_id(&self, name: &str) -> String {
        let mut base: String = name
            .chars()
            .map(|character| character.to_ascii_lowercase())
            .map(|character| {
                if character.is_ascii_alphanumeric() {
                    character
                } else {
                    '-'
                }
            })
            .collect();
        while base.contains("--") {
            base = base.replace("--", "-");
        }
        let base = base.trim_matches('-').to_owned();
        let base = if base.is_empty() {
            "instance".to_owned()
        } else {
            base
        };
        if self.instance(&base).is_none() {
            return base;
        }
        for suffix in 2..10_000 {
            let candidate = format!("{base}-{suffix}");
            if self.instance(&candidate).is_none() {
                return candidate;
            }
        }
        format!("{base}-{}", Uuid::new_v4())
    }

    fn unique_root_id(&self, name: &str, category: StorageCategory) -> String {
        let slug: String = name
            .chars()
            .map(|character| character.to_ascii_lowercase())
            .map(|character| {
                if character.is_ascii_alphanumeric() {
                    character
                } else {
                    '-'
                }
            })
            .collect();
        let mut base = slug.trim_matches('-').to_owned();
        if base.is_empty() {
            base = category.as_str().to_owned();
        }
        let base = format!("custom-{base}");
        if !self.state.storage.iter().any(|root| root.id == base) {
            return base;
        }
        for suffix in 2..10_000 {
            let candidate = format!("{base}-{suffix}");
            if !self.state.storage.iter().any(|root| root.id == candidate) {
                return candidate;
            }
        }
        format!("{base}-{}", Uuid::new_v4())
    }

    // ---- keyboard ---------------------------------------------------------

    fn handle_edit_key(&mut self, event: &Keystroke, window: &mut Window, cx: &mut Context<Self>) {
        match event.key.as_str() {
            "escape" => {
                self.close_edit(cx);
                return;
            }
            "enter" => {
                self.submit_edit(window, cx);
                return;
            }
            "backspace" => {
                if let Some(edit) = &mut self.edit {
                    edit.name.pop();
                    edit.error = None;
                }
                cx.notify();
                return;
            }
            _ => {}
        }
        if let Some(ch) = &event.key_char
            && !event.modifiers.control
            && !event.modifiers.alt
        {
            if let Some(edit) = &mut self.edit {
                edit.name.push_str(ch);
                edit.error = None;
            }
            cx.notify();
        }
    }

    pub fn handle_key(&mut self, event: &Keystroke, window: &mut Window, cx: &mut Context<Self>) {
        let ctrl = event.modifiers.control || event.modifiers.platform;

        if self.edit.is_some() {
            self.handle_edit_key(event, window, cx);
            return;
        }

        if ctrl && event.key.eq_ignore_ascii_case("k") {
            self.focus = Focus::Search;
            self.filter_open = false;
            cx.notify();
            return;
        }
        if ctrl && event.key.eq_ignore_ascii_case("n") {
            if self.modal.is_none() {
                self.open_modal(cx);
            }
            return;
        }

        match event.key.as_str() {
            "escape" => {
                if self.aux_dialog.is_some() {
                    self.close_aux(cx);
                } else if self.confirm_action.is_some() {
                    self.cancel_confirm_action(cx);
                } else if self.pack_overlay.is_some() {
                    self.close_pack_overlay(cx);
                } else if self.modal.is_some() {
                    self.close_modal(cx);
                } else if self.confirm_delete.is_some() {
                    self.cancel_delete(cx);
                } else if self.account_form {
                    self.close_account_form(cx);
                } else if self.menu.is_some() {
                    self.menu = None;
                    cx.notify();
                } else if self.filter_open {
                    self.filter_open = false;
                    cx.notify();
                } else if self.focus != Focus::None {
                    self.focus = Focus::None;
                    cx.notify();
                } else if self.details_open && self.nav == Nav::Instances {
                    self.details_open = false;
                    cx.notify();
                }
                return;
            }
            "enter" => {
                if self.aux_dialog.is_some() {
                    self.submit_aux(cx);
                } else if self.modal.is_some() {
                    self.submit_modal(window, cx);
                } else if let Focus::Pack(field) = self.focus {
                    self.pack_field_enter(field, cx);
                } else if self.focus == Focus::Account {
                    self.submit_account(window, cx);
                } else if self.focus == Focus::ClientId {
                    self.save_client_id(window, cx);
                } else if self.focus == Focus::Proxy {
                    self.save_network(cx);
                } else if matches!(
                    self.focus,
                    Focus::Search | Focus::VersionSearch | Focus::DiagSearch
                ) {
                    self.focus = Focus::None;
                    cx.notify();
                }
                return;
            }
            "tab" if self.modal.is_some() => {
                let field = match self.focus {
                    Focus::Modal(field) => field.next(),
                    _ => Field::Name,
                };
                self.focus = Focus::Modal(field);
                if let Some(modal) = &mut self.modal {
                    modal.field = field;
                }
                cx.notify();
                return;
            }
            "backspace" => {
                match self.focus {
                    Focus::Search => {
                        self.search.pop();
                    }
                    Focus::VersionSearch => {
                        self.version_search.pop();
                    }
                    Focus::DiagSearch => {
                        self.state.diagnostics.query.pop();
                    }
                    Focus::Proxy => {
                        self.proxy_draft.pop();
                        self.network_error = None;
                    }
                    Focus::Account => {
                        self.account_draft.pop();
                    }
                    Focus::ClientId => {
                        self.client_id_draft.pop();
                    }
                    Focus::Modal(field) => {
                        if let Some(modal) = &mut self.modal {
                            modal.text_mut(field).pop();
                            modal.error = None;
                        }
                    }
                    Focus::Pack(field) => self.pack_field_backspace(field),
                    Focus::Aux(field) => {
                        if let Some(value) = self.aux_form.text_mut(field) {
                            value.pop();
                        }
                        self.aux_form.error = None;
                    }
                    Focus::None => return,
                }
                cx.notify();
                return;
            }
            _ => {}
        }

        if let Some(ch) = &event.key_char
            && !ctrl
            && !event.modifiers.alt
        {
            match self.focus {
                Focus::Search => self.search.push_str(ch),
                Focus::VersionSearch => self.version_search.push_str(ch),
                Focus::DiagSearch => self.state.diagnostics.query.push_str(ch),
                Focus::Proxy => {
                    self.proxy_draft.push_str(ch);
                    self.network_error = None;
                }
                Focus::Account => self.account_draft.push_str(ch),
                Focus::ClientId => {
                    self.client_id_draft.push_str(ch);
                    self.focus = Focus::ClientId;
                }
                Focus::Modal(field) => {
                    if let Some(modal) = &mut self.modal {
                        modal.text_mut(field).push_str(ch);
                        modal.error = None;
                    }
                }
                Focus::Pack(field) => self.pack_field_push(field, ch),
                Focus::Aux(field) => {
                    if let Some(value) = self.aux_form.text_mut(field) {
                        value.push_str(ch);
                    }
                    self.aux_form.error = None;
                }
                Focus::None => return,
            }
            cx.notify();
        }
    }
}

fn validate_form(form: &NewInstanceForm) -> Result<(), String> {
    if form.name.trim().is_empty() {
        return Err("Give the instance a name".to_owned());
    }
    if form.game_version.trim().is_empty() {
        return Err("Pick a Minecraft version".to_owned());
    }
    if form.loader != Loader::Vanilla && form.loader_version.trim().is_empty() {
        return Err(format!(
            "{} needs an exact loader version",
            form.loader.label()
        ));
    }
    Ok(())
}

fn report<T>(
    app: &mut LauncherApp,
    result: Result<T, ApiError>,
    cx: &mut Context<LauncherApp>,
    ok: String,
) {
    match result {
        Ok(_) => app.notify_toast(ok, ToastTone::Success, cx),
        Err(error) => app.notify_toast(error_text(&error), tone_for(&error), cx),
    }
}

fn tone_for(error: &ApiError) -> ToastTone {
    match error.code {
        ApiErrorCode::Offline => ToastTone::Warn,
        _ => ToastTone::Error,
    }
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

/// Trimmed text, or `None` when it is empty.
fn non_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}
