//! launcher data + the seam for real behaviour.
//!
//! the ui only ever talks to [`LauncherService`]. `MockService` keeps the
//! instances in memory and fakes the side effects; a real implementation
//! (git2 / std::process / an http api) can be dropped in without touching
//! `app.rs` or the components. the methods are deliberately synchronous for
//! now — when real work arrives they become `async` and the ui already shows
//! per-instance busy states.

use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Loader {
    Vanilla,
    Fabric,
    Forge,
    NeoForge,
}

impl Loader {
    pub fn label(self) -> &'static str {
        match self {
            Loader::Vanilla => "Vanilla",
            Loader::Fabric => "Fabric",
            Loader::Forge => "Forge",
            Loader::NeoForge => "NeoForge",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncState {
    Synced,
    Behind(u32),
    LocalChanges,
}

impl SyncState {
    pub fn label(self) -> String {
        match self {
            SyncState::Synced => "Up to date".into(),
            SyncState::Behind(n) => format!("{n} commit{} behind", if n == 1 { "" } else { "s" }),
            SyncState::LocalChanges => "Local changes".into(),
        }
    }

    pub fn short(self) -> String {
        match self {
            SyncState::Synced => "Synced".into(),
            SyncState::Behind(n) => format!("{n} behind"),
            SyncState::LocalChanges => "Modified".into(),
        }
    }

    pub fn needs_attention(self) -> bool {
        !matches!(self, SyncState::Synced)
    }
}

#[derive(Clone, Debug)]
pub struct Commit {
    pub hash: String,
    pub message: String,
    pub when: String,
}

#[derive(Clone, Debug)]
pub struct Instance {
    pub id: String,
    pub name: String,
    pub mc_version: String,
    pub loader: Loader,
    pub loader_version: String,
    pub repo: String,
    pub branch: String,
    pub commit: String,
    pub sync: SyncState,
    pub mods: u32,
    pub size_mb: u32,
    pub last_played: String,
    /// rgb accent used by the generated voxel icon
    pub accent: u32,
    pub variant: u8,
    pub recent: Vec<Commit>,
}

impl Instance {
    pub fn loader_line(&self) -> String {
        if matches!(self.loader, Loader::Vanilla) {
            format!("Minecraft {}", self.mc_version)
        } else {
            format!(
                "{} · {} {}",
                self.mc_version,
                self.loader.label(),
                self.loader_version
            )
        }
    }

    pub fn repo_short(&self) -> String {
        self.repo
            .trim_start_matches("https://github.com/")
            .trim_end_matches(".git")
            .to_string()
    }
}

#[derive(Clone, Debug)]
pub struct NewInstanceDraft {
    pub repo_url: String,
    pub name: String,
    pub branch: String,
}

// ---- download queue ------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadKind {
    Mod,
    ResourcePack,
    Shader,
    World,
    Update,
}

impl DownloadKind {
    pub fn label(self) -> &'static str {
        match self {
            DownloadKind::Mod => "mod",
            DownloadKind::ResourcePack => "resource pack",
            DownloadKind::Shader => "shader",
            DownloadKind::World => "world",
            DownloadKind::Update => "update",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadState {
    Queued,
    Active,
    Paused,
    Done,
    Failed,
}

impl DownloadState {
    pub fn label(self) -> &'static str {
        match self {
            DownloadState::Queued => "queued",
            DownloadState::Active => "downloading",
            DownloadState::Paused => "paused",
            DownloadState::Done => "done",
            DownloadState::Failed => "failed",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Download {
    pub id: String,
    pub name: String,
    pub kind: DownloadKind,
    pub source: String,
    pub size_mb: u32,
    pub progress: f32,
    pub state: DownloadState,
}

impl Download {
    pub fn percent(&self) -> u32 {
        (self.progress * 100.).round() as u32
    }

    pub fn size_line(&self) -> String {
        format!(
            "{:.1} / {} MB",
            self.progress * self.size_mb as f32,
            self.size_mb
        )
    }
}

// ---- modpacks ------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Modpack {
    pub id: String,
    pub name: String,
    pub blurb: String,
    pub mc_version: String,
    pub loader: Loader,
    pub loader_version: String,
    pub mods: u32,
    pub size_mb: u32,
    pub repo: String,
    pub accent: u32,
    pub variant: u8,
}

// ---- game versions -------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VersionChannel {
    Release,
    Snapshot,
    Loader,
}

impl VersionChannel {
    pub fn label(self) -> &'static str {
        match self {
            VersionChannel::Release => "release",
            VersionChannel::Snapshot => "snapshot",
            VersionChannel::Loader => "loader",
        }
    }
}

#[derive(Clone, Debug)]
pub struct GameVersion {
    pub id: String,
    pub name: String,
    pub channel: VersionChannel,
    pub size_mb: u32,
    pub released: String,
    pub installed: bool,
}

// ---- accounts ------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountKind {
    Microsoft,
    Offline,
}

impl AccountKind {
    pub fn label(self) -> &'static str {
        match self {
            AccountKind::Microsoft => "Microsoft",
            AccountKind::Offline => "Offline",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Account {
    pub id: String,
    pub name: String,
    pub kind: AccountKind,
    pub detail: String,
    pub uuid: String,
    pub active: bool,
}

impl Account {
    pub fn short_uuid(&self) -> String {
        let value = self.uuid.trim();
        if value.len() <= 9 || value == "local" {
            value.to_string()
        } else {
            format!("{}…{}", &value[..4], &value[value.len() - 4..])
        }
    }
}

pub trait LauncherService {
    fn instances(&self) -> &[Instance];
    fn instance(&self, id: &str) -> Option<&Instance>;

    /// start the game. real impl spawns the process and streams logs.
    fn launch(&mut self, id: &str) -> Result<String, String>;
    /// pull + apply the repo state. returns how many commits landed.
    fn sync(&mut self, id: &str) -> Result<u32, String>;
    fn open_folder(&mut self, id: &str) -> Result<PathBuf, String>;
    fn open_repo(&mut self, id: &str) -> Result<String, String>;
    fn data_folder(&self) -> PathBuf;
    /// clone a new instance from a repo. returns the new id.
    fn create(&mut self, draft: NewInstanceDraft) -> Result<String, String>;
    /// rename an instance and move it to another branch.
    fn update_instance(&mut self, id: &str, name: String, branch: String) -> Result<(), String>;

    fn downloads(&self) -> &[Download];
    /// advance active transfers by one tick. returns names that just finished.
    fn advance_downloads(&mut self) -> Vec<String>;
    fn toggle_download(&mut self, id: &str) -> Result<DownloadState, String>;
    fn retry_download(&mut self, id: &str) -> Result<(), String>;
    fn remove_download(&mut self, id: &str) -> Result<(), String>;
    fn clear_finished_downloads(&mut self) -> usize;

    fn modpacks(&self) -> &[Modpack];
    fn install_modpack(&mut self, id: &str) -> Result<String, String>;

    fn versions(&self) -> &[GameVersion];
    /// install or uninstall a version. returns the new installed flag.
    fn toggle_version(&mut self, id: &str) -> Result<bool, String>;

    /// throw the in-memory library away and rebuild the seed data.
    fn reset(&mut self);
}

pub struct MockService {
    instances: Vec<Instance>,
    downloads: Vec<Download>,
    modpacks: Vec<Modpack>,
    versions: Vec<GameVersion>,
    next_id: u32,
}

impl MockService {
    pub fn new() -> Self {
        Self {
            instances: seed_instances(),
            downloads: seed_downloads(),
            modpacks: seed_modpacks(),
            versions: seed_versions(),
            next_id: 100,
        }
    }
}

impl LauncherService for MockService {
    fn instances(&self) -> &[Instance] {
        &self.instances
    }

    fn instance(&self, id: &str) -> Option<&Instance> {
        self.instances.iter().find(|i| i.id == id)
    }

    fn launch(&mut self, id: &str) -> Result<String, String> {
        let inst = self
            .instances
            .iter()
            .find(|i| i.id == id)
            .ok_or_else(|| "instance not found".to_string())?;
        Ok(format!("{} · Minecraft {}", inst.name, inst.mc_version))
    }

    fn sync(&mut self, id: &str) -> Result<u32, String> {
        let inst = self
            .instances
            .iter_mut()
            .find(|i| i.id == id)
            .ok_or_else(|| "instance not found".to_string())?;
        let landed = match inst.sync {
            SyncState::Behind(n) => n,
            SyncState::LocalChanges => 0,
            SyncState::Synced => 0,
        };
        inst.sync = SyncState::Synced;
        if let Some(first) = inst.recent.first_mut() {
            first.when = "just now".into();
        }
        Ok(landed)
    }

    fn open_folder(&mut self, id: &str) -> Result<PathBuf, String> {
        let inst = self
            .instance(id)
            .ok_or_else(|| "instance not found".to_string())?;
        Ok(self.data_folder().join("instances").join(&inst.id))
    }

    fn data_folder(&self) -> PathBuf {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .map(|base| base.join("Clyro Launcher"))
            .unwrap_or_else(|| PathBuf::from("Clyro Launcher"))
    }

    fn open_repo(&mut self, id: &str) -> Result<String, String> {
        let inst = self
            .instance(id)
            .ok_or_else(|| "instance not found".to_string())?;
        Ok(format!("https://github.com/{}", inst.repo_short()))
    }

    fn create(&mut self, draft: NewInstanceDraft) -> Result<String, String> {
        let repo = draft.repo_url.trim().to_string();
        if repo.is_empty() {
            return Err("Repository URL is required".into());
        }
        let name = if draft.name.trim().is_empty() {
            repo.rsplit('/')
                .next()
                .unwrap_or("New instance")
                .trim_end_matches(".git")
                .to_string()
        } else {
            draft.name.trim().to_string()
        };
        let branch = if draft.branch.trim().is_empty() {
            "main".to_string()
        } else {
            draft.branch.trim().to_string()
        };

        self.next_id += 1;
        let id = format!("clone-{}", self.next_id);
        let accent = 0x7fb2d6;
        let inst = Instance {
            id: id.clone(),
            name,
            mc_version: "1.21.4".into(),
            loader: Loader::Fabric,
            loader_version: "0.16.10".into(),
            repo: repo.clone(),
            branch,
            commit: "— fresh clone".into(),
            sync: SyncState::Synced,
            mods: 0,
            size_mb: 0,
            last_played: "never".into(),
            accent,
            variant: (self.next_id % 4) as u8,
            recent: vec![Commit {
                hash: "0000000".into(),
                message: "Clone repository".into(),
                when: "just now".into(),
            }],
        };
        self.instances.push(inst);
        Ok(id)
    }

    fn update_instance(&mut self, id: &str, name: String, branch: String) -> Result<(), String> {
        let inst = self
            .instances
            .iter_mut()
            .find(|i| i.id == id)
            .ok_or_else(|| "instance not found".to_string())?;
        let name = name.trim();
        if name.is_empty() {
            return Err("Instance name cannot be empty".into());
        }
        let branch = branch.trim();
        if branch.is_empty() {
            return Err("Branch cannot be empty".into());
        }
        inst.name = name.to_string();
        inst.branch = branch.to_string();
        Ok(())
    }

    fn downloads(&self) -> &[Download] {
        &self.downloads
    }
    fn advance_downloads(&mut self) -> Vec<String> {
        let mut finished = Vec::new();
        let mut active = self
            .downloads
            .iter()
            .filter(|d| d.state == DownloadState::Active)
            .count();

        for slot in 0..self.downloads.len() {
            // keep two transfers running at a time; pull the next queued one in
            if active < 2 && self.downloads[slot].state == DownloadState::Queued {
                self.downloads[slot].state = DownloadState::Active;
                active += 1;
                continue;
            }
            if self.downloads[slot].state != DownloadState::Active {
                continue;
            }
            let step = 0.045 + (slot % 4) as f32 * 0.012;
            let dl = &mut self.downloads[slot];
            dl.progress = (dl.progress + step).min(1.);
            if dl.progress >= 1. {
                dl.state = DownloadState::Done;
                finished.push(dl.name.clone());
            }
        }
        finished
    }

    fn toggle_download(&mut self, id: &str) -> Result<DownloadState, String> {
        let dl = self
            .downloads
            .iter_mut()
            .find(|d| d.id == id)
            .ok_or_else(|| "download not found".to_string())?;
        dl.state = match dl.state {
            DownloadState::Active | DownloadState::Queued => DownloadState::Paused,
            DownloadState::Paused => DownloadState::Active,
            other => return Err(format!("{} cannot be paused", other.label())),
        };
        Ok(dl.state)
    }

    fn retry_download(&mut self, id: &str) -> Result<(), String> {
        let dl = self
            .downloads
            .iter_mut()
            .find(|d| d.id == id)
            .ok_or_else(|| "download not found".to_string())?;
        if dl.state != DownloadState::Failed {
            return Err("only failed downloads can be retried".into());
        }
        dl.state = DownloadState::Queued;
        dl.progress = 0.;
        Ok(())
    }

    fn remove_download(&mut self, id: &str) -> Result<(), String> {
        let before = self.downloads.len();
        self.downloads.retain(|d| d.id != id);
        if self.downloads.len() == before {
            return Err("download not found".into());
        }
        Ok(())
    }

    fn clear_finished_downloads(&mut self) -> usize {
        let before = self.downloads.len();
        self.downloads.retain(|d| d.state != DownloadState::Done);
        before - self.downloads.len()
    }

    fn modpacks(&self) -> &[Modpack] {
        &self.modpacks
    }

    fn install_modpack(&mut self, id: &str) -> Result<String, String> {
        let pack = self
            .modpacks
            .iter()
            .find(|p| p.id == id)
            .ok_or_else(|| "modpack not found".to_string())?
            .clone();
        if self.instances.iter().any(|i| i.repo == pack.repo) {
            return Err(format!("{} is already installed", pack.name));
        }
        self.next_id += 1;
        let new_id = format!("pack-{}", self.next_id);
        self.instances.push(Instance {
            id: new_id.clone(),
            name: pack.name.clone(),
            mc_version: pack.mc_version,
            loader: pack.loader,
            loader_version: pack.loader_version,
            repo: pack.repo,
            branch: "main".into(),
            commit: "— first sync pending".into(),
            sync: SyncState::Behind(4),
            mods: pack.mods,
            size_mb: pack.size_mb,
            last_played: "never".into(),
            accent: pack.accent,
            variant: pack.variant,
            recent: vec![Commit {
                hash: "0000000".into(),
                message: format!("Install {}", pack.name),
                when: "just now".into(),
            }],
        });
        Ok(new_id)
    }

    fn versions(&self) -> &[GameVersion] {
        &self.versions
    }

    fn toggle_version(&mut self, id: &str) -> Result<bool, String> {
        let version = self
            .versions
            .iter()
            .find(|v| v.id == id)
            .ok_or_else(|| "version not found".to_string())?
            .clone();

        if version.installed {
            let users: Vec<&Instance> = match version.channel {
                VersionChannel::Loader => {
                    let number = version.name.split(' ').nth(1).unwrap_or("");
                    self.instances
                        .iter()
                        .filter(|i| i.loader_version == number)
                        .collect()
                }
                _ => self
                    .instances
                    .iter()
                    .filter(|i| i.mc_version == version.name)
                    .collect(),
            };
            if !users.is_empty() {
                return Err(format!(
                    "{} is used by {} instance{}",
                    version.name,
                    users.len(),
                    if users.len() == 1 { "" } else { "s" }
                ));
            }
        }

        let slot = self
            .versions
            .iter_mut()
            .find(|v| v.id == id)
            .expect("checked above");
        slot.installed = !slot.installed;
        Ok(slot.installed)
    }

    fn reset(&mut self) {
        self.instances = seed_instances();
        self.downloads = seed_downloads();
        self.modpacks = seed_modpacks();
        self.versions = seed_versions();
        self.next_id = 100;
    }
}

fn commit(hash: &str, message: &str, when: &str) -> Commit {
    Commit {
        hash: hash.into(),
        message: message.into(),
        when: when.into(),
    }
}

fn inst(
    id: &str,
    name: &str,
    mc: &str,
    loader: Loader,
    loader_version: &str,
    repo: &str,
    branch: &str,
    commit_line: &str,
    sync: SyncState,
    mods: u32,
    size_mb: u32,
    last_played: &str,
    accent: u32,
    variant: u8,
    recent: Vec<Commit>,
) -> Instance {
    Instance {
        id: id.into(),
        name: name.into(),
        mc_version: mc.into(),
        loader,
        loader_version: loader_version.into(),
        repo: repo.into(),
        branch: branch.into(),
        commit: commit_line.into(),
        sync,
        mods,
        size_mb,
        last_played: last_played.into(),
        accent,
        variant,
        recent,
    }
}

fn seed_instances() -> Vec<Instance> {
    vec![
        inst(
            "vanilla",
            "Vanilla",
            "1.21.4",
            Loader::Vanilla,
            "",
            "https://github.com/alex-dev/mc-vanilla-clean",
            "main",
            "7c2e91b · Lock 1.21.4 profile",
            SyncState::Synced,
            0,
            412,
            "2h ago",
            0x6fa84a,
            0,
            vec![
                commit("7c2e91b", "Lock 1.21.4 profile", "2h ago"),
                commit("b0d13a4", "Drop old resource pack", "yesterday"),
                commit("e4f0c11", "Add launch options preset", "3d ago"),
            ],
        ),
        inst(
            "fabric-client",
            "Fabric Client",
            "1.21.4",
            Loader::Fabric,
            "0.16.10",
            "https://github.com/alex-dev/fabric-client-mc",
            "main",
            "a4f92c1 · Update Sodium 0.6.5",
            SyncState::Synced,
            34,
            688,
            "yesterday",
            0x4fc9c0,
            1,
            vec![
                commit("a4f92c1", "Update Sodium 0.6.5", "yesterday"),
                commit("31c8b70", "Pin Iris 1.8.1", "2d ago"),
                commit("5f2a0de", "Trim unused configs", "4d ago"),
            ],
        ),
        inst(
            "forge-survival",
            "Forge Survival",
            "1.20.1",
            Loader::Forge,
            "47.3.12",
            "https://github.com/alex-dev/forge-survival-smp",
            "season-4",
            "e81d04f · Add Create 0.5.1j",
            SyncState::Behind(2),
            62,
            1240,
            "3d ago",
            0xc8794f,
            2,
            vec![
                commit("0b6a2f9", "Bump Create to 0.5.1j", "4h ago"),
                commit("c3d8e10", "Add rail bridge blueprint", "6h ago"),
                commit("e81d04f", "Add Create 0.5.1j", "3d ago"),
            ],
        ),
        inst(
            "modded",
            "Modded",
            "1.20.1",
            Loader::NeoForge,
            "20.4.237",
            "https://github.com/alex-dev/arcane-tech-pack",
            "main",
            "3b7a11c · Balance AE2 recipes",
            SyncState::Synced,
            187,
            2310,
            "1w ago",
            0x4e9c8f,
            3,
            vec![
                commit("3b7a11c", "Balance AE2 recipes", "1w ago"),
                commit("9a2f5d1", "Remove duplicate mod", "1w ago"),
                commit("77e0b2a", "Add JEI plugins", "2w ago"),
            ],
        ),
        inst(
            "skyblock",
            "Skyblock",
            "1.21.1",
            Loader::Fabric,
            "0.16.9",
            "https://github.com/alex-dev/skyblock-void-git",
            "coop-run",
            "9f03d22 · Fix Ex Nihilo sieve",
            SyncState::LocalChanges,
            21,
            530,
            "4d ago",
            0x7fb2d6,
            0,
            vec![
                commit("9f03d22", "Fix Ex Nihilo sieve", "4d ago"),
                commit("1c7b903", "Tune island spawn", "5d ago"),
                commit("d4a6e77", "Coop config cleanup", "1w ago"),
            ],
        ),
        inst(
            "test-env",
            "Test Environment",
            "25w08a",
            Loader::Fabric,
            "0.16.10",
            "https://github.com/alex-dev/mc-snapshot-lab",
            "snapshot",
            "1d55e8a · Test shader pipeline",
            SyncState::Synced,
            12,
            902,
            "today",
            0xd96f63,
            1,
            vec![
                commit("1d55e8a", "Test shader pipeline", "today"),
                commit("e0a3c44", "Snapshot 25w08a bump", "yesterday"),
                commit("6b2f9d0", "Crash repro logs", "2d ago"),
            ],
        ),
        inst(
            "pvp-client",
            "PvP Client",
            "1.8.9",
            Loader::Forge,
            "11.15.1",
            "https://github.com/alex-dev/pvp-minimal-189",
            "main",
            "6c40b91 · Keystrokes HUD config",
            SyncState::Synced,
            4,
            288,
            "5d ago",
            0xdcb862,
            3,
            vec![
                commit("6c40b91", "Keystrokes HUD config", "5d ago"),
                commit("2f8a1d5", "Lock OptiFine build", "6d ago"),
                commit("ac09e31", "Drop old cape pack", "2w ago"),
            ],
        ),
        inst(
            "dev",
            "Dev",
            "1.21.4",
            Loader::Fabric,
            "0.16.10",
            "https://github.com/alex-dev/mc-dev-sandbox",
            "dev",
            "8b1e5c7 · Wire debug overlays",
            SyncState::Synced,
            9,
            640,
            "yesterday",
            0x8fbf6a,
            2,
            vec![
                commit("8b1e5c7", "Wire debug overlays", "yesterday"),
                commit("4d2a9f0", "Add world seed tools", "3d ago"),
                commit("c91b7e2", "Refactor mixin loader", "5d ago"),
            ],
        ),
        inst(
            "experimental",
            "Experimental",
            "1.21.4",
            Loader::NeoForge,
            "21.4.98",
            "https://github.com/alex-dev/mc-experimental",
            "lab",
            "5a0c8d3 · Try new physics pack",
            SyncState::Behind(1),
            48,
            1180,
            "2w ago",
            0x8fa3b8,
            0,
            vec![
                commit("5a0c8d3", "Try new physics pack", "2w ago"),
                commit("b7e2a10", "Shader experiments", "3w ago"),
                commit("0c4d9f8", "Trim test mods", "1mo ago"),
            ],
        ),
    ]
}

fn seed_downloads() -> Vec<Download> {
    let dl = |id: &str,
              name: &str,
              kind: DownloadKind,
              source: &str,
              size_mb: u32,
              progress: f32,
              state: DownloadState| Download {
        id: id.into(),
        name: name.into(),
        kind,
        source: source.into(),
        size_mb,
        progress,
        state,
    };

    vec![
        dl(
            "dl-sodium",
            "Sodium 0.6.5",
            DownloadKind::Mod,
            "Modrinth · sodium",
            2,
            0.64,
            DownloadState::Active,
        ),
        dl(
            "dl-iris",
            "Iris Shaders 1.8.1",
            DownloadKind::Shader,
            "Modrinth · iris",
            9,
            0.28,
            DownloadState::Active,
        ),
        dl(
            "dl-create",
            "Create 0.5.1j",
            DownloadKind::Mod,
            "CurseForge · create",
            14,
            0.0,
            DownloadState::Queued,
        ),
        dl(
            "dl-complementary",
            "Complementary Reimagined r5",
            DownloadKind::Shader,
            "Modrinth · complementary",
            6,
            0.0,
            DownloadState::Queued,
        ),
        dl(
            "dl-faithful",
            "Faithful 32x",
            DownloadKind::ResourcePack,
            "Modrinth · faithful-32x",
            24,
            0.54,
            DownloadState::Paused,
        ),
        dl(
            "dl-terralith",
            "Terralith 2.5",
            DownloadKind::Mod,
            "Modrinth · terralith",
            3,
            1.,
            DownloadState::Done,
        ),
        dl(
            "dl-fabric-api",
            "Fabric API 0.119.2",
            DownloadKind::Mod,
            "Modrinth · fabric-api",
            1,
            1.,
            DownloadState::Done,
        ),
        dl(
            "dl-jei",
            "JEI 15.20.0.106",
            DownloadKind::Mod,
            "CurseForge · jei",
            2,
            0.22,
            DownloadState::Failed,
        ),
        dl(
            "dl-spawn",
            "Skyblock spawn world",
            DownloadKind::World,
            "GitHub Releases · skyblock-world",
            18,
            0.0,
            DownloadState::Queued,
        ),
        dl(
            "dl-fabric-api-update",
            "Fabric API 0.120.0",
            DownloadKind::Update,
            "Modrinth · fabric-api",
            1,
            0.0,
            DownloadState::Queued,
        ),
    ]
}

fn seed_modpacks() -> Vec<Modpack> {
    let pack = |id: &str,
                name: &str,
                blurb: &str,
                mc: &str,
                loader: Loader,
                loader_version: &str,
                mods: u32,
                size_mb: u32,
                repo: &str,
                accent: u32,
                variant: u8| Modpack {
        id: id.into(),
        name: name.into(),
        blurb: blurb.into(),
        mc_version: mc.into(),
        loader,
        loader_version: loader_version.into(),
        mods,
        size_mb,
        repo: repo.into(),
        accent,
        variant,
    };

    vec![
        pack(
            "pack-cab",
            "Create: Above & Beyond",
            "Automate everything. A quest-driven Create campaign with staged factories.",
            "1.18.2",
            Loader::Forge,
            "40.2.9",
            137,
            1940,
            "https://github.com/alex-dev/cab-pack",
            0xc8794f,
            2,
        ),
        pack(
            "pack-fo",
            "Fabulously Optimized",
            "Vanilla feel, huge frame rate. The friendly default for Fabric players.",
            "1.21.4",
            Loader::Fabric,
            "0.16.10",
            48,
            380,
            "https://github.com/alex-dev/fo-pack",
            0x4fc9c0,
            1,
        ),
        pack(
            "pack-atm10",
            "All the Mods 10",
            "The kitchen-sink pack: tech, magic, exploration, and a little chaos.",
            "1.21.1",
            Loader::NeoForge,
            "21.4.98",
            421,
            3800,
            "https://github.com/alex-dev/atm10-pack",
            0x8fbf6a,
            0,
        ),
        pack(
            "pack-rlcraft",
            "RLCraft",
            "Brutal survival. Dragons, temperature, thirst, and very short lives.",
            "1.12.2",
            Loader::Forge,
            "14.23.5",
            178,
            1220,
            "https://github.com/alex-dev/rlcraft-pack",
            0xd96f63,
            3,
        ),
        pack(
            "pack-vh3",
            "Vault Hunters 3",
            "Dungeon runs, ability trees, and loot that keeps a server alive.",
            "1.18.2",
            Loader::Forge,
            "40.2.9",
            262,
            2640,
            "https://github.com/alex-dev/vault-hunters-3",
            0x8fa3b8,
            1,
        ),
        pack(
            "pack-bettermc",
            "Better MC [Fabric]",
            "A polished kitchen sink that still boots in under a minute.",
            "1.20.1",
            Loader::Fabric,
            "0.15.11",
            312,
            2100,
            "https://github.com/alex-dev/better-mc-fabric",
            0x7fb2d6,
            2,
        ),
    ]
}

fn seed_versions() -> Vec<GameVersion> {
    let ver = |id: &str,
               name: &str,
               channel: VersionChannel,
               size_mb: u32,
               released: &str,
               installed: bool| GameVersion {
        id: id.into(),
        name: name.into(),
        channel,
        size_mb,
        released: released.into(),
        installed,
    };

    vec![
        ver(
            "mc-1.21.4",
            "1.21.4",
            VersionChannel::Release,
            412,
            "Dec 3, 2025",
            true,
        ),
        ver(
            "mc-1.21.1",
            "1.21.1",
            VersionChannel::Release,
            406,
            "Aug 8, 2024",
            true,
        ),
        ver(
            "mc-1.20.1",
            "1.20.1",
            VersionChannel::Release,
            388,
            "Jun 12, 2023",
            true,
        ),
        ver(
            "mc-1.20.4",
            "1.20.4",
            VersionChannel::Release,
            392,
            "Dec 7, 2023",
            false,
        ),
        ver(
            "mc-25w08a",
            "25w08a",
            VersionChannel::Snapshot,
            355,
            "Feb 19, 2025",
            true,
        ),
        ver(
            "mc-1.8.9",
            "1.8.9",
            VersionChannel::Release,
            210,
            "Dec 9, 2015",
            true,
        ),
        ver(
            "loader-fabric-0.16.10",
            "Fabric 0.16.10",
            VersionChannel::Loader,
            78,
            "Nov 12, 2024",
            true,
        ),
        ver(
            "loader-forge-47.3.12",
            "Forge 47.3.12",
            VersionChannel::Loader,
            96,
            "Oct 4, 2024",
            true,
        ),
        ver(
            "loader-neoforge-20.4.237",
            "NeoForge 20.4.237",
            VersionChannel::Loader,
            102,
            "Sep 21, 2024",
            true,
        ),
        ver(
            "loader-neoforge-21.4.98",
            "NeoForge 21.4.98",
            VersionChannel::Loader,
            104,
            "Feb 6, 2025",
            true,
        ),
        ver(
            "loader-fabric-0.15.11",
            "Fabric 0.15.11",
            VersionChannel::Loader,
            74,
            "Jul 2, 2024",
            false,
        ),
    ]
}
