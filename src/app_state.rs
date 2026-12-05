//! cached ui state, derived from real `launcher-api` snapshots.
//!
//! the ui never renders raw api DTOs: this module projects them into the small
//! view models the design-pass screens already use, keeps the last error per area,
//! and reduces the typed event stream. there is no seed data here - an empty
//! launcher is an empty list, and every field comes from a real call or event.

#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use launcher_api::{
    AccountInfo, ApiError, ApiErrorCode, BackupInfo, ContentItem, ContentKind, ContentUpdateInfo,
    ContentUpdateStatus, DownloadEventView, DownloadLimits, DownloadProgress,
    DownloadState as ApiDownloadState, GcPlan, GcReport, InstallEvent, InstallationInfo,
    InstanceManifest, InstanceState, InstanceSummary, IntegrityReport, JavaRuntimeInfo,
    LauncherConfig, LauncherEvent, LoaderId, LoaderVersionInfo, MaintenancePhase, MetricsSnapshot,
    PackEventView, PackExportResult, PackForkComparison, PackImportReview, PackInstallResult,
    PackLossEntry, PackProject, PackProjectVersion, PackPublishPreview, PackPublished, PackStage,
    PackTrustReport, PackUpdateReview, PackValidation, ProcessEventView, ProcessRecord,
    RuntimeEventView, SessionInfo, StorageRootInfo, VersionSummary, VersionType, WorldBackupInfo,
    WorldInfo,
};
use launcher_api::{GameChannel, LoaderSpec, MemorySpec};

use crate::client::LauncherClient;

// ---- view models ---------------------------------------------------------

/// Loader family the ui knows how to label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Loader {
    Vanilla,
    Fabric,
    Quilt,
    Forge,
    NeoForge,
}

impl Loader {
    /// Every loader a new instance can pin.
    pub const ALL: [Loader; 5] = [
        Loader::Vanilla,
        Loader::Fabric,
        Loader::Quilt,
        Loader::Forge,
        Loader::NeoForge,
    ];

    /// Display label.
    pub fn label(self) -> &'static str {
        match self {
            Loader::Vanilla => "Vanilla",
            Loader::Fabric => "Fabric",
            Loader::Quilt => "Quilt",
            Loader::Forge => "Forge",
            Loader::NeoForge => "NeoForge",
        }
    }

    /// Stable id used in ids and the api.
    pub fn slug(self) -> &'static str {
        match self {
            Loader::Vanilla => "vanilla",
            Loader::Fabric => "fabric",
            Loader::Quilt => "quilt",
            Loader::Forge => "forge",
            Loader::NeoForge => "neoforge",
        }
    }

    /// Project a facade loader id.
    pub fn from_id(id: &LoaderId) -> Self {
        match id {
            LoaderId::Vanilla => Loader::Vanilla,
            LoaderId::Fabric => Loader::Fabric,
            LoaderId::Quilt => Loader::Quilt,
            LoaderId::Forge => Loader::Forge,
            LoaderId::NeoForge => Loader::NeoForge,
            LoaderId::Custom(_) => Loader::Vanilla,
        }
    }

    /// Facade loader id for a create request.
    pub fn to_id(self) -> LoaderId {
        match self {
            Loader::Vanilla => LoaderId::Vanilla,
            Loader::Fabric => LoaderId::Fabric,
            Loader::Quilt => LoaderId::Quilt,
            Loader::Forge => LoaderId::Forge,
            Loader::NeoForge => LoaderId::NeoForge,
        }
    }

    /// Loader spec with an optional pinned version.
    pub fn to_spec(self, version: Option<String>) -> LoaderSpec {
        match version.filter(|value| !value.trim().is_empty()) {
            Some(version) => LoaderSpec::with_version(self.to_id(), version),
            None => LoaderSpec {
                id: self.to_id(),
                version: None,
            },
        }
    }

    /// Project a loader token from pack metadata (`fabric`, `neoforge`, ...).
    pub fn from_slug(slug: &str) -> Option<Self> {
        match slug.trim().to_ascii_lowercase().as_str() {
            "vanilla" => Some(Loader::Vanilla),
            "fabric" => Some(Loader::Fabric),
            "quilt" => Some(Loader::Quilt),
            "forge" => Some(Loader::Forge),
            "neoforge" => Some(Loader::NeoForge),
            _ => None,
        }
    }
}

/// Lifecycle bucket the instance card paints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstanceHealth {
    /// Installed and launchable.
    Ready,
    /// Install/repair/update in progress.
    Working,
    /// Install started but did not finish.
    Incomplete,
    /// Failed and needs repair or a retry.
    Failed,
    /// Nothing installed yet.
    New,
    /// Another operation or a running game owns it.
    Locked,
}

impl InstanceHealth {
    /// Map a facade lifecycle state.
    pub fn from_state(state: InstanceState) -> Self {
        match state {
            InstanceState::Ready => InstanceHealth::Ready,
            InstanceState::Created => InstanceHealth::New,
            InstanceState::Resolving
            | InstanceState::Downloading
            | InstanceState::Installing
            | InstanceState::Verifying
            | InstanceState::Updating
            | InstanceState::Repairing => InstanceHealth::Working,
            InstanceState::Incomplete => InstanceHealth::Incomplete,
            InstanceState::Failed | InstanceState::Cancelled => InstanceHealth::Failed,
            InstanceState::Locked => InstanceHealth::Locked,
        }
    }

    /// Short label for chips.
    pub fn short(self) -> &'static str {
        match self {
            InstanceHealth::Ready => "ready",
            InstanceHealth::Working => "working",
            InstanceHealth::Incomplete => "incomplete",
            InstanceHealth::Failed => "failed",
            InstanceHealth::New => "not installed",
            InstanceHealth::Locked => "locked",
        }
    }

    /// Longer label for the inspector.
    pub fn label(self) -> String {
        match self {
            InstanceHealth::Ready => "Ready to launch".to_owned(),
            InstanceHealth::Working => "Installation is running".to_owned(),
            InstanceHealth::Incomplete => "Installation did not finish".to_owned(),
            InstanceHealth::Failed => "Last installation failed".to_owned(),
            InstanceHealth::New => "Not installed yet".to_owned(),
            InstanceHealth::Locked => "Locked by another operation".to_owned(),
        }
    }

    /// Whether the card deserves an attention badge.
    pub fn needs_attention(self) -> bool {
        !matches!(self, InstanceHealth::Ready)
    }
}

/// One instance row.
pub struct Instance {
    pub id: String,
    pub name: String,
    pub mc_version: String,
    pub loader: Loader,
    pub loader_version: Option<String>,
    pub health: InstanceHealth,
    pub generation: u64,
    pub last_played: String,
    pub updated: String,
    /// launcher-side process id when the game is running.
    pub process: Option<launcher_api::ProcessId>,
    pub accent: u32,
    pub variant: u8,
}

impl Instance {
    /// "Minecraft 1.21.4" or "1.21.4 · Fabric 0.16.10".
    pub fn loader_line(&self) -> String {
        match &self.loader_version {
            Some(version) if !version.is_empty() => {
                format!("{} · {} {}", self.mc_version, self.loader.label(), version)
            }
            _ => format!("Minecraft {}", self.mc_version),
        }
    }

    /// Whether a game process is alive for this instance.
    pub fn is_running(&self) -> bool {
        self.process.is_some()
    }

    /// Short subtitle for list rows.
    pub fn state_line(&self) -> String {
        if self.is_running() {
            "running".to_owned()
        } else {
            self.health.short().to_owned()
        }
    }
}

/// Download queue bucket for the ui.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadState {
    Queued,
    Active,
    Verifying,
    Paused,
    Done,
    Failed,
    Cancelled,
}

impl DownloadState {
    /// Chip label.
    pub fn label(self) -> &'static str {
        match self {
            DownloadState::Queued => "queued",
            DownloadState::Active => "downloading",
            DownloadState::Verifying => "verifying",
            DownloadState::Paused => "paused",
            DownloadState::Done => "done",
            DownloadState::Failed => "failed",
            DownloadState::Cancelled => "cancelled",
        }
    }

    /// Terminal rows only offer remove/retry.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            DownloadState::Done | DownloadState::Failed | DownloadState::Cancelled
        )
    }

    fn from_api(state: ApiDownloadState) -> Self {
        match state {
            ApiDownloadState::Queued => DownloadState::Queued,
            ApiDownloadState::Active => DownloadState::Active,
            ApiDownloadState::Verifying => DownloadState::Verifying,
            ApiDownloadState::Paused => DownloadState::Paused,
            ApiDownloadState::Completed => DownloadState::Done,
            ApiDownloadState::Failed => DownloadState::Failed,
            ApiDownloadState::Cancelled => DownloadState::Cancelled,
        }
    }
}

/// One transfer row.
pub struct Download {
    pub id: String,
    pub name: String,
    pub source: String,
    pub state: DownloadState,
    pub progress: f32,
    pub downloaded: u64,
    pub total: Option<u64>,
    pub speed: f64,
    pub eta: Option<u64>,
    pub error: Option<String>,
}

impl Download {
    /// Completion percent, rounded.
    pub fn percent(&self) -> u32 {
        (self.progress * 100.).round() as u32
    }

    /// "12.4 / 48.0 MB" or "12.4 MB".
    pub fn size_line(&self) -> String {
        match self.total {
            Some(total) if total > 0 => {
                format!(
                    "{} / {}",
                    format_bytes(self.downloaded),
                    format_bytes(total)
                )
            }
            _ => format!("{} downloaded", format_bytes(self.downloaded)),
        }
    }

    /// Rate line for the queue.
    pub fn speed_line(&self) -> String {
        if self.state != DownloadState::Active || self.speed <= 0.0 {
            return String::new();
        }
        match self.eta {
            Some(seconds) => format!("{}/s · {seconds}s left", format_bytes(self.speed as u64)),
            None => format!("{}/s", format_bytes(self.speed as u64)),
        }
    }

