//! app state and the small amount of behaviour the mock actually has.
//!
//! all real work goes through [`LauncherService`]; this module only decides
//! what the user sees and which service call to make. keep it that way —
//! the day git/process spawning lands, it goes in `service.rs`.

use std::sync::Arc;
use std::time::Duration;

use gpui::{Context, Keystroke, Pixels, Point, Window};
use minecraft_auth::DeviceCodePrompt;
use uuid::Uuid;

use crate::auth::{self, AuthRuntime};
use crate::icons;
use crate::service::{
    Account, Download, DownloadState, GameVersion, Instance, LauncherService, MockService, Modpack,
    NewInstanceDraft, VersionChannel,
};
use crate::theme;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nav {
    Instances,
    Repositories,
    Downloads,
    Modpacks,
    Versions,
    Accounts,
    Settings,
}

impl Nav {
    pub const LIBRARY: [Nav; 3] = [Nav::Instances, Nav::Repositories, Nav::Downloads];
    pub const MANAGE: [Nav; 3] = [Nav::Modpacks, Nav::Versions, Nav::Accounts];

    pub fn label(self) -> &'static str {
        match self {
            Nav::Instances => "Instances",
            Nav::Repositories => "Repositories",
            Nav::Downloads => "Downloads",
            Nav::Modpacks => "Modpacks",
            Nav::Versions => "Versions",
            Nav::Accounts => "Accounts",
            Nav::Settings => "Settings",
        }
    }

    pub fn icon(self) -> &'static [u8] {
        match self {
            Nav::Instances => icons::GRID,
            Nav::Repositories => icons::FORK,
            Nav::Downloads => icons::DOWNLOAD,
            Nav::Modpacks => icons::LAYERS,
            Nav::Versions => icons::CUBE,
            Nav::Accounts => icons::USER,
            Nav::Settings => icons::SETTINGS,
        }
    }

    pub fn blurb(self) -> &'static str {
        match self {
            Nav::Instances => "Your Minecraft environments.",
            Nav::Repositories => "Branches, remotes and sync state for every instance.",
            Nav::Downloads => "Mods, resource packs and shaders pulled from the web.",
            Nav::Modpacks => "Curated packs assembled from a repository.",
            Nav::Versions => "Installed game and loader versions.",
            Nav::Accounts => "Microsoft accounts and offline profiles.",
            Nav::Settings => "How Clyro launches, syncs and stores your library.",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewMode {
    Grid,
    List,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    None,
    Search,
    Modal(Field),
    Account,
    ClientId,
}

/// the microsoft device-code dialog has two moments: "asking microsoft" and
/// "here is the code, go type it".
#[derive(Clone, Debug)]
pub enum MsLogin {
    Starting,
    Prompt(DeviceCodePrompt),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadFilter {
    All,
    Active,
    Finished,
}

impl DownloadFilter {
    pub fn label(self) -> &'static str {
        match self {
            DownloadFilter::All => "All",
            DownloadFilter::Active => "Active",
            DownloadFilter::Finished => "Finished",
        }
    }

    pub fn matches(self, state: DownloadState) -> bool {
        match self {
            DownloadFilter::All => true,
            DownloadFilter::Active => matches!(
                state,
                DownloadState::Active | DownloadState::Queued | DownloadState::Paused
            ),
            DownloadFilter::Finished => {
                matches!(state, DownloadState::Done | DownloadState::Failed)
            }
        }
    }
}

/// user preferences that actually change behaviour, not just decoration.
pub struct Settings {
    pub memory_mb: u32,
    pub sync_before_launch: bool,
    pub compact_cards: bool,
    pub java_path: String,
    pub microsoft_client_id: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            memory_mb: 4096,
            sync_before_launch: true,
            compact_cards: false,
            java_path: "C:\\Program Files\\Eclipse Adoptium\\jdk-21\\bin\\javaw.exe".into(),
            microsoft_client_id: String::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Repo,
    Name,
    Branch,
}

impl Field {
    fn next(self) -> Field {
        match self {
            Field::Repo => Field::Name,
            Field::Name => Field::Branch,
            Field::Branch => Field::Repo,
        }
    }

    /// the edit dialog only has name and branch.
    fn next_edit(self) -> Field {
        match self {
            Field::Branch => Field::Name,
            _ => Field::Branch,
        }
    }
}

/// name/branch editor for an existing instance.
#[derive(Clone, Debug)]
pub struct EditForm {
    pub id: String,
    pub name: String,
    pub branch: String,
    pub error: Option<String>,
}

impl EditForm {
    pub fn text_mut(&mut self, field: Field) -> &mut String {
        match field {
            Field::Branch => &mut self.branch,
            _ => &mut self.name,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Github,
    Import,
    Vanilla,
    Modrinth,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Source::Github => "GitHub",
            Source::Import => "Import",
            Source::Vanilla => "Vanilla",
            Source::Modrinth => "Modrinth",
        }
    }
}

#[derive(Clone, Debug)]
pub struct NewInstanceForm {
    pub repo: String,
    pub name: String,
    pub branch: String,
    pub source: Source,
    pub field: Field,
    pub error: Option<String>,
}

impl NewInstanceForm {
    fn new() -> Self {
        Self {
            repo: String::new(),
            name: String::new(),
            branch: "main".into(),
            source: Source::Github,
            field: Field::Repo,
            error: None,
        }
    }

    pub fn text_mut(&mut self, field: Field) -> &mut String {
        match field {
            Field::Repo => &mut self.repo,
            Field::Name => &mut self.name,
            Field::Branch => &mut self.branch,
        }
    }

    pub fn text(&self, field: Field) -> &str {
        match field {
            Field::Repo => &self.repo,
            Field::Name => &self.name,
            Field::Branch => &self.branch,
        }
    }

    pub fn placeholder(field: Field) -> &'static str {
        match field {
            Field::Repo => "https://github.com/user/minecraft-instance",
            Field::Name => "Forge Survival",
            Field::Branch => "main",
        }
    }

    pub fn label(field: Field) -> &'static str {
        match field {
            Field::Repo => "Repository URL",
            Field::Name => "Instance name",
            Field::Branch => "Branch",
        }
    }

    pub fn can_submit(&self) -> bool {
        self.source == Source::Github && !self.repo.trim().is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastTone {
    Info,
    Success,
    Warn,
    Error,
}

impl ToastTone {
    pub fn color(self) -> gpui::Rgba {
        match self {
            ToastTone::Info => theme::sky(),
            ToastTone::Success => theme::moss(),
            ToastTone::Warn => theme::gold(),
            ToastTone::Error => theme::danger(),
        }
    }
}

pub struct Toast {
    pub text: String,
    pub tone: ToastTone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BusyKind {
    Launch,
    Sync,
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
    service: Box<dyn LauncherService>,
    pub nav: Nav,
    pub view: ViewMode,
    pub filter: Option<crate::service::Loader>,
    pub filter_open: bool,
    pub filter_at: Point<Pixels>,
    pub search: String,
    pub focus: Focus,
    pub selected: Option<String>,
    pub details_open: bool,
    pub modal: Option<NewInstanceForm>,
    pub edit: Option<EditForm>,
    pub menu: Option<ContextMenu>,
    pub toast: Option<Toast>,
    pub busy: Option<Busy>,
    pub caret_on: bool,
    pub settings: Settings,
    pub download_filter: DownloadFilter,
    pub version_filter: Option<VersionChannel>,
    pub account_form: bool,
    pub account_draft: String,
    pub ms_login: Option<MsLogin>,
    auth: Option<Arc<AuthRuntime>>,
    account_list: Vec<Account>,
    toast_seq: u64,
}

impl LauncherApp {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let client_id = auth::load_client_id();
        let mut auth_error = None;
        let auth = match AuthRuntime::new(client_id.clone()) {
            Ok(runtime) => Some(Arc::new(runtime)),
            Err(err) => {
                auth_error = Some(err);
                None
            }
        };
        let account_list = auth
            .as_ref()
            .and_then(|auth| auth.load_snapshot().ok())
            .unwrap_or_default();

        let mut this = Self {
            service: Box::new(MockService::new()),
            nav: Nav::Instances,
            view: ViewMode::Grid,
            filter: None,
            filter_open: false,
            filter_at: Point::default(),
            search: String::new(),
            focus: Focus::None,
            selected: Some("forge-survival".into()),
            details_open: true,
            modal: None,
            edit: None,
            menu: None,
            toast: None,
            busy: None,
            caret_on: true,
            settings: Settings {
                microsoft_client_id: client_id.unwrap_or_default(),
                ..Settings::default()
            },
            download_filter: DownloadFilter::All,
            version_filter: None,
            account_form: false,
            account_draft: String::new(),
            ms_login: None,
            auth,
            account_list,
            toast_seq: 0,
        };
        this.show_toast(
            "2 instances need a sync before launch",
            ToastTone::Info,
            window,
            cx,
        );
        if let Some(err) = auth_error {
            this.show_toast(
                format!("Account storage is unavailable: {err}"),
                ToastTone::Error,
                window,
                cx,
            );
        }
        this.start_caret_blink(window, cx);
        this.start_download_ticker(window, cx);
        this
    }

    fn start_caret_blink(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(530))
                    .await;
                if this
                    .update_in(cx, |this, _window, cx| {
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

    fn start_download_ticker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(850))
                    .await;
                if this
                    .update_in(cx, |this, _window, cx| {
                        let finished = this.service.advance_downloads();
                        if !finished.is_empty() || this.nav == Nav::Downloads {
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

    // ---- data views -------------------------------------------------------

    pub fn instances(&self) -> &[Instance] {
        self.service.instances()
    }

    pub fn service_instance(&self, id: &str) -> Option<&Instance> {
        self.service.instance(id)
    }

    pub fn selected_instance(&self) -> Option<&Instance> {
        self.selected
            .as_deref()
            .and_then(|id| self.service.instance(id))
    }

    pub fn downloads(&self) -> &[Download] {
        self.service.downloads()
    }

    pub fn modpacks(&self) -> &[Modpack] {
        self.service.modpacks()
    }

    pub fn versions(&self) -> &[GameVersion] {
        self.service.versions()
    }

    pub fn accounts(&self) -> &[Account] {
        &self.account_list
    }

    pub fn active_account(&self) -> Option<&Account> {
        self.accounts().iter().find(|a| a.active)
    }

    pub fn has_microsoft(&self) -> bool {
        self.auth
            .as_ref()
            .map(|auth| auth.has_microsoft())
            .unwrap_or(false)
    }

    pub fn data_folder(&self) -> std::path::PathBuf {
        auth::data_dir()
    }

    pub fn pack_installed(&self, pack: &Modpack) -> bool {
        self.instances().iter().any(|i| i.repo == pack.repo)
    }

    pub fn version_users(&self, version: &GameVersion) -> usize {
        match version.channel {
            VersionChannel::Loader => {
                let number = version.name.split(' ').nth(1).unwrap_or("");
                self.instances()
                    .iter()
                    .filter(|i| i.loader_version == number)
                    .count()
            }
            _ => self
                .instances()
                .iter()
                .filter(|i| i.mc_version == version.name)
                .count(),
        }
    }

    pub fn filtered(&self) -> Vec<&Instance> {
        let needle = self.search.trim().to_lowercase();
        self.instances()
            .iter()
            .filter(|inst| {
                if let Some(loader) = self.filter {
                    if inst.loader != loader {
                        return false;
                    }
                }
                if needle.is_empty() {
                    return true;
                }
                let haystack = format!(
                    "{} {} {} {} {}",
                    inst.name,
                    inst.repo,
                    inst.loader.label(),
                    inst.mc_version,
                    inst.branch
                )
                .to_lowercase();
                haystack.contains(&needle)
            })
            .collect()
    }

    pub fn needs_sync(&self) -> usize {
        self.instances()
            .iter()
            .filter(|i| i.sync.needs_attention())
            .count()
    }

    pub fn is_busy(&self, id: &str, kind: BusyKind) -> bool {
        self.busy
            .as_ref()
            .map(|b| b.id == id && b.kind == kind)
            .unwrap_or(false)
    }

    pub fn any_busy(&self, id: &str) -> bool {
        self.busy.as_ref().map(|b| b.id == id).unwrap_or(false)
    }

    // ---- actions ----------------------------------------------------------

    pub fn select(&mut self, id: &str, cx: &mut Context<Self>) {
        self.selected = Some(id.to_string());
        self.details_open = true;
        self.menu = None;
        cx.notify();
    }

    pub fn set_nav(&mut self, nav: Nav, cx: &mut Context<Self>) {
        self.nav = nav;
        self.filter_open = false;
        self.focus = Focus::None;
        self.account_form = false;
        self.menu = None;
        cx.notify();
    }

    pub fn set_view(&mut self, view: ViewMode, cx: &mut Context<Self>) {
        self.view = view;
        cx.notify();
    }

    pub fn set_filter(&mut self, filter: Option<crate::service::Loader>, cx: &mut Context<Self>) {
        self.filter = filter;
        self.filter_open = false;
        cx.notify();
    }

    pub fn open_modal(&mut self, cx: &mut Context<Self>) {
        self.modal = Some(NewInstanceForm::new());
        self.edit = None;
        self.focus = Focus::Modal(Field::Repo);
        self.menu = None;
        cx.notify();
    }

    pub fn open_edit(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(inst) = self.service_instance(&id) else {
            return;
        };
        self.edit = Some(EditForm {
            id: id.clone(),
            name: inst.name.clone(),
            branch: inst.branch.clone(),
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

    pub fn submit_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = self.edit.clone() else {
            return;
        };
        match self
            .service
            .update_instance(&form.id, form.name.clone(), form.branch.clone())
        {
            Ok(()) => {
                self.edit = None;
                self.focus = Focus::None;
                self.show_toast(
                    format!("Saved {}", form.name.trim()),
                    ToastTone::Success,
                    window,
                    cx,
                );
            }
            Err(err) => {
                if let Some(edit) = &mut self.edit {
                    edit.error = Some(err);
                }
                cx.notify();
            }
        }
    }

    pub fn close_modal(&mut self, cx: &mut Context<Self>) {
        self.modal = None;
        self.focus = Focus::None;
        cx.notify();
    }

    pub fn clear_search(&mut self, cx: &mut Context<Self>) {
        self.search.clear();
        cx.notify();
    }

    pub fn show_toast(
        &mut self,
        text: impl Into<String>,
        tone: ToastTone,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toast_seq += 1;
        let seq = self.toast_seq;
        self.toast = Some(Toast {
            text: text.into(),
            tone,
        });
        cx.notify();

        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(3400))
                .await;
            let _ = this.update_in(cx, |this, _window, cx| {
                if this.toast_seq == seq {
                    this.toast = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn launch(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.any_busy(&id) {
            return;
        }
        let needs_sync = self
            .service_instance(&id)
            .map(|i| i.sync.needs_attention())
            .unwrap_or(false);
        let sync_first = needs_sync && self.settings.sync_before_launch;
        self.busy = Some(Busy {
            id: id.clone(),
            kind: if sync_first {
                BusyKind::Sync
            } else {
                BusyKind::Launch
            },
        });
        self.menu = None;
        cx.notify();

        let memory = self.settings.memory_mb;
        let heap = if memory % 1024 == 0 {
            format!("{} GB", memory / 1024)
        } else {
            format!("{} MB", memory)
        };
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(if sync_first { 1150 } else { 750 }))
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = None;
                let mut note = String::new();
                if sync_first {
                    if let Ok(n) = this.service.sync(&id) {
                        if n > 0 {
                            note = format!("synced {n} commit{} · ", if n == 1 { "" } else { "s" });
                        }
                    }
                }
                match this.service.launch(&id) {
                    Ok(line) => this.show_toast(
                        format!("Launching {line} · {note}{heap} heap"),
                        ToastTone::Success,
                        window,
                        cx,
                    ),
                    Err(err) => this.show_toast(err, ToastTone::Error, window, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn sync(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.any_busy(&id) {
            return;
        }
        self.busy = Some(Busy {
            id: id.clone(),
            kind: BusyKind::Sync,
        });
        self.menu = None;
        cx.notify();

        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(950))
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = None;
                match this.service.sync(&id) {
                    Ok(0) => this.show_toast(
                        "Already up to date — nothing to pull",
                        ToastTone::Info,
                        window,
                        cx,
                    ),
                    Ok(n) => this.show_toast(
                        format!(
                            "Pulled {n} commit{} and rebuilt the instance",
                            if n == 1 { "" } else { "s" }
                        ),
                        ToastTone::Success,
                        window,
                        cx,
                    ),
                    Err(err) => this.show_toast(err, ToastTone::Error, window, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn open_folder(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        match self.service.open_folder(&id) {
            Ok(path) => self.show_toast(
                format!("Opening {}", path.display()),
                ToastTone::Info,
                window,
                cx,
            ),
            Err(err) => self.show_toast(err, ToastTone::Error, window, cx),
        }
    }

    pub fn open_repo(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        match self.service.open_repo(&id) {
            Ok(url) => self.show_toast(format!("Opening {url}"), ToastTone::Info, window, cx),
            Err(err) => self.show_toast(err, ToastTone::Error, window, cx),
        }
    }

    // ---- repositories -----------------------------------------------------

    pub fn fetch_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ids: Vec<String> = self
            .instances()
            .iter()
            .filter(|i| i.sync.needs_attention())
            .map(|i| i.id.clone())
            .collect();
        if ids.is_empty() {
            self.show_toast(
                "Every repository is already up to date",
                ToastTone::Info,
                window,
                cx,
            );
            return;
        }
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(900))
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                let mut commits = 0;
                let mut repos = 0;
                for id in &ids {
                    if let Ok(n) = this.service.sync(id) {
                        commits += n;
                        repos += 1;
                    }
                }
                this.show_toast(
                    format!(
                        "Fetched {repos} repositor{} · {commits} commit{} pulled",
                        if repos == 1 { "y" } else { "ies" },
                        if commits == 1 { "" } else { "s" }
                    ),
                    ToastTone::Success,
                    window,
                    cx,
                );
                cx.notify();
            });
        })
        .detach();
    }

    // ---- downloads --------------------------------------------------------

    pub fn set_download_filter(&mut self, filter: DownloadFilter, cx: &mut Context<Self>) {
        self.download_filter = filter;
        cx.notify();
    }

    pub fn download_toggle(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let name = self
            .downloads()
            .iter()
            .find(|d| d.id == id)
            .map(|d| d.name.clone())
            .unwrap_or_default();
        match self.service.toggle_download(&id) {
            Ok(state) => self.show_toast(
                format!("{name} · {}", state.label()),
                ToastTone::Info,
                window,
                cx,
            ),
            Err(err) => self.show_toast(err, ToastTone::Warn, window, cx),
        }
        cx.notify();
    }

    pub fn download_retry(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let name = self
            .downloads()
            .iter()
            .find(|d| d.id == id)
            .map(|d| d.name.clone())
            .unwrap_or_default();
        match self.service.retry_download(&id) {
            Ok(()) => self.show_toast(format!("Queued {name} again"), ToastTone::Info, window, cx),
            Err(err) => self.show_toast(err, ToastTone::Warn, window, cx),
        }
        cx.notify();
    }

    pub fn download_remove(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let name = self
            .downloads()
            .iter()
            .find(|d| d.id == id)
            .map(|d| d.name.clone())
            .unwrap_or_default();
        match self.service.remove_download(&id) {
            Ok(()) => self.show_toast(format!("Cancelled {name}"), ToastTone::Info, window, cx),
            Err(err) => self.show_toast(err, ToastTone::Warn, window, cx),
        }
        cx.notify();
    }

    pub fn clear_finished(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let n = self.service.clear_finished_downloads();
        if n == 0 {
            self.show_toast(
                "Nothing has finished downloading yet",
                ToastTone::Info,
                window,
                cx,
            );
        } else {
            self.show_toast(
                format!(
                    "Cleared {n} finished download{}",
                    if n == 1 { "" } else { "s" }
                ),
                ToastTone::Success,
                window,
                cx,
            );
        }
        cx.notify();
    }

    // ---- modpacks ---------------------------------------------------------

    pub fn install_pack(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let name = self
            .modpacks()
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.name.clone())
            .unwrap_or_default();
        match self.service.install_modpack(&id) {
            Ok(new_id) => {
                self.selected = Some(new_id);
                self.nav = Nav::Instances;
                self.details_open = true;
                self.show_toast(
                    format!("{name} installed · first sync queued"),
                    ToastTone::Success,
                    window,
                    cx,
                );
            }
            Err(err) => self.show_toast(err, ToastTone::Warn, window, cx),
        }
        cx.notify();
    }

    // ---- versions ---------------------------------------------------------

    pub fn set_version_filter(&mut self, filter: Option<VersionChannel>, cx: &mut Context<Self>) {
        self.version_filter = filter;
        cx.notify();
    }

    pub fn toggle_version(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let name = self
            .versions()
            .iter()
            .find(|v| v.id == id)
            .map(|v| v.name.clone())
            .unwrap_or_default();
        match self.service.toggle_version(&id) {
            Ok(true) => {
                self.show_toast(format!("{name} installed"), ToastTone::Success, window, cx)
            }
            Ok(false) => self.show_toast(format!("{name} removed"), ToastTone::Info, window, cx),
            Err(err) => self.show_toast(err, ToastTone::Warn, window, cx),
        }
        cx.notify();
    }

    // ---- accounts ---------------------------------------------------------

    pub fn use_account(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(auth) = self.auth.clone() else {
            self.show_toast(
                "Account storage is unavailable",
                ToastTone::Error,
                window,
                cx,
            );
            return;
        };
        let Ok(uuid) = Uuid::parse_str(&id) else {
            self.show_toast("Unknown account id", ToastTone::Error, window, cx);
            return;
        };
        let name = self
            .accounts()
            .iter()
            .find(|a| a.id == id)
            .map(|a| a.name.clone())
            .unwrap_or_default();

        cx.spawn_in(window, async move |this, cx| {
            let result = auth.task_set_active(Some(uuid)).await;
            let snapshot = auth.task_accounts().await;
            let _ = this.update_in(cx, |this, window, cx| {
                if let Ok(Ok(list)) = snapshot {
                    this.account_list = list;
                }
                match result {
                    Ok(Ok(())) => this.show_toast(
                        format!("Now playing as {name}"),
                        ToastTone::Success,
                        window,
                        cx,
                    ),
                    Ok(Err(err)) => {
                        this.show_toast(auth::error_text(&err), ToastTone::Error, window, cx)
                    }
                    Err(err) => this.show_toast(
                        format!("Account task failed: {err}"),
                        ToastTone::Error,
                        window,
                        cx,
                    ),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn remove_account(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(auth) = self.auth.clone() else {
            self.show_toast(
                "Account storage is unavailable",
                ToastTone::Error,
                window,
                cx,
            );
            return;
        };
        let Ok(uuid) = Uuid::parse_str(&id) else {
            self.show_toast("Unknown account id", ToastTone::Error, window, cx);
            return;
        };
        let name = self
            .accounts()
            .iter()
            .find(|a| a.id == id)
            .map(|a| a.name.clone())
            .unwrap_or_default();

        cx.spawn_in(window, async move |this, cx| {
            let result = auth.task_remove(uuid).await;
            let snapshot = auth.task_accounts().await;
            let _ = this.update_in(cx, |this, window, cx| {
                if let Ok(Ok(list)) = snapshot {
                    this.account_list = list;
                }
                match result {
                    Ok(Ok(())) => {
                        this.show_toast(format!("Removed {name}"), ToastTone::Info, window, cx)
                    }
                    Ok(Err(err)) => {
                        this.show_toast(auth::error_text(&err), ToastTone::Error, window, cx)
                    }
                    Err(err) => this.show_toast(
                        format!("Account task failed: {err}"),
                        ToastTone::Error,
                        window,
                        cx,
                    ),
                }
                cx.notify();
            });
        })
        .detach();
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
        let name = self.account_draft.trim().to_string();
        let Some(auth) = self.auth.clone() else {
            self.show_toast(
                "Account storage is unavailable",
                ToastTone::Error,
                window,
                cx,
            );
            return;
        };
        self.account_form = false;
        self.account_draft.clear();
        self.focus = Focus::None;
        cx.notify();

        cx.spawn_in(window, async move |this, cx| {
            let result = auth.task_add_offline(name).await;
            if let Ok(Ok(account)) = &result {
                let _ = auth.task_set_active(Some(account.id)).await;
            }
            let snapshot = auth.task_accounts().await;
            let _ = this.update_in(cx, |this, window, cx| {
                if let Ok(Ok(list)) = snapshot {
                    this.account_list = list;
                }
                match result {
                    Ok(Ok(account)) => this.show_toast(
                        format!("Offline profile {} added", account.profile.username),
                        ToastTone::Success,
                        window,
                        cx,
                    ),
                    Ok(Err(err)) => {
                        this.show_toast(auth::error_text(&err), ToastTone::Warn, window, cx)
                    }
                    Err(err) => this.show_toast(
                        format!("Account task failed: {err}"),
                        ToastTone::Error,
                        window,
                        cx,
                    ),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// full microsoft device-code login. the modal shows the code as soon as
    /// microsoft answers; sign-in itself happens in the browser.
    pub fn start_microsoft_login(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(auth) = self.auth.clone() else {
            self.show_toast(
                "Account storage is unavailable",
                ToastTone::Error,
                window,
                cx,
            );
            return;
        };
        if !auth.has_microsoft() {
            self.show_toast(
                "Microsoft sign-in needs a client ID — add it in Settings",
                ToastTone::Warn,
                window,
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

        let (prompt_tx, prompt_rx) = tokio::sync::oneshot::channel();
        let handle = auth.task_add_microsoft(prompt_tx);
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(prompt) = prompt_rx.await {
                let _ = this.update_in(cx, |this, _window, cx| {
                    this.ms_login = Some(MsLogin::Prompt(prompt));
                    cx.notify();
                });
            }

            let result = handle.await;
            if let Ok(Ok(account)) = &result {
                let _ = auth.task_set_active(Some(account.id)).await;
            }
            let snapshot = auth.task_accounts().await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.ms_login = None;
                if let Ok(Ok(list)) = snapshot {
                    this.account_list = list;
                }
                match result {
                    Ok(Ok(account)) => this.show_toast(
                        format!("Signed in as {}", account.profile.username),
                        ToastTone::Success,
                        window,
                        cx,
                    ),
                    Ok(Err(err)) => {
                        this.show_toast(auth::error_text(&err), ToastTone::Error, window, cx)
                    }
                    Err(err) => this.show_toast(
                        format!("Microsoft sign-in failed: {err}"),
                        ToastTone::Error,
                        window,
                        cx,
                    ),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn save_client_id(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let client_id = self.settings.microsoft_client_id.trim().to_string();
        if client_id.is_empty() {
            self.show_toast(
                "Paste a Microsoft client ID first",
                ToastTone::Warn,
                window,
                cx,
            );
            return;
        }
        if let Err(err) = auth::save_client_id(&client_id) {
            self.show_toast(err, ToastTone::Error, window, cx);
            return;
        }

        match AuthRuntime::new(Some(client_id)) {
            Ok(runtime) => {
                let runtime = Arc::new(runtime);
                let snapshot = runtime.load_snapshot();
                self.auth = Some(runtime);
                self.focus = Focus::None;
                match snapshot {
                    Ok(list) => {
                        self.account_list = list;
                        self.show_toast(
                            "Microsoft client ID saved",
                            ToastTone::Success,
                            window,
                            cx,
                        );
                    }
                    Err(err) => self.show_toast(err, ToastTone::Warn, window, cx),
                }
            }
            Err(err) => self.show_toast(err, ToastTone::Error, window, cx),
        }
        cx.notify();
    }

    // ---- settings ---------------------------------------------------------

    pub fn set_memory(&mut self, memory_mb: u32, cx: &mut Context<Self>) {
        self.settings.memory_mb = memory_mb.clamp(1024, 16384);
        cx.notify();
    }

    pub fn toggle_sync_before_launch(&mut self, cx: &mut Context<Self>) {
        self.settings.sync_before_launch = !self.settings.sync_before_launch;
        cx.notify();
    }

    pub fn toggle_compact_cards(&mut self, cx: &mut Context<Self>) {
        self.settings.compact_cards = !self.settings.compact_cards;
        cx.notify();
    }

    pub fn refresh_catalog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let packs = self.modpacks().len();
        self.show_toast(
            format!("Catalog is up to date · {packs} packs"),
            ToastTone::Info,
            window,
            cx,
        );
    }

    pub fn check_updates(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_toast(
            "You are on the latest release · Minecraft 1.21.4",
            ToastTone::Info,
            window,
            cx,
        );
    }

    pub fn open_data_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = self.service.data_folder();
        self.show_toast(
            format!("Opening {}", path.display()),
            ToastTone::Info,
            window,
            cx,
        );
    }

    pub fn reset_library(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.service.reset();
        self.selected = Some("forge-survival".into());
        self.nav = Nav::Instances;
        self.show_toast(
            "Library reset to the sample data",
            ToastTone::Warn,
            window,
            cx,
        );
        cx.notify();
    }

    pub fn submit_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = self.modal.clone() else {
            return;
        };
        if form.source != Source::Github {
            self.show_toast(
                "Only GitHub repositories are wired in this build",
                ToastTone::Warn,
                window,
                cx,
            );
            return;
        }
        if form.repo.trim().is_empty() {
            if let Some(modal) = &mut self.modal {
                modal.error = Some("Paste a repository URL to continue".into());
            }
            cx.notify();
            return;
        }

        let draft = NewInstanceDraft {
            repo_url: form.repo.trim().to_string(),
            name: form.name.trim().to_string(),
            branch: form.branch.trim().to_string(),
        };
        match self.service.create(draft) {
            Ok(id) => {
                self.selected = Some(id.clone());
                self.details_open = true;
                self.modal = None;
                self.focus = Focus::None;
                self.nav = Nav::Instances;
                self.show_toast(
                    "Instance cloned — ready for a first sync",
                    ToastTone::Success,
                    window,
                    cx,
                );
            }
            Err(err) => {
                if let Some(modal) = &mut self.modal {
                    modal.error = Some(err);
                }
                cx.notify();
            }
        }
    }

    pub fn open_context_menu(&mut self, id: String, at: Point<Pixels>, cx: &mut Context<Self>) {
        self.selected = Some(id.clone());
        self.details_open = true;
        self.filter_open = false;
        self.menu = Some(ContextMenu { instance: id, at });
        cx.notify();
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
            "tab" => {
                let field = match self.focus {
                    Focus::Modal(field) => field.next_edit(),
                    _ => Field::Name,
                };
                self.focus = Focus::Modal(field);
                cx.notify();
                return;
            }
            "backspace" => {
                if let Focus::Modal(field) = self.focus {
                    if let Some(edit) = &mut self.edit {
                        edit.text_mut(field).pop();
                        edit.error = None;
                    }
                    cx.notify();
                }
                return;
            }
            _ => {}
        }

        if let Some(ch) = &event.key_char {
            if !event.modifiers.control && !event.modifiers.alt {
                if let Focus::Modal(field) = self.focus {
                    if let Some(edit) = &mut self.edit {
                        edit.text_mut(field).push_str(ch);
                        edit.error = None;
                    }
                    cx.notify();
                }
            }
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
                if self.modal.is_some() {
                    self.close_modal(cx);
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
                if self.modal.is_some() {
                    self.submit_modal(window, cx);
                } else if self.focus == Focus::Account {
                    self.submit_account(window, cx);
                } else if self.focus == Focus::ClientId {
                    self.save_client_id(window, cx);
                } else if self.focus == Focus::Search {
                    self.focus = Focus::None;
                    cx.notify();
                }
                return;
            }
            "tab" if self.modal.is_some() => {
                let field = match self.focus {
                    Focus::Modal(field) => field.next(),
                    _ => Field::Repo,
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
                    Focus::Account => {
                        self.account_draft.pop();
                    }
                    Focus::ClientId => {
                        self.settings.microsoft_client_id.pop();
                    }
                    Focus::Modal(field) => {
                        if let Some(modal) = &mut self.modal {
                            modal.text_mut(field).pop();
                            modal.error = None;
                        }
                    }
                    Focus::None => return,
                }
                cx.notify();
                return;
            }
            _ => {}
        }

        if let Some(ch) = &event.key_char {
            if !ctrl && !event.modifiers.alt {
                match self.focus {
                    Focus::Search => self.search.push_str(ch),
                    Focus::Account => self.account_draft.push_str(ch),
                    Focus::ClientId => self.settings.microsoft_client_id.push_str(ch),
                    Focus::Modal(field) => {
                        if let Some(modal) = &mut self.modal {
                            modal.text_mut(field).push_str(ch);
                            modal.error = None;
                        }
                    }
                    Focus::None => return,
                }
                cx.notify();
            }
        }
    }
}
