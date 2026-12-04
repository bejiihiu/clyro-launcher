//! real accounts: a thin bridge between `minecraft-auth` and the ui.
//!
//! everything runs on a small tokio runtime. the ui only ever sees plain data and
//! join handles, so no async state leaks into the gpui state machine.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use minecraft_auth::{
    Account, AccountProvider, AccountStorage, AuthError, AuthManager, DeviceCodePrompt,
    InMemorySecretStore, JsonFileStorage, KeyringSecretStore, SecretStore,
};
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::service::{Account as UiAccount, AccountKind};

/// owns the tokio runtime, the storage handle and the provider registry.
pub struct AuthRuntime {
    rt: tokio::runtime::Runtime,
    manager: AuthManager,
    client_id: Option<String>,
}

impl AuthRuntime {
    /// opens (or creates) the account store under `%APPDATA%\Clyro Launcher`.
    ///
    /// `client_id` registers the microsoft provider; without it only offline
    /// profiles work. that is a mojang-approved azure app registration, not
    /// something a launcher can invent.
    pub fn new(client_id: Option<String>) -> Result<Self, String> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("clyro-auth")
            .enable_all()
            .build()
            .map_err(|err| format!("auth runtime: {err}"))?;

        let dir = data_dir();
        if let Err(err) = std::fs::create_dir_all(&dir) {
            return Err(format!("account folder: {err}"));
        }

        let storage = Arc::new(JsonFileStorage::new(
            dir.join("accounts.json"),
            secret_store(),
        ));

        let manager = rt.block_on(async {
            storage.initialize().await.map_err(|err| err.to_string())?;
            let storage: Arc<dyn AccountStorage> = storage;
            let mut builder = AuthManager::builder().storage(storage);
            if let Some(id) = client_id.clone() {
                builder = builder.microsoft_client_id(id);
            }
            builder.build().await.map_err(|err| err.to_string())
        })?;

        Ok(Self {
            rt,
            manager,
            client_id,
        })
    }

    pub fn has_microsoft(&self) -> bool {
        self.client_id.is_some()
    }

    /// blocking read used once at startup, before the first frame.
    pub fn load_snapshot(&self) -> Result<Vec<UiAccount>, String> {
        self.rt.block_on(async {
            let accounts = self
                .manager
                .get_accounts()
                .await
                .map_err(|e| e.to_string())?;
            let active = self
                .manager
                .get_active_account()
                .await
                .map_err(|e| e.to_string())?
                .map(|account| account.id);
            Ok(accounts
                .iter()
                .map(|account| to_ui(account, Some(account.id) == active))
                .collect())
        })
    }

    pub fn task_accounts(&self) -> JoinHandle<Result<Vec<UiAccount>, AuthError>> {
        let manager = self.manager.clone();
        self.rt.spawn(async move {
            let accounts = manager.get_accounts().await?;
            let active = manager.get_active_account().await?.map(|a| a.id);
            Ok(accounts
                .iter()
                .map(|account| to_ui(account, Some(account.id) == active))
                .collect())
        })
    }

    pub fn task_add_offline(&self, username: String) -> JoinHandle<Result<Account, AuthError>> {
        let manager = self.manager.clone();
        self.rt
            .spawn(async move { manager.add_offline(&username).await })
    }

    pub fn task_set_active(&self, id: Option<Uuid>) -> JoinHandle<Result<(), AuthError>> {
        let manager = self.manager.clone();
        self.rt
            .spawn(async move { manager.set_active_account(id).await })
    }

    pub fn task_remove(&self, id: Uuid) -> JoinHandle<Result<(), AuthError>> {
        let manager = self.manager.clone();
        self.rt.spawn(async move { manager.remove(id).await })
    }

    /// device-code login. the prompt lands in `prompt` as soon as microsoft answers;
    /// the join handle resolves when the user finishes (or the code expires).
    pub fn task_add_microsoft(
        &self,
        prompt: tokio::sync::oneshot::Sender<DeviceCodePrompt>,
    ) -> JoinHandle<Result<Account, AuthError>> {
        let manager = self.manager.clone();
        self.rt.spawn(async move {
            let slot = Mutex::new(Some(prompt));
            manager
                .add_microsoft_with_prompt(move |device_code| {
                    let sender = slot.lock().ok().and_then(|mut slot| slot.take());
                    if let Some(sender) = sender {
                        let _ = sender.send(device_code);
                    }
                })
                .await
        })
    }
}

fn to_ui(account: &Account, active: bool) -> UiAccount {
    let (kind, detail) = match account.provider {
        AccountProvider::Offline => (AccountKind::Offline, "Offline · no skin services"),
        // the licence check happens after the xbox chain; accounts that got stored
        // passed it. the ones that did not are not stored, so the launcher keeps working
        // and the conscience keeps its demo mode
        _ => (AccountKind::Microsoft, "Microsoft · licensed"),
    };

    UiAccount {
        id: account.id.to_string(),
        name: account.profile.username.clone(),
        kind,
        detail: detail.to_string(),
        uuid: account.profile.uuid.to_string(),
        active,
    }
}

/// where account metadata and the client id live.
pub fn data_dir() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        .map(|base| base.join("Clyro Launcher"))
        .unwrap_or_else(|| PathBuf::from("clyro-launcher"))
}

fn secret_store() -> Arc<dyn SecretStore> {
    // the keyring is the honest default; tests and locked-down machines can opt out
    if std::env::var("CLYRO_NO_KEYRING").is_ok_and(|value| value == "1") {
        Arc::new(InMemorySecretStore::new())
    } else {
        Arc::new(KeyringSecretStore::new("clyro-launcher"))
    }
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct UiConfig {
    #[serde(default)]
    microsoft_client_id: String,
}

/// env var wins so CI/power users can override the saved setting.
pub fn load_client_id() -> Option<String> {
    if let Ok(value) = std::env::var("CLYRO_MICROSOFT_CLIENT_ID") {
        let value = value.trim().to_string();
        if !value.is_empty() {
            return Some(value);
        }
    }

    let raw = std::fs::read_to_string(data_dir().join("config.json")).ok()?;
    let config: UiConfig = serde_json::from_str(&raw).ok()?;
    let value = config.microsoft_client_id.trim().to_string();
    (!value.is_empty()).then_some(value)
}

pub fn save_client_id(client_id: &str) -> Result<(), String> {
    let dir = data_dir();
    std::fs::create_dir_all(&dir).map_err(|err| format!("config folder: {err}"))?;
    let config = UiConfig {
        microsoft_client_id: client_id.trim().to_string(),
    };
    let json = serde_json::to_string_pretty(&config).map_err(|err| err.to_string())?;
    std::fs::write(dir.join("config.json"), json).map_err(|err| format!("config file: {err}"))
}

/// auth errors are already token-free, so showing them is safe.
pub fn error_text(err: &AuthError) -> String {
    match err {
        AuthError::Configuration(_) => {
            "Microsoft says this app registration is not approved yet — see aka.ms/mce-reviewappid"
                .into()
        }
        AuthError::EntitlementMissing => {
            "This Microsoft account does not own Minecraft Java Edition".into()
        }
        AuthError::InvalidCredentials => {
            "The stored Microsoft login expired — sign in again".into()
        }
        other => other.to_string(),
    }
}