    fn from_progress(progress: DownloadProgress) -> Self {
        let name = progress
            .destination
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| progress.host.clone());
        Self {
            id: progress.id.clone(),
            name,
            source: progress.host.clone(),
            state: DownloadState::from_api(progress.state),
            progress: progress.fraction() as f32,
            downloaded: progress.downloaded_bytes,
            total: progress.total_bytes,
            speed: progress.speed_bytes_per_sec,
            eta: progress.eta.map(|eta| eta.as_secs()),
            error: progress.error.clone(),
        }
    }

    fn apply_event(&mut self, event: &DownloadEventView) {
        let matches_id = match event {
            DownloadEventView::Queued { id, .. }
            | DownloadEventView::Started { id, .. }
            | DownloadEventView::Progress { id, .. }
            | DownloadEventView::Verifying { id, .. }
            | DownloadEventView::Completed { id, .. }
            | DownloadEventView::Failed { id, .. }
            | DownloadEventView::Cancelled { id, .. }
            | DownloadEventView::Paused { id, .. } => id == &self.id,
        };
        if !matches_id {
            return;
        }
        match event {
            DownloadEventView::Queued { host, .. } => {
                self.state = DownloadState::Queued;
                self.source = host.clone();
            }
            DownloadEventView::Started { total_bytes, .. } => {
                self.state = DownloadState::Active;
                self.total = *total_bytes;
            }
            DownloadEventView::Progress {
                downloaded_bytes,
                total_bytes,
                speed_bytes_per_sec,
                eta_seconds,
                ..
            } => {
                self.state = DownloadState::Active;
                self.downloaded = *downloaded_bytes;
                self.total = *total_bytes;
                self.speed = *speed_bytes_per_sec;
                self.eta = *eta_seconds;
                self.progress = match *total_bytes {
                    Some(total) if total > 0 => {
                        (*downloaded_bytes as f64 / total as f64).clamp(0.0, 1.0) as f32
                    }
                    _ => 0.0,
                };
            }
            DownloadEventView::Verifying { .. } => {
                self.state = DownloadState::Verifying;
                self.speed = 0.0;
                self.eta = None;
            }
            DownloadEventView::Completed { bytes, .. } => {
                self.state = DownloadState::Done;
                self.downloaded = *bytes;
                self.total = Some(*bytes);
                self.progress = 1.0;
                self.speed = 0.0;
                self.eta = None;
                self.error = None;
            }
            DownloadEventView::Failed { message, .. } => {
                self.state = DownloadState::Failed;
                self.speed = 0.0;
                self.eta = None;
                self.error = Some(message.clone());
            }
            DownloadEventView::Cancelled { .. } => {
                self.state = DownloadState::Cancelled;
                self.speed = 0.0;
                self.eta = None;
            }
            DownloadEventView::Paused {
                downloaded_bytes, ..
            } => {
                self.state = DownloadState::Paused;
                self.downloaded = *downloaded_bytes;
                self.speed = 0.0;
                self.eta = None;
            }
        }
    }
}

/// Version channel chip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VersionChannel {
    Release,
    Snapshot,
    Legacy,
    Loader,
}

impl VersionChannel {
    /// Chip label.
    pub fn label(self) -> &'static str {
        match self {
            VersionChannel::Release => "release",
            VersionChannel::Snapshot => "snapshot",
            VersionChannel::Legacy => "legacy",
            VersionChannel::Loader => "loader",
        }
    }

    fn from_type(value: &VersionType) -> Self {
        match value {
            VersionType::Release => VersionChannel::Release,
            VersionType::Snapshot => VersionChannel::Snapshot,
            VersionType::OldBeta | VersionType::OldAlpha | VersionType::Other(_) => {
                VersionChannel::Legacy
            }
        }
    }
}

/// What the create dialog should prefill when a catalog row is used.
#[derive(Clone, Debug)]
pub struct VersionPrefill {
    pub game_version: String,
    pub loader: Loader,
    pub loader_version: Option<String>,
}

/// One catalog row: a Minecraft version or a loader release.
pub struct GameVersion {
    pub id: String,
    pub name: String,
    pub channel: VersionChannel,
    /// Release date (date part), or the game version a loader supports.
    pub released: String,
    /// An existing instance uses this version/loader.
    pub installed: bool,
    pub prefill: Option<VersionPrefill>,
}

impl GameVersion {
    fn from_summary(summary: &VersionSummary, in_use: bool) -> Self {
        let id = summary.id.as_str().to_owned();
        Self {
            name: id.clone(),
            id: format!("mc-{id}"),
            channel: VersionChannel::from_type(&summary.version_type),
            released: summary
                .release_time
                .split('T')
                .next()
                .unwrap_or(&summary.release_time)
                .to_owned(),
            installed: in_use,
            prefill: Some(VersionPrefill {
                game_version: id,
                loader: Loader::Vanilla,
                loader_version: None,
            }),
        }
    }
}

/// Account family.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountKind {
    Microsoft,
    Offline,
}

impl AccountKind {
    /// Display label.
    pub fn label(self) -> &'static str {
        match self {
            AccountKind::Microsoft => "Microsoft",
            AccountKind::Offline => "Offline",
        }
    }
}

/// One account row without any token material.
pub struct Account {
    pub id: String,
    pub name: String,
    pub kind: AccountKind,
    pub detail: String,
    pub uuid: String,
    pub active: bool,
}

impl Account {
    /// Short uuid for the card footer.
    pub fn short_uuid(&self) -> String {
        let value = self.uuid.trim();
        if value.len() <= 9 {
            value.to_owned()
        } else {
            format!("{}…{}", &value[..4], &value[value.len() - 4..])
        }
    }

    fn from_info(info: &AccountInfo, license: Option<&str>) -> Self {
        let kind = if info.provider == "offline" {
            AccountKind::Offline
        } else {
            AccountKind::Microsoft
        };
        let detail = match kind {
            AccountKind::Offline => "Offline profile · LAN only".to_owned(),
            AccountKind::Microsoft => match license {
                Some(license) => format!("Microsoft · {license}"),
                None => "Microsoft account".to_owned(),
            },
        };
        Self {
            id: info.id.to_string(),
            name: info.username.clone(),
            kind,
            detail,
            uuid: info.uuid.to_string(),
            active: info.active,
        }
    }
}

/// Full manifest facts for the inspector.
pub struct InstanceDetail {
    pub id: String,
    pub game_version: String,
    pub game_channel: String,
    pub loader: Loader,
    pub loader_version: Option<String>,
    pub runtime_strategy: String,
    pub java_major: u16,
    pub memory_min: u32,
    pub memory_max: u32,
    pub state: String,
    pub generation: u64,
    pub created: String,
    pub updated: String,
    pub game_directory: String,
    /// Newest journal attempt, when the instance ever ran one.
    pub installation: Option<InstallationInfo>,
    /// True when the heap shown here comes from instance settings, not the manifest.
    pub memory_override: bool,
}

impl InstanceDetail {
    fn from_manifest(manifest: &InstanceManifest) -> Self {
        Self {
            id: manifest.id.to_string(),
            game_version: manifest.game.version.clone(),
            game_channel: manifest.game.channel.as_str().to_owned(),
            loader: Loader::from_id(&manifest.loader.id),
            loader_version: manifest.loader.version.clone(),
            runtime_strategy: manifest.runtime.strategy.as_str().to_owned(),
            java_major: manifest.runtime.java_major,
            memory_min: manifest.memory.minimum,
            memory_max: manifest.memory.maximum,
            state: manifest.installation.status.as_str().to_owned(),
            generation: manifest.installation.generation,
            created: rfc3339_to_relative(manifest.created_at.as_unix()),
            updated: manifest
                .updated_at
                .map(|value| rfc3339_to_relative(value.as_unix()))
                .unwrap_or_else(|| "never".to_owned()),
            game_directory: manifest.paths.game_directory.clone(),
            installation: None,
            memory_override: false,
        }
    }
}

// ---- modpacks ------------------------------------------------------------
//
// the pack surface has three sources of truth: the provider catalog (discover),
// a local file (import review), and the manifest link of an installed instance.
// all three are projected here; no screen ever builds a row from a constant.

/// Where a catalog project came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackSource {
    Modrinth,
    CurseForge,
    Other,
}

impl PackSource {
    /// Map a provider id.
    pub fn from_provider(provider: &str) -> Self {
        match provider {
            "modrinth" => PackSource::Modrinth,
            "curseforge" => PackSource::CurseForge,
            _ => PackSource::Other,
        }
    }

    /// Badge label.
    pub fn label(self) -> &'static str {
        match self {
            PackSource::Modrinth => "Modrinth",
            PackSource::CurseForge => "CurseForge",
            PackSource::Other => "Source",
        }
    }
}

/// One catalog row.
#[derive(Clone)]
pub struct PackProjectRow {
    pub provider: String,
    pub provider_id: String,
    pub title: String,
    pub project_type: String,
    pub authors: String,
    pub license: Option<String>,
    pub project_url: Option<String>,
    pub game_versions: Vec<String>,
    pub loaders: Vec<String>,
}

impl PackProjectRow {
    /// Project the facade's flattened project.
    pub fn from_project(project: &PackProject) -> Self {
        Self {
            provider: project.provider.clone(),
            provider_id: project.project_id.clone(),
            title: project.title.clone(),
            project_type: project.project_type.clone(),
            authors: if project.authors.is_empty() {
                "unknown author".to_owned()
            } else {
                project.authors.join(", ")
            },
            license: project.license.clone(),
            project_url: project.project_url.clone(),
            game_versions: project.game_versions.clone(),
            loaders: project.loaders.clone(),
        }
    }

    /// Source badge family.
    pub fn source(&self) -> PackSource {
        PackSource::from_provider(&self.provider)
    }

    /// "1.21.4 · fabric, quilt" without dumping every token.
    pub fn fit_line(&self) -> String {
        let mut parts = Vec::new();
        if !self.loaders.is_empty() {
            parts.push(self.loaders.join(", "));
        }
        if !self.game_versions.is_empty() {
            let shown: Vec<&str> = self
                .game_versions
                .iter()
                .take(3)
                .map(String::as_str)
                .collect();
            let more = self.game_versions.len().saturating_sub(shown.len());
            if more > 0 {
                parts.push(format!("{} +{more}", shown.join(", ")));
            } else {
                parts.push(shown.join(", "));
            }
        }
        if parts.is_empty() {
            "no declared compatibility".to_owned()
        } else {
            parts.join(" · ")
        }
    }
}

/// One published file inside a project version.
pub struct PackFileRow {
    pub name: String,
    pub size: u64,
    pub has_sha256: bool,
    pub distributable: bool,
}

/// One project version row.
pub struct PackVersionRow {
    pub version_id: String,
    pub number: String,
    pub channel: String,
    pub game_versions: Vec<String>,
    pub loaders: Vec<String>,
    pub required: usize,
    pub optional: usize,
    pub incompatible: usize,
    pub files: Vec<PackFileRow>,
}

impl PackVersionRow {
    /// Project one facade version.
    pub fn from_version(version: &PackProjectVersion) -> Self {
        let count = |kind: &str| {
            version
                .dependencies
                .iter()
                .filter(|dependency| dependency.kind == kind)
                .count()
        };
        Self {
            version_id: version.version_id.clone(),
            number: version.version_number.clone(),
            channel: version.channel.clone(),
            game_versions: version.game_versions.clone(),
            loaders: version.loaders.clone(),
            required: count("required"),
            optional: count("optional"),
            incompatible: count("incompatible"),
            files: version
                .files
                .iter()
                .map(|file| PackFileRow {
                    name: file.filename.clone(),
                    size: file.size,
                    has_sha256: file.sha256.is_some(),
                    distributable: file.distribution_allowed,
                })
                .collect(),
        }
    }

    /// Short dependency summary.
    pub fn dependency_line(&self) -> String {
        let mut parts = Vec::new();
        if self.required > 0 {
            parts.push(format!("{} required", self.required));
        }
        if self.optional > 0 {
            parts.push(format!("{} optional", self.optional));
        }
        if self.incompatible > 0 {
            parts.push(format!("{} incompatible", self.incompatible));
        }
        if parts.is_empty() {
            "no declared dependencies".to_owned()
        } else {
            parts.join(" · ")
        }
    }
}

/// A provider that failed instead of returning an empty list.
pub struct PackFailureRow {
    pub provider: String,
    pub message: String,
}

/// Catalog query plus its current answer.
pub struct PackCatalog {
    pub query: String,
    pub game_version: String,
    pub loader: Option<String>,
    pub project_type: Option<String>,
    pub providers: Vec<String>,
    /// Result window per provider; the facade only exposes a limit.
    pub window: usize,
    pub searched: bool,
    pub loading: bool,
    pub error: Option<String>,
    pub rows: Vec<PackProjectRow>,
    pub failures: Vec<PackFailureRow>,
    pub open: Option<PackProjectRow>,
    pub versions: Vec<PackVersionRow>,
    /// Which version row in the detail panel is expanded.
    pub selected_version: Option<usize>,
    pub versions_loading: bool,
    pub versions_error: Option<String>,
}

impl Default for PackCatalog {
    fn default() -> Self {
        Self {
            query: String::new(),
            game_version: String::new(),
            loader: None,
            project_type: Some("modpack".to_owned()),
            providers: vec!["modrinth".to_owned(), "curseforge".to_owned()],
            window: 20,
            searched: false,
            loading: false,
            error: None,
            rows: Vec::new(),
            failures: Vec::new(),
            open: None,
            versions: Vec::new(),
            selected_version: None,
            versions_loading: false,
            versions_error: None,
        }
    }
}

impl PackCatalog {
    /// 1-based window number.
    pub fn page(&self) -> usize {
        (self.window / 20).max(1)
    }

    /// Widen the result window by one page.
    pub fn widen(&mut self) {
        self.window = (self.window + 20).min(100);
    }

    /// Narrow the result window by one page.
    pub fn narrow(&mut self) {
        self.window = self.window.saturating_sub(20).max(20);
    }
}

/// One detection row from the structural probes.
pub struct PackDetectionRow {
    pub format: String,
    pub confidence: u8,
    pub confident: bool,
}

/// Detect + review + trust state for one local path.
pub struct PackImportState {
    pub path: String,
    pub detections: Vec<PackDetectionRow>,
    pub best: Option<String>,
    pub review: Option<PackImportReview>,
    pub trust: Option<PackTrustReport>,
    pub validation: Option<PackValidation>,
    pub loading: bool,
    pub error: Option<String>,
    pub include_optional: bool,
    pub fail_on_loss: bool,
    pub trust_ack: bool,
    /// `client` or `server` for the install plan.
    pub side: String,
}

impl PackImportState {
    /// Fresh state for a typed path.
    pub fn new(path: String) -> Self {
        Self {
            path,
            detections: Vec::new(),
            best: None,
            review: None,
            trust: None,
            validation: None,
            loading: false,
            error: None,
            include_optional: false,
            fail_on_loss: false,
            trust_ack: false,
            side: "client".to_owned(),
        }
    }

    /// Why install is not allowed yet, if it is not.
    pub fn install_block(&self) -> Option<String> {
        if self.loading {
            return Some("The pack is still being reviewed.".to_owned());
        }
        if self.review.is_none() {
            return Some("Review the pack before installing it.".to_owned());
        }
        if let Some(validation) = &self.validation
            && !validation.valid
        {
            return Some("The pack failed validation; fix it before installing.".to_owned());
        }
        if let Some(trust) = &self.trust {
            if trust.level == "blocked" {
                return Some(
                    "The archive or one of its sources is blocked by the trust policy.".to_owned(),
                );
            }
            if trust.level != "trusted" && !self.trust_ack {
                return Some("Confirm the trust warnings before installing.".to_owned());
            }
        }
        None
    }

    /// Loader token the review pins, if any.
    pub fn loader(&self) -> Option<Loader> {
        self.review
            .as_ref()
            .and_then(|review| review.loader.as_deref())
            .and_then(Loader::from_slug)
    }

    /// Whether installing this pack needs installer processors.
    pub fn needs_processors(&self) -> bool {
        matches!(self.loader(), Some(Loader::Forge) | Some(Loader::NeoForge))
    }
}

/// Live install run.
pub struct PackInstallState {
    pub instance_id: String,
    pub name: String,
    pub phase: String,
    pub detail: String,
    pub progress: f32,
    pub running: bool,
    pub error: Option<String>,
    pub result: Option<PackInstallResult>,
}

impl PackInstallState {
    /// A run that has started but has no progress yet.
    pub fn starting(instance_id: String, name: String) -> Self {
        Self {
            instance_id,
            name,
            phase: "starting".to_owned(),
            detail: "contacting the providers".to_owned(),
            progress: 0.0,
            running: true,
            error: None,
            result: None,
        }
    }
}

/// An installed pack, projected from the instance manifest link.
pub struct InstalledPack {
    pub instance_id: String,
    pub name: String,
    pub pack_id: String,
    pub release: Option<String>,
    pub channel: Option<String>,
    pub mc_version: String,
    pub loader: Loader,
    pub update: Option<PackUpdateRow>,
}

impl InstalledPack {
    /// "1.3.0 · stable" or "unversioned".
    pub fn version_line(&self) -> String {
        let release = self
            .release
            .clone()
            .unwrap_or_else(|| "unversioned".to_owned());
        match &self.channel {
            Some(channel) if !channel.is_empty() => format!("{release} · {channel}"),
            _ => release,
        }
    }

    /// Loader line for the row.
    pub fn runtime_line(&self) -> String {
        format!("{} · {}", self.mc_version, self.loader.label())
    }
}

/// Review of one remote update.
#[derive(Clone)]
pub struct PackUpdateRow {
    pub current_version: String,
    pub target_version: String,
    pub reference: String,
    pub channel: Option<String>,
    pub added: usize,
    pub removed: usize,
    pub updated: usize,
    pub runtime_changes: usize,
    pub overrides_changed: usize,
    pub actions: usize,
    pub download_bytes: u64,
    pub conflicts: usize,
    pub conflict_paths: Vec<String>,
    pub merges: Vec<String>,
    pub breaking: Vec<String>,
    pub noop: bool,
    pub clean: bool,
}

impl PackUpdateRow {
    /// Project the facade's update review.
    pub fn from_review(review: &PackUpdateReview) -> Self {
        Self {
            current_version: review.current_version.clone(),
            target_version: review.target_version.clone(),
            reference: review.target_reference.clone(),
            channel: review.channel.clone(),
            added: review.artifacts_added,
            removed: review.artifacts_removed,
            updated: review.artifacts_updated,
            runtime_changes: review.runtime_changes,
            overrides_changed: review.overrides_changed,
            actions: review.actions,
            download_bytes: review.download_bytes,
            conflicts: review.conflicts.len(),
            conflict_paths: review
                .conflicts
                .iter()
                .map(|conflict| {
                    format!(
                        "{} · {} · {}",
                        conflict.path, conflict.policy, conflict.reason
                    )
                })
                .collect(),
            merges: review.pending_merges.clone(),
            breaking: review.breaking.clone(),
            noop: review.noop,
            clean: review.clean,
        }
    }

    /// Badge text.
    pub fn status_line(&self) -> String {
        if self.noop {
            "up to date".to_owned()
        } else if self.conflicts > 0 {
            format!("{} conflict(s)", self.conflicts)
        } else if !self.clean {
            "needs decisions".to_owned()
        } else {
            "update available".to_owned()
        }
    }

    /// Whether applying it changes anything.
    pub fn is_update(&self) -> bool {
        !self.noop
    }
}

/// Loss preview produced by a real in-memory export.
pub struct PackExportPreview {
    pub format: String,
    pub loss_level: String,
    pub lossless: bool,
    pub entries: Vec<PackLossEntry>,
    pub warnings: Vec<String>,
    pub size: u64,
}

impl PackExportPreview {
    /// Project a real export result (the bytes are dropped, the report stays).
    pub fn from_result(result: &PackExportResult) -> Self {
        Self {
            format: result.format.clone(),
            loss_level: result.loss_level.clone(),
            lossless: result.lossless,
            entries: result.loss_report.clone(),
            warnings: result.warnings.clone(),
            size: result
                .bytes
                .as_ref()
                .map(|bytes| bytes.len() as u64)
                .unwrap_or(0),
        }
    }
}

/// Export dialog state.
pub struct PackExportState {
    pub instance_id: String,
    pub instance_name: String,
    pub format: String,
    pub destination: String,
    pub fail_on_loss: bool,
    pub running: bool,
    pub error: Option<String>,
    pub preview: Option<PackExportPreview>,
    pub saved: Option<String>,
}

impl PackExportState {
    /// Fresh dialog for one instance.
    pub fn new(instance_id: String, instance_name: String) -> Self {
        Self {
            instance_id,
            instance_name,
            format: "mrpack".to_owned(),
            destination: String::new(),
            fail_on_loss: false,
            running: false,
            error: None,
            preview: None,
            saved: None,
        }
    }
}

/// Publish wizard draft.
pub struct PackPublishDraft {
    pub instance_id: String,
    pub pack_id: String,
    pub name: String,
    pub version: String,
    pub summary: String,
    pub changelog: String,
    pub channel: String,
    pub provider: String,
    pub owner: String,
    pub repo: String,
    pub branch: String,
    pub tag: String,
    pub running: bool,
    pub dry_run: bool,
    /// Latest publish phase from the pack event stream.
    pub phase: String,
    pub progress: f32,
    pub error: Option<String>,
    pub preview: Option<PackPublishPreview>,
    pub result: Option<PackPublished>,
}

impl Default for PackPublishDraft {
    fn default() -> Self {
        Self {
            instance_id: String::new(),
            pack_id: String::new(),
            name: String::new(),
            version: String::new(),
            summary: String::new(),
            changelog: String::new(),
            channel: "stable".to_owned(),
            provider: "github".to_owned(),
            owner: String::new(),
            repo: String::new(),
            branch: String::new(),
            tag: String::new(),
            running: false,
            dry_run: true,
            phase: String::new(),
            progress: 0.0,
            error: None,
            preview: None,
            result: None,
        }
    }
}

impl PackPublishDraft {
    /// Prefill from an installed pack.
    pub fn for_pack(pack: &InstalledPack) -> Self {
        Self {
            instance_id: pack.instance_id.clone(),
            pack_id: pack.pack_id.clone(),
            name: pack.name.clone(),
            version: pack.release.clone().unwrap_or_default(),
            channel: pack.channel.clone().unwrap_or_else(|| "stable".to_owned()),
            ..Self::default()
        }
    }

    /// Whether the required text fields are filled.
    pub fn can_submit(&self) -> bool {
        !self.instance_id.is_empty()
            && !self.pack_id.trim().is_empty()
            && !self.name.trim().is_empty()
            && !self.version.trim().is_empty()
            && match self.provider.as_str() {
                "github" | "gitlab" => {
                    !self.owner.trim().is_empty() && !self.repo.trim().is_empty()
                }
                _ => true,
            }
    }
}

/// Fork/compare dialog.
pub struct PackForkDraft {
    pub instance_id: String,
    pub instance_name: String,
    pub upstream: String,
    pub branch: String,
    pub new_name: String,
    pub running: bool,
    pub error: Option<String>,
    pub comparison: Option<PackForkComparison>,
}

impl PackForkDraft {
    /// Fresh dialog for one instance.
    pub fn new(instance_id: String, instance_name: String) -> Self {
        Self {
            instance_id,
            instance_name,
            upstream: String::new(),
            branch: String::new(),
            new_name: String::new(),
            running: false,
            error: None,
            comparison: None,
        }
    }
}

// ---- installation surfaces -----------------------------------------------

/// Which install-lifecycle command is running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallationJobKind {
    Install,
    Resume,
    Update,
    Repair,
}

impl InstallationJobKind {
    /// Label the inspector header uses.
    pub fn label(self) -> &'static str {
        match self {
            InstallationJobKind::Install => "Installing",
            InstallationJobKind::Resume => "Resuming installation",
            InstallationJobKind::Update => "Updating installation",
            InstallationJobKind::Repair => "Repairing installation",
        }
    }
}

/// One install/resume/update/repair run, fed by the facade event stream.
#[derive(Clone, Debug)]
pub struct InstallationJob {
    pub instance: String,
    /// Attempt id once the engine announced it.
    pub installation: Option<String>,
    pub kind: InstallationJobKind,
    pub phase: String,
    pub detail: String,
    pub done: u64,
    pub total: u64,
    pub running: bool,
    pub failed: bool,
    pub error: Option<String>,
}

impl InstallationJob {
    /// A run that has been requested but has no event yet.
    pub fn starting(instance: String, kind: InstallationJobKind) -> Self {
        Self {
            instance,
            installation: None,
            kind,
            phase: "starting".to_owned(),
            detail: String::new(),
            done: 0,
            total: 0,
            running: true,
            failed: false,
            error: None,
        }
    }

    /// Completion fraction, or `None` when the total is unknown.
    pub fn fraction(&self) -> Option<f32> {
        (self.total > 0).then(|| (self.done as f64 / self.total as f64).clamp(0.0, 1.0) as f32)
    }
}

// ---- maintenance surfaces ------------------------------------------------

/// One long maintenance operation, reduced from `LauncherEvent::Maintenance`.
#[derive(Clone, Debug)]
pub struct MaintenanceJob {
    /// Label the facade put in `detail` (`backup`, `relocation`, `integrity`, ...).
    pub kind: String,
    /// Last phase label (`started`, `copy`, `verify`, `writing`, ...).
    pub phase: String,
    pub done: u64,
    pub total: u64,
    pub finished: bool,
    pub failed: bool,
}

impl MaintenanceJob {
    /// Completion fraction, or `None` when the total is unknown.
    pub fn fraction(&self) -> Option<f32> {
        (self.total > 0).then(|| (self.done as f64 / self.total as f64).clamp(0.0, 1.0) as f32)
    }
}

/// Java install dialog progress.
#[derive(Clone, Debug)]
pub struct JavaInstallJob {
    pub major: u16,
    pub vendor: String,
    pub phase: String,
    pub progress: f32,
    pub running: bool,
    pub error: Option<String>,
}

/// Loader releases for one family/game pair.
#[derive(Default)]
pub struct LoaderCatalogView {
    pub loader: Option<Loader>,
    pub game: String,
    pub java_major: Option<u32>,
    pub versions: Vec<LoaderVersionInfo>,
    pub loading: bool,
    pub error: Option<String>,
}

/// Backup list state.
#[derive(Default)]
pub struct BackupsView {
    pub rows: Vec<BackupInfo>,
    pub loading: bool,
    pub error: Option<String>,
    /// Last verify answer: backup id, ok, detail.
    pub verify: Option<(String, bool, String)>,
    /// Last retention report summary.
    pub retention: Option<String>,
    pub busy: bool,
}

/// One content row, with the latest lookup result when one was requested.
#[derive(Clone, Debug)]
pub struct ContentRow {
    pub relative_path: String,
    pub display_name: String,
    pub kind: ContentKind,
    pub size: u64,
    pub enabled: bool,
    pub directory: bool,
    pub update: Option<ContentUpdateRow>,
}

impl ContentRow {
    pub fn from_item(item: &ContentItem) -> Self {
        Self {
            relative_path: item.relative_path.clone(),
            display_name: item.display_name.clone(),
            kind: item.kind,
            size: item.size,
            enabled: item.enabled,
            directory: item.directory,
            update: None,
        }
    }

    /// `size` with the disabled suffix called out.
    pub fn size_line(&self) -> String {
        let mut line = format_bytes(self.size);
        if !self.enabled {
            line.push_str(" · disabled");
        }
        line
    }

    /// Short update state for the row.
    pub fn update_line(&self) -> Option<String> {
        self.update.as_ref().map(ContentUpdateRow::line)
    }
}

/// One provider lookup row projected for the UI.
#[derive(Clone, Debug)]
pub struct ContentUpdateRow {
    pub provider: String,
    pub project_title: Option<String>,
    pub installed_version: Option<String>,
    pub latest_version: Option<String>,
    pub status: ContentUpdateStatus,
    pub message: Option<String>,
}

impl ContentUpdateRow {
    pub fn from_info(info: &ContentUpdateInfo) -> Self {
        Self {
            provider: info.provider.clone(),
            project_title: info.project_title.clone(),
            installed_version: info.installed_version.clone(),
            latest_version: info.latest_version.clone(),
            status: info.status,
            message: info.message.clone(),
        }
    }

    /// One line that names the project (or provider), the provider and the move.
    pub fn line(&self) -> String {
        let label = match self.status {
            ContentUpdateStatus::UpdateAvailable => match &self.latest_version {
                Some(latest) => match &self.installed_version {
                    Some(installed) => format!("update {latest} (has {installed})"),
                    None => format!("update {latest}"),
                },
                None => "update available".to_owned(),
            },
            ContentUpdateStatus::UpToDate => "up to date".to_owned(),
            ContentUpdateStatus::Unknown => "unknown source".to_owned(),
            ContentUpdateStatus::Failed => match &self.message {
                Some(message) => format!("check failed: {message}"),
                None => "check failed".to_owned(),
            },
        };
        match &self.project_title {
            Some(title) => format!("{} · {title} · {label}", self.provider),
            None => format!("{} · {label}", self.provider),
        }
    }
}

/// Mods/packs/datapacks of the selected instance.
#[derive(Default)]
pub struct ContentView {
    pub instance: Option<String>,
    pub rows: Vec<ContentRow>,
    pub loading: bool,
    pub checking: bool,
    pub error: Option<String>,
    pub last_check: Option<String>,
}

impl ContentView {
    pub fn apply(&mut self, instance: &str, items: &[ContentItem]) {
        self.instance = Some(instance.to_owned());
        self.rows = items.iter().map(ContentRow::from_item).collect();
        self.error = None;
    }

    pub fn apply_updates(&mut self, updates: &[ContentUpdateInfo]) {
        let by_path: std::collections::HashMap<&str, ContentUpdateRow> = updates
            .iter()
            .map(|info| {
                (
                    info.relative_path.as_str(),
                    ContentUpdateRow::from_info(info),
                )
            })
            .collect();
        for row in &mut self.rows {
            row.update = by_path.get(row.relative_path.as_str()).cloned();
        }
        let known = updates
            .iter()
            .filter(|update| update.status == ContentUpdateStatus::UpdateAvailable)
            .count();
        self.last_check = Some(if updates.is_empty() {
            "Nothing to check".to_owned()
        } else if known == 0 {
            format!("{} checked · no updates", updates.len())
        } else {
            format!("{} checked · {known} update(s)", updates.len())
        });
    }
}

/// One world row.
#[derive(Clone, Debug)]
pub struct WorldRow {
    pub name: String,
    pub level_name: Option<String>,
    pub size: u64,
    pub modified_at: Option<i64>,
    pub game_type: Option<i32>,
    pub backups: usize,
}

impl WorldRow {
    pub fn from_world(world: &WorldInfo) -> Self {
        Self {
            name: world.name.clone(),
            level_name: world.level_name.clone(),
            size: world.size,
            modified_at: world.modified_at,
            game_type: world.game_type,
            backups: 0,
        }
    }

    pub fn detail_line(&self) -> String {
        let modified = self
            .modified_at
            .map(relative_time)
            .unwrap_or_else(|| "unknown age".to_owned());
        let game_type = match self.game_type {
            Some(0) => "survival",
            Some(1) => "creative",
            Some(2) => "adventure",
            Some(3) => "spectator",
            _ => "world",
        };
        format!("{game_type} · {} · {modified}", format_bytes(self.size))
    }
}

/// One single-world archive projected for the restore chooser.
#[derive(Clone, Debug)]
pub struct WorldBackupRow {
    pub id: String,
    pub size: Option<u64>,
    pub created_at: i64,
}

impl WorldBackupRow {
    pub fn from_backup(backup: &WorldBackupInfo) -> Self {
        Self {
            id: backup.backup.id.clone(),
            size: backup.backup.size_bytes,
            created_at: backup.backup.created_at,
        }
    }

    pub fn detail_line(&self) -> String {
        format!(
            "{} · {}",
            relative_time(self.created_at),
            self.size
                .map(format_bytes)
                .unwrap_or_else(|| "—".to_owned())
        )
    }
}

/// Worlds and their single-world archives for the selected instance.
#[derive(Default)]
pub struct WorldsView {
    pub instance: Option<String>,
    pub rows: Vec<WorldRow>,
    pub backups: Vec<WorldBackupInfo>,
    pub loading: bool,
    pub busy: bool,
    pub error: Option<String>,
}

impl WorldsView {
    pub fn apply(&mut self, instance: &str, worlds: &[WorldInfo], backups: &[WorldBackupInfo]) {
        self.instance = Some(instance.to_owned());
        self.backups = backups.to_vec();
        self.rows = worlds
            .iter()
            .map(|world| {
                let mut row = WorldRow::from_world(world);
                row.backups = backups
                    .iter()
                    .filter(|backup| backup.world == world.name)
                    .count();
                row
            })
            .collect();
        self.error = None;
    }

    pub fn backups_for(&self, world: &str) -> Vec<&WorldBackupInfo> {
        self.backups
            .iter()
            .filter(|backup| backup.world == world)
            .collect()
    }

    pub fn apply_backups(&mut self, backups: &[WorldBackupInfo]) {
        self.backups = backups.to_vec();
        for row in &mut self.rows {
            row.backups = backups
                .iter()
                .filter(|backup| backup.world == row.name)
                .count();
        }
    }
}

/// Export/import answer kept on screen.
pub struct InstanceTransferView {
    pub export: Option<launcher_api::ExportOutcome>,
    pub import: Option<launcher_api::ImportOutcome>,
    pub error: Option<String>,
}

/// Integrity scan/repair state for one instance.
#[derive(Default)]
pub struct IntegrityView {
    pub instance: Option<String>,
    pub report: Option<IntegrityReport>,
    pub repair: Option<crate::client::RepairSummary>,
    pub scanning: bool,
    pub repairing: bool,
    pub error: Option<String>,
}

/// Log level filter for the diagnostics viewer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LogLevelFilter {
    #[default]
    All,
    Info,
    Warn,
    Error,
}

impl LogLevelFilter {
    pub fn label(self) -> &'static str {
        match self {
            LogLevelFilter::All => "All",
            LogLevelFilter::Info => "Info",
            LogLevelFilter::Warn => "Warn",
            LogLevelFilter::Error => "Error",
        }
    }

    /// Whether a raw log line belongs to this bucket. The launcher writes plain
    /// text, so the level is the first known token in the line.
    pub fn matches(self, line: &str) -> bool {
        match self {
            LogLevelFilter::All => true,
            LogLevelFilter::Info => line.contains(" INFO "),
            LogLevelFilter::Warn => line.contains(" WARN "),
            LogLevelFilter::Error => line.contains(" ERROR "),
        }
    }
}

/// Diagnostics screen state.
#[derive(Default)]
pub struct DiagnosticsView {
    pub lines: Vec<String>,
    pub source: Option<String>,
    pub query: String,
    pub level: LogLevelFilter,
    pub loading: bool,
    pub error: Option<String>,
    pub metrics: Option<MetricsSnapshot>,
    pub bundle: Option<String>,
}

/// GC plan plus the outcome of the last apply.
#[derive(Default)]
pub struct GcView {
    pub plan: Option<GcPlan>,
    pub report: Option<GcReport>,
    pub error: Option<String>,
    pub busy: bool,
}

// ---- state ---------------------------------------------------------------

/// Where startup is.
#[derive(Clone)]
pub enum LoadState {
    /// `Launcher::open` is still running.
    Loading,
    /// Snapshots can be fetched.
    Ready,
    /// Startup failed with a typed error.
    Failed { code: String, message: String },
}

/// One dry-run GC result, kept for display only.
#[derive(Clone, Copy)]
pub struct GcSummary {
    pub reclaimable_bytes: u64,
    pub candidates: usize,
    pub considered: u64,
}

impl GcSummary {
    fn from_plan(plan: &GcPlan) -> Self {
        Self {
            reclaimable_bytes: plan.reclaimable_bytes,
            candidates: plan.candidates.len(),
            considered: plan.considered,
        }
    }
}

/// Which snapshots the next refresh should fetch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Refresh {
    pub instances: bool,
    pub detail: bool,
    pub downloads: bool,
    pub accounts: bool,
    pub versions: bool,
    pub loaders: bool,
    pub runtimes: bool,
    pub storage: bool,
    pub packs: bool,
    pub manifests: bool,
    pub backups: bool,
}

impl Refresh {
    /// Everything the first frame needs.
    pub fn initial() -> Self {
        Self {
            instances: true,
            detail: false,
            downloads: true,
            accounts: true,
            versions: false,
            loaders: false,
            runtimes: true,
            storage: true,
            packs: true,
            manifests: false,
            backups: false,
        }
    }

    /// Nothing to fetch.
    pub fn is_empty(self) -> bool {
        self == Self::default()
    }

    /// Merge another mask.
    pub fn merge(&mut self, other: Refresh) {
        self.instances |= other.instances;
        self.detail |= other.detail;
        self.downloads |= other.downloads;
        self.accounts |= other.accounts;
        self.versions |= other.versions;
        self.loaders |= other.loaders;
        self.runtimes |= other.runtimes;
        self.storage |= other.storage;
        self.packs |= other.packs;
        self.manifests |= other.manifests;
        self.backups |= other.backups;
    }
}

/// Errors kept per area so an empty list can say why it is empty.
#[derive(Default)]
pub struct AreaErrors {
    pub instances: Option<String>,
    pub downloads: Option<String>,
    pub accounts: Option<String>,
    pub versions: Option<String>,
    pub runtimes: Option<String>,
    pub storage: Option<String>,
    pub packs: Option<String>,
}

/// Everything the screens read.
pub struct AppState {
    pub load: LoadState,
    pub instances: Vec<Instance>,
    pub detail: Option<InstanceDetail>,
    pub downloads: Vec<Download>,
    pub accounts: Vec<Account>,
    pub session: Option<SessionInfo>,
    pub versions: Vec<GameVersion>,
    pub loaders: Vec<GameVersion>,
    /// Full manifests, for usage guards and per-instance Java pins.
    pub manifests: Vec<InstanceManifest>,
    pub loader_catalog: LoaderCatalogView,
    pub java_install: Option<JavaInstallJob>,
    pub installation_job: Option<InstallationJob>,
    pub maintenance: Option<MaintenanceJob>,
    pub runtimes: Vec<JavaRuntimeInfo>,
    pub storage: Vec<StorageRootInfo>,
    pub gc: Option<GcSummary>,
    pub gc_view: GcView,
    pub backups: BackupsView,
    pub content: ContentView,
    pub worlds: WorldsView,
    pub transfer: InstanceTransferView,
    pub integrity: IntegrityView,
    pub diagnostics: DiagnosticsView,
    pub errors: AreaErrors,
    pub modpacks_available: bool,
    pub pack_catalog: PackCatalog,
    pub pack_import: Option<PackImportState>,
    pub pack_install: Option<PackInstallState>,
    pub packs: Vec<InstalledPack>,
    pub pack_export: Option<PackExportState>,
    pub pack_publish: PackPublishDraft,
    pub pack_fork: Option<PackForkDraft>,
    /// `Some(true)` when a CurseForge key is stored in the credential store.
    pub provider_key: Option<bool>,
    pub offline: bool,
    pub microsoft_configured: bool,
    pub client_id_pending_restart: bool,
    pub default_java: u16,
    pub data_root: String,
    pub limits: Option<DownloadLimits>,
    pub toasts: VecDeque<(String, ToastTone)>,
}

impl AppState {
    /// Empty state for the first frame. No seed rows.
    pub fn new(config: &LauncherConfig, data_root: String) -> Self {
        Self {
            load: LoadState::Loading,
            instances: Vec::new(),
            detail: None,
            downloads: Vec::new(),
            accounts: Vec::new(),
            session: None,
            versions: Vec::new(),
            loaders: Vec::new(),
            manifests: Vec::new(),
            loader_catalog: LoaderCatalogView::default(),
            java_install: None,
            installation_job: None,
            maintenance: None,
            runtimes: Vec::new(),
            storage: Vec::new(),
            gc: None,
            gc_view: GcView::default(),
            backups: BackupsView::default(),
            content: ContentView::default(),
            worlds: WorldsView::default(),
            transfer: InstanceTransferView {
                export: None,
                import: None,
                error: None,
            },
            integrity: IntegrityView::default(),
            diagnostics: DiagnosticsView::default(),
            errors: AreaErrors::default(),
            // the facade exposes the pack workflow and the screens below drive it;
            // the flag reflects that wiring, not a literal
            modpacks_available: true,
            pack_catalog: PackCatalog::default(),
            pack_import: None,
            pack_install: None,
            packs: Vec::new(),
            pack_export: None,
            pack_publish: PackPublishDraft::default(),
            pack_fork: None,
            provider_key: None,
            offline: config.network.offline,
            microsoft_configured: config.client_id.is_some(),
            client_id_pending_restart: false,
            default_java: config.java.default_major,
            data_root,
            limits: None,
            toasts: VecDeque::new(),
        }
    }

    /// Take queued event toasts.
    pub fn take_toasts(&mut self) -> Vec<(String, ToastTone)> {
        self.toasts.drain(..).collect()
    }

    fn push_toast(&mut self, text: impl Into<String>, tone: ToastTone) {
        // a burst of the same failure must not stack a hundred identical toasts
        let text = text.into();
        if self
            .toasts
            .back()
            .is_some_and(|(last, last_tone)| last == &text && *last_tone == tone)
        {
            return;
        }
        if self.toasts.len() < 4 {
            self.toasts.push_back((text, tone));
        }
    }

    /// Reduce one event into lightweight state changes.
    ///
    /// Heavy data is not embedded in events, so this mostly updates rows already
    /// on screen and returns which snapshots should be re-read. Callers throttle
    /// the returned mask so a chatty install cannot flood the api.
    pub fn apply_event(&mut self, event: &LauncherEvent) -> Refresh {
        let mut refresh = Refresh::default();
        match event {
            LauncherEvent::Download { event, .. } => {
                for row in &mut self.downloads {
                    row.apply_event(event);
                }
                // progress ticks are applied in place; only lifecycle edges need a
                // fresh list (a brand new task, or a row that left the active set).
                refresh.downloads = matches!(
                    event,
                    DownloadEventView::Queued { .. }
                        | DownloadEventView::Completed { .. }
                        | DownloadEventView::Failed { .. }
                        | DownloadEventView::Cancelled { .. }
                );
            }
            LauncherEvent::Domain { .. } => {
                refresh.instances = true;
            }
            LauncherEvent::Installation { event, .. } => {
                self.reduce_install_event(event);
                refresh.instances = true;
                refresh.downloads = true;
                refresh.detail = matches!(
                    event,
                    InstallEvent::Started { .. }
                        | InstallEvent::Resumed { .. }
                        | InstallEvent::Committed { .. }
                        | InstallEvent::Failed { .. }
                        | InstallEvent::Cancelled { .. }
                        | InstallEvent::Recovered { .. }
                );
            }
            LauncherEvent::Process { event, .. } => match event {
                ProcessEventView::Output { .. } => {}
                ProcessEventView::Started { .. }
                | ProcessEventView::Exited { .. }
                | ProcessEventView::NativesCleaned { .. } => {
                    refresh.instances = true;
                }
            },
            LauncherEvent::Runtime { event, .. } => match event {
                RuntimeEventView::InstallProgress {
                    phase,
                    files_done,
                    files_total,
                    bytes_done,
                    bytes_total,
                } => {
                    if let Some(job) = &mut self.java_install {
                        job.phase = phase.clone();
                        job.progress = if *bytes_total > 0 {
                            (*bytes_done as f64 / *bytes_total as f64).clamp(0.0, 1.0) as f32
                        } else if *files_total > 0 {
                            (*files_done as f64 / *files_total as f64).clamp(0.0, 1.0) as f32
                        } else {
                            job.progress
                        };
                        job.running = true;
                    }
                }
                RuntimeEventView::DiscoveryStarted => {}
                RuntimeEventView::DiscoveryFinished { .. } => {
                    refresh.runtimes = true;
                }
                RuntimeEventView::Installed { .. }
                | RuntimeEventView::Verified { .. }
                | RuntimeEventView::Removed { .. } => {
                    if let Some(job) = &mut self.java_install {
                        job.running = false;
                        job.progress = 1.0;
                        job.phase = "installed".to_owned();
                    }
                    refresh.runtimes = true;
                }
                RuntimeEventView::Failed { message } => {
                    if let Some(job) = &mut self.java_install {
                        job.running = false;
                        job.error = Some(message.clone());
                    }
                    self.push_toast(message.clone(), ToastTone::Warn);
                    refresh.runtimes = true;
                }
            },
            LauncherEvent::Account { .. } => {
                refresh.accounts = true;
            }
            LauncherEvent::Maintenance {
                phase,
                done,
                total,
                detail,
                ..
            } => match phase {
                MaintenancePhase::Started => {
                    self.maintenance = Some(MaintenanceJob {
                        kind: detail.clone().unwrap_or_else(|| "maintenance".to_owned()),
                        phase: "started".to_owned(),
                        done: *done,
                        total: *total,
                        finished: false,
                        failed: false,
                    });
                }
                MaintenancePhase::Progress => {
                    if let Some(job) = &mut self.maintenance {
                        job.done = *done;
                        job.total = *total;
                        if let Some(detail) = detail {
                            job.phase = detail.clone();
                        }
                    }
                    if let Some(job) = &mut self.installation_job
                        && job.kind == InstallationJobKind::Repair
                    {
                        job.done = *done;
                        job.total = *total;
                        if let Some(detail) = detail {
                            job.phase = detail.clone();
                        }
                    }
                }
                MaintenancePhase::Finished => {
                    if let Some(job) = &mut self.maintenance {
                        job.done = *done;
                        job.total = (*total).max(*done);
                        job.phase = "finished".to_owned();
                        job.finished = true;
                    }
                    if let Some(job) = &mut self.installation_job
                        && job.kind == InstallationJobKind::Repair
                    {
                        job.done = *done;
                        job.total = (*total).max(*done);
                        job.phase = "finished".to_owned();
                        job.running = false;
                    }
                    self.gc_view.busy = false;
                    self.backups.busy = false;
                    self.integrity.repairing = false;
                    refresh.storage = true;
                    refresh.backups = true;
                }
                MaintenancePhase::Failed => {
                    if let Some(job) = &mut self.maintenance {
                        job.phase = "failed".to_owned();
                        job.failed = true;
                    }
                    if let Some(job) = &mut self.installation_job
                        && job.kind == InstallationJobKind::Repair
                    {
                        job.phase = "failed".to_owned();
                        job.running = false;
                        job.failed = true;
                        job.error = detail.clone();
                    }
                    self.gc_view.busy = false;
                    self.backups.busy = false;
                    self.integrity.repairing = false;
                    if let Some(detail) = detail {
                        self.push_toast(detail.clone(), ToastTone::Warn);
                    }
                    refresh.storage = true;
                }
            },
            LauncherEvent::Metadata { .. } => {}
            LauncherEvent::Pack { event, .. } => match event {
                PackEventView::Started {
                    stage: PackStage::Install,
                    ..
                } => {
                    if let Some(install) = &mut self.pack_install {
                        install.running = true;
                        install.phase = "starting".to_owned();
                        install.detail = "preparing the install plan".to_owned();
                        install.progress = 0.0;
                    }
                }
                PackEventView::Progress {
                    stage: PackStage::Install,
                    phase,
                    done,
                    total,
                    detail,
                } => {
                    if let Some(install) = &mut self.pack_install {
                        install.running = true;
                        install.phase = phase.clone();
                        if let Some(detail) = detail {
                            install.detail = detail.clone();
                        }
                        install.progress = if *total > 0 {
                            (*done as f64 / *total as f64).clamp(0.0, 1.0) as f32
                        } else {
                            install.progress
                        };
                    }
                }
                PackEventView::Finished {
                    stage: PackStage::Install,
                    ..
                } => {
                    if let Some(install) = &mut self.pack_install {
                        install.running = false;
                        install.progress = 1.0;
                        install.phase = "finished".to_owned();
                    }
                    refresh.packs = true;
                    refresh.instances = true;
                }
                PackEventView::Cancelled {
                    stage: PackStage::Install,
                } => {
                    if let Some(install) = &mut self.pack_install {
                        install.running = false;
                        install.error = Some("The install was cancelled.".to_owned());
                    }
                }
                PackEventView::Progress {
                    stage: PackStage::Publish,
                    phase,
                    done,
                    total,
                    ..
                } => {
                    let draft = &mut self.pack_publish;
                    draft.phase = phase.clone();
                    draft.progress = if *total > 0 {
                        (*done as f64 / *total as f64).clamp(0.0, 1.0) as f32
                    } else {
                        0.0
                    };
                }
                PackEventView::Finished {
                    stage: PackStage::Publish,
                    ..
                } => {
                    let draft = &mut self.pack_publish;
                    draft.phase = "finished".to_owned();
                    draft.progress = 1.0;
                }
                PackEventView::Conflicts { count, paths, .. } => {
                    let preview: Vec<&str> = paths.iter().take(3).map(String::as_str).collect();
                    self.push_toast(
                        format!(
                            "{count} pack conflict(s) need a decision: {}",
                            preview.join(", ")
                        ),
                        ToastTone::Warn,
                    );
                }
                _ => {}
            },
            LauncherEvent::Diagnostics { level, message, .. } => {
                if matches!(level, launcher_api::DiagnosticLevel::Error) {
                    self.push_toast(message.clone(), ToastTone::Error);
                } else if matches!(level, launcher_api::DiagnosticLevel::Warning) {
                    self.push_toast(message.clone(), ToastTone::Warn);
                }
            }
            LauncherEvent::Error { error, .. } => {
                let tone = if error.code == ApiErrorCode::Offline {
                    ToastTone::Warn
                } else {
                    ToastTone::Error
                };
                self.push_toast(error_text_from_summary(error), tone);
                match error.code.category() {
                    launcher_api::ApiErrorCategory::Persistence
                    | launcher_api::ApiErrorCategory::Storage => refresh.instances = true,
                    _ => {}
                }
            }
        }
        refresh
    }

    /// Fold one installation event into the per-instance job.
    fn reduce_install_event(&mut self, event: &InstallEvent) {
        let Some(job) = &mut self.installation_job else {
            return;
        };
        let id = event.installation_id();
        let matches = job.installation.as_deref().is_none_or(|own| own == id)
            && match event {
                InstallEvent::Started { instance_id, .. } => {
                    job.instance.as_str() == instance_id.as_str()
                }
                _ => job.installation.as_deref() == Some(id),
            };
        if !matches {
            return;
        }
        match event {
            InstallEvent::Started { .. } => {
                job.installation = Some(id.to_owned());
                job.running = true;
                job.failed = false;
                job.error = None;
                job.phase = "planning".to_owned();
                job.detail = "resolving game and loader metadata".to_owned();
            }
            InstallEvent::PlanReady {
                generation,
                artifacts,
                ..
            } => {
                job.phase = "plan ready".to_owned();
                job.detail = format!("{artifacts} artifact(s) · generation {generation}");
            }
            InstallEvent::Resumed {
                completed_steps,
                total_steps,
                ..
            } => {
                job.running = true;
                job.phase = "resuming".to_owned();
                job.done = *completed_steps as u64;
                job.total = *total_steps as u64;
            }
            InstallEvent::StepStarted {
                ordinal,
                step,
                detail,
                ..
            } => {
                job.running = true;
                job.phase = step.clone();
                job.done = *ordinal;
                job.detail = detail.clone().unwrap_or_default();
            }
            InstallEvent::StepProgress {
                ordinal,
                step,
                progress,
                ..
            } => {
                job.running = true;
                job.phase = step.clone();
                job.done = progress.done;
                job.total = progress.total;
                job.detail = format!("step {}", ordinal + 1);
            }
            InstallEvent::StepCompleted {
                ordinal,
                step,
                skipped,
                ..
            } => {
                job.phase = step.clone();
                job.done = ordinal + 1;
                job.detail = if *skipped {
                    "already done".to_owned()
                } else {
                    "step finished".to_owned()
                };
            }
            InstallEvent::StepFailed { message, .. } => {
                job.failed = true;
                job.error = Some(message.clone());
            }
            InstallEvent::Cancelled {
                completed_steps,
                total_steps,
                ..
            } => {
                job.running = false;
                job.phase = "cancelled".to_owned();
                job.done = *completed_steps as u64;
                job.total = *total_steps as u64;
                job.error = Some("The installation was cancelled.".to_owned());
            }
            InstallEvent::Committed { files, bytes, .. } => {
                job.running = false;
                job.failed = false;
                job.phase = "committed".to_owned();
                job.detail = format!("{files} file(s) · {}", format_bytes(*bytes));
                job.done = *files;
                job.total = *files;
                job.error = None;
            }
            InstallEvent::Failed { message, .. } => {
                job.running = false;
                job.failed = true;
                job.phase = "failed".to_owned();
                job.error = Some(message.clone());
            }
            InstallEvent::Recovered { action, .. } => {
                job.phase = action.clone();
            }
        }
    }

    /// Merge a fetched snapshot.
    pub fn apply(&mut self, mut snapshot: Snapshot) {
        let processes = snapshot.processes.take().unwrap_or_default();
        if let Some(instances) = snapshot.instances {
            match instances {
                Ok(list) => {
                    self.errors.instances = None;
                    self.instances = list
                        .iter()
                        .map(|summary| instance_from_summary(summary, &processes))
                        .collect();
                }
                Err(error) => {
                    let text = error_text(&error);
                    let first = self.errors.instances.is_none();
                    self.errors.instances = Some(text.clone());
                    if first {
                        self.push_toast(text, tone_for(&error));
                    }
                }
            }
        }
        if let Some(detail) = snapshot.detail {
            match detail {
                Ok(manifest) => self.detail = Some(InstanceDetail::from_manifest(&manifest)),
                Err(error) => {
                    self.detail = None;
                    let text = error_text(&error);
                    let first = self.errors.instances.is_none();
                    self.errors.instances = Some(text.clone());
                    if first {
                        self.push_toast(text, tone_for(&error));
                    }
                }
            }
        }
        if let Some(installation) = snapshot.detail_installation {
            match installation {
                Ok(installation) => {
                    if let Some(detail) = &mut self.detail {
                        detail.installation = installation;
                    }
                }
                Err(error) => self.push_toast(error_text(&error), tone_for(&error)),
            }
        }
        if let Some(memory) = snapshot.detail_memory {
            match memory {
                Ok(Some(memory)) => {
                    if let Some(detail) = &mut self.detail {
                        detail.memory_min = memory.minimum;
                        detail.memory_max = memory.maximum;
                        detail.memory_override = true;
                    }
                }
                Ok(None) => {}
                Err(error) => self.push_toast(error_text(&error), tone_for(&error)),
            }
        }
        if let Some(downloads) = snapshot.downloads {
            self.errors.downloads = None;
            self.downloads = downloads.into_iter().map(Download::from_progress).collect();
        }
        if let Some(accounts) = snapshot.accounts {
            match accounts {
                Ok(list) => {
                    self.errors.accounts = None;
                    let license = self
                        .session
                        .as_ref()
                        .map(|session| session.license.as_str());
                    self.accounts = list
                        .iter()
                        .map(|info| Account::from_info(info, license))
                        .collect();
                }
                Err(error) => {
                    let text = error_text(&error);
                    let first = self.errors.accounts.is_none();
                    self.errors.accounts = Some(text.clone());
                    if first {
                        self.push_toast(text, tone_for(&error));
                    }
                }
            }
        }
        if let Some(session) = snapshot.session {
            match session {
                Ok(session) => self.session = session,
                Err(error) => self.push_toast(error_text(&error), tone_for(&error)),
            }
        }
        if let Some(versions) = snapshot.versions {
            match versions {
                Ok(list) => {
                    self.errors.versions = None;
                    let in_use: Vec<String> = self
                        .instances
                        .iter()
                        .map(|instance| instance.mc_version.clone())
                        .collect();
                    self.versions = list
                        .iter()
                        .map(|summary| {
                            GameVersion::from_summary(
                                summary,
                                in_use.iter().any(|game| game == summary.id.as_str()),
                            )
                        })
                        .collect();
                }
                Err(error) => {
                    let text = error_text(&error);
                    let first = self.errors.versions.is_none();
                    self.errors.versions = Some(text.clone());
                    if first {
                        self.push_toast(text, tone_for(&error));
                    }
                }
            }
        }
        if let Some(loaders) = snapshot.loaders {
            match loaders {
                Ok(list) => {
                    self.errors.versions = None;
                    self.loaders = list;
                }
                Err(error) => {
                    let text = error_text(&error);
                    let first = self.errors.versions.is_none();
                    self.errors.versions = Some(text.clone());
                    if first {
                        self.push_toast(text, tone_for(&error));
                    }
                }
            }
        }
        if let Some(runtimes) = snapshot.runtimes {
            match runtimes {
                Ok(list) => {
                    self.errors.runtimes = None;
                    self.runtimes = list;
                }
                Err(error) => {
                    let text = error_text(&error);
                    let first = self.errors.runtimes.is_none();
                    self.errors.runtimes = Some(text.clone());
                    if first {
                        self.push_toast(text, tone_for(&error));
                    }
                }
            }
        }
        if let Some(storage) = snapshot.storage {
            match storage {
                Ok(list) => {
                    self.errors.storage = None;
                    self.storage = list;
                }
                Err(error) => {
                    let text = error_text(&error);
                    let first = self.errors.storage.is_none();
                    self.errors.storage = Some(text.clone());
                    if first {
                        self.push_toast(text, tone_for(&error));
                    }
                }
            }
        }
        if let Some(packs) = snapshot.packs {
            match packs {
                Ok(list) => {
                    self.errors.packs = None;
                    let previous = std::mem::take(&mut self.packs);
                    self.packs = list
                        .iter()
                        .filter_map(installed_pack_from_manifest)
                        .map(|mut pack| {
                            pack.update = previous
                                .iter()
                                .find(|old| {
                                    old.instance_id == pack.instance_id
                                        && old.release == pack.release
                                })
                                .and_then(|old| old.update.clone());
                            pack
                        })
                        .collect();
                }
                Err(error) => {
                    let text = error_text(&error);
                    let first = self.errors.packs.is_none();
                    self.errors.packs = Some(text.clone());
                    if first {
                        self.push_toast(text, tone_for(&error));
                    }
                }
            }
        }
        if let Some(manifests) = snapshot.manifests {
            match manifests {
                Ok(list) => self.manifests = list,
                Err(error) => self.push_toast(error_text(&error), tone_for(&error)),
            }
        }
        if let Some(backups) = snapshot.backups {
            self.backups.loading = false;
            match backups {
                Ok(list) => {
                    self.backups.rows = list;
                    self.backups.error = None;
                }
                Err(error) => {
                    let text = error_text(&error);
                    self.backups.error = Some(text.clone());
                    self.push_toast(text, tone_for(&error));
                }
            }
        }
        if let Some(gc) = snapshot.gc {
            match gc {
                Ok(plan) => {
                    self.gc = Some(GcSummary::from_plan(&plan));
                    self.gc_view.plan = Some(plan);
                    self.gc_view.error = None;
                }
                Err(error) => {
                    self.gc_view.error = Some(error_text(&error));
                    self.push_toast(error_text(&error), tone_for(&error));
                }
            }
        }
    }

    /// Store an update review on the matching installed pack.
    pub fn set_pack_update(&mut self, instance_id: &str, update: PackUpdateRow) {
        if let Some(pack) = self
            .packs
            .iter_mut()
            .find(|pack| pack.instance_id == instance_id)
        {
            pack.update = Some(update);
        }
    }

    /// All version rows the versions screen shows (catalog + loader releases).
    pub fn version_rows(&self) -> Vec<&GameVersion> {
        self.versions.iter().chain(self.loaders.iter()).collect()
    }

    /// How many instances use a catalog row.
    pub fn version_users(&self, version: &GameVersion) -> usize {
        match &version.prefill {
            Some(prefill) if prefill.loader != Loader::Vanilla => {
                self.instances
                    .iter()
                    .filter(|instance| {
                        instance.loader == prefill.loader
                            && prefill.loader_version.as_deref().is_none_or(|pinned| {
                                instance.loader_version.as_deref() == Some(pinned)
                            })
                    })
                    .count()
            }
            Some(prefill) => self
                .instances
                .iter()
                .filter(|instance| instance.mc_version == prefill.game_version)
                .count(),
            None => 0,
        }
    }

    /// Instances pinned to one Minecraft version.
    pub fn instances_using_game(&self, game: &str) -> Vec<&Instance> {
        self.instances
            .iter()
            .filter(|instance| instance.mc_version == game)
            .collect()
    }

    /// Instances pinned to one loader release (any release when `version` is `None`).
    pub fn instances_using_loader(&self, loader: Loader, version: Option<&str>) -> Vec<&Instance> {
        self.instances
            .iter()
            .filter(|instance| instance.loader == loader)
            .filter(|instance| {
                version.is_none_or(|wanted| instance.loader_version.as_deref() == Some(wanted))
            })
            .collect()
    }

    /// Instances whose manifest asks for this Java major.
    pub fn java_used_by(&self, major: u32) -> usize {
        self.manifests
            .iter()
            .filter(|manifest| u32::from(manifest.runtime.java_major) == major)
            .count()
    }

    /// Instances that pin a strategy instead of following the launcher default.
    pub fn java_pinned_by(&self, major: u32) -> usize {
        self.manifests
            .iter()
            .filter(|manifest| u32::from(manifest.runtime.java_major) == major)
            .filter(|manifest| manifest.runtime.strategy.as_str() != "managed")
            .count()
    }

    /// Whether some registered runtime covers a major.
    pub fn has_java_major(&self, major: u32) -> bool {
        self.runtimes.iter().any(|runtime| runtime.major == major)
    }

    /// Visible log lines after the level and text filters.
    pub fn filtered_logs(&self) -> Vec<&str> {
        let needle = self.diagnostics.query.trim().to_lowercase();
        self.diagnostics
            .lines
            .iter()
            .map(String::as_str)
            .filter(|line| self.diagnostics.level.matches(line))
            .filter(|line| needle.is_empty() || line.to_lowercase().contains(&needle))
            .collect()
    }

    /// Instance rows needing an install or repair.
    pub fn attention_count(&self) -> usize {
        self.instances
            .iter()
            .filter(|instance| instance.health.needs_attention())
            .count()
    }
}

/// One snapshot fetch request.
#[derive(Default)]
pub struct Snapshot {
    pub instances: Option<Result<Vec<InstanceSummary>, ApiError>>,
    pub processes: Option<Vec<ProcessRecord>>,
    pub detail: Option<Result<InstanceManifest, ApiError>>,
    pub detail_installation: Option<Result<Option<InstallationInfo>, ApiError>>,
    pub detail_memory: Option<Result<Option<launcher_api::MemorySpec>, ApiError>>,
    pub downloads: Option<Vec<DownloadProgress>>,
    pub accounts: Option<Result<Vec<AccountInfo>, ApiError>>,
    pub session: Option<Result<Option<SessionInfo>, ApiError>>,
    pub versions: Option<Result<Vec<VersionSummary>, ApiError>>,
    pub loaders: Option<Result<Vec<GameVersion>, ApiError>>,
    pub runtimes: Option<Result<Vec<JavaRuntimeInfo>, ApiError>>,
    pub storage: Option<Result<Vec<StorageRootInfo>, ApiError>>,
    pub gc: Option<Result<GcPlan, ApiError>>,
    pub packs: Option<Result<Vec<InstanceManifest>, ApiError>>,
    pub manifests: Option<Result<Vec<InstanceManifest>, ApiError>>,
    pub backups: Option<Result<Vec<BackupInfo>, ApiError>>,
}

impl Snapshot {
    /// Fetch everything the mask asks for, sequentially on the client runtime.
    pub async fn load(
        client: &Arc<LauncherClient>,
        refresh: Refresh,
        selected: Option<String>,
    ) -> Self {
        let mut snapshot = Self::default();
        if refresh.instances {
            snapshot.processes = Some(client.processes());
            snapshot.instances = Some(client.list_instances().await);
        }
        if refresh.detail
            && let Some(id) = selected
        {
            snapshot.detail = Some(client.instance(id.clone()).await);
            snapshot.detail_installation = Some(client.latest_installation(id.clone()).await);
            snapshot.detail_memory = Some(client.instance_memory(id).await);
        }
        if refresh.downloads {
            snapshot.downloads = Some(client.downloads().await);
        }
        if refresh.accounts {
            snapshot.accounts = Some(client.accounts().await);
            snapshot.session = Some(client.active_session().await);
        }
        if refresh.versions {
            snapshot.versions = Some(client.minecraft_versions().await);
        }
        if refresh.loaders {
            snapshot.loaders = Some(build_loader_rows(client).await);
        }
        if refresh.runtimes {
            snapshot.runtimes = Some(client.java_runtimes().await);
        }
        if refresh.storage {
            snapshot.storage = Some(client.storage_roots().await);
        }
        if refresh.packs {
            snapshot.packs = Some(client.pack_manifests().await);
        }
        if refresh.manifests {
            snapshot.manifests = Some(client.manifests().await);
        }
        if refresh.backups {
            snapshot.backups = Some(client.backups(None).await);
        }
        snapshot
    }
}

// ---- helpers -------------------------------------------------------------

/// Toast tone used by the design-pass widget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastTone {
    Info,
    Success,
    Warn,
    Error,
}

/// Human text for a typed facade error, with the stable code kept visible.
pub fn error_text(error: &ApiError) -> String {
    if error.code == ApiErrorCode::Offline {
        return format!(
            "Offline mode is on — {} (turn it off in launcher.json to use the network)",
            error.message
        );
    }
    format!("[{}] {}", error.code.as_str(), error.message)
}

fn error_text_from_summary(error: &launcher_api::ApiErrorSummary) -> String {
    if error.code == ApiErrorCode::Offline {
        return format!("Offline mode is on — {}", error.message);
    }
    format!("[{}] {}", error.code.as_str(), error.message)
}

fn tone_for(error: &ApiError) -> ToastTone {
    match error.code {
        ApiErrorCode::Offline => ToastTone::Warn,
        _ => ToastTone::Error,
    }
}

fn installed_pack_from_manifest(manifest: &InstanceManifest) -> Option<InstalledPack> {
    let link = manifest.pack.as_ref()?;
    Some(InstalledPack {
        instance_id: manifest.id.to_string(),
        name: manifest.name.clone(),
        pack_id: link.id.clone(),
        release: link.release.clone(),
        channel: link.channel.clone(),
        mc_version: manifest.game.version.clone(),
        loader: Loader::from_id(&manifest.loader.id),
        update: None,
    })
}

fn instance_from_summary(summary: &InstanceSummary, processes: &[ProcessRecord]) -> Instance {
    let process = processes
        .iter()
        .find(|record| record.instance == summary.id && !record.state.is_exited())
        .map(|record| record.process_id);
    let hash = fnv1a(summary.id.as_str());
    Instance {
        id: summary.id.to_string(),
        name: summary.name.clone(),
        mc_version: summary.game_version.clone(),
        loader: Loader::from_id(&summary.loader.id),
        loader_version: summary.loader.version.clone(),
        health: InstanceHealth::from_state(summary.state),
        generation: summary.generation,
        last_played: summary
            .last_played_at
            .map(|value| relative_time(value.as_unix()))
            .unwrap_or_else(|| "never".to_owned()),
        updated: relative_time(summary.updated_at.as_unix()),
        process,
        accent: ACCENTS[(hash as usize) % ACCENTS.len()],
        variant: ((hash >> 8) % 4) as u8,
    }
}

const ACCENTS: [u32; 9] = [
    0x6fa84a, 0x4fc9c0, 0xc8794f, 0x4e9c8f, 0x7fb2d6, 0xd96f63, 0xdcb862, 0x8fbf6a, 0x8fa3b8,
];

fn fnv1a(value: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in value.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

async fn build_loader_rows(client: &Arc<LauncherClient>) -> Result<Vec<GameVersion>, ApiError> {
    let catalog = client.minecraft_versions().await?;
    let latest_release = catalog
        .iter()
        .find(|summary| summary.version_type == VersionType::Release)
        .map(|summary| summary.id.as_str().to_owned());
    let mut rows = Vec::new();
    let mut first_error: Option<ApiError> = None;
    for loader in [
        Loader::Fabric,
        Loader::Quilt,
        Loader::Forge,
        Loader::NeoForge,
    ] {
        match loader_row(client, loader, latest_release.as_deref()).await {
            Ok(Some(row)) => rows.push(row),
            Ok(None) => {}
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
    }
    match first_error {
        Some(error) if rows.is_empty() => Err(error),
        _ => Ok(rows),
    }
}

async fn loader_row(
    client: &Arc<LauncherClient>,
    loader: Loader,
    latest_release: Option<&str>,
) -> Result<Option<GameVersion>, ApiError> {
    let games = client.loader_game_versions(loader.to_id()).await?;
    let game = latest_release
        .filter(|candidate| games.iter().any(|value| value.as_str() == *candidate))
        .map(str::to_owned)
        .or_else(|| games.first().cloned());
    let Some(game) = game else {
        return Ok(None);
    };
    let versions: Vec<LoaderVersionInfo> =
        client.loader_versions(loader.to_id(), game.clone()).await?;
    let newest = if matches!(loader, Loader::Forge | Loader::NeoForge) {
        versions.last()
    } else {
        versions.first()
    };
    let Some(newest) = newest else {
        return Ok(None);
    };
    Ok(Some(GameVersion {
        id: format!("loader-{}", loader.slug()),
        name: format!("{} {}", loader.label(), newest.version),
        channel: VersionChannel::Loader,
        released: format!("for {game}"),
        installed: false,
        prefill: Some(VersionPrefill {
            game_version: game,
            loader,
            loader_version: Some(newest.version.clone()),
        }),
    }))
}

pub(crate) fn relative_time(unix: i64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(unix);
    let delta = now.saturating_sub(unix);
    if delta < 60 {
        "just now".to_owned()
    } else if delta < 3_600 {
        format!("{}m ago", delta / 60)
    } else if delta < 86_400 {
        format!("{}h ago", delta / 3_600)
    } else if delta < 2_592_000 {
        format!("{}d ago", delta / 86_400)
    } else {
        "long ago".to_owned()
    }
}

fn rfc3339_to_relative(unix: i64) -> String {
    relative_time(unix)
}

/// Relative age for a Unix timestamp.
pub fn relative_unix(unix: i64) -> String {
    relative_time(unix)
}

/// "12.4 MB" without pulling a formatting crate into the ui.
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Memory spec used when the ui launches with a heap override.
pub fn memory_spec(mib: u32) -> MemorySpec {
    MemorySpec::new(mib, mib)
}

/// Game channel from a catalog row, defaulting to release.
pub fn channel_for(game_version: &str, versions: &[GameVersion]) -> GameChannel {
    versions
        .iter()
        .find(|row| row.channel != VersionChannel::Loader && row.name == game_version)
        .map(|row| match row.channel {
            VersionChannel::Snapshot => GameChannel::Snapshot,
            VersionChannel::Legacy => GameChannel::OldBeta,
            _ => GameChannel::Release,
        })
        .unwrap_or(GameChannel::Release)
}
