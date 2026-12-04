# minecraft-auth — internal build contract

Единый источник правды для агентов. Если код расходится с этим файлом — прав код в файле,
либо сначала обнови этот файл и скажи тимлиду.

Воркспейс: `C:\gpuitest` (корневой Cargo workspace, auth-крейты живут в `crates/minecraft-auth/crates/*`).

## 0. Жёсткие правила

- `#![forbid(unsafe_code)]` в каждом `lib.rs`. Никакого `unsafe`, `transmute`, `dyn Any`/`Any`-даункастов.
- `#![deny(missing_docs)]` не ставим, но публичные типы документируем human-доками.
- Секреты (любые токены, refresh token) НИКОГДА: не `Debug`, не `Display`, не `Serialize`,
  не в `tracing`, не в сообщениях ошибок. Только явный геттер `expose()`.
- Комментарии в коде — неформальные, без корпоратива, по-русски или по-английски, как в чате.
- **2–3 комментария с сарказмом про пиратство/лицензии** (креативно, не токсично, не инструкция
  по пиратству). Пример тона: `// проверка лицензии: если false — игра всё равно запустится, но совесть останется в демо-версии`.
  Разложить по разным крейтам, не в одном месте.
- Никаких `unwrap()`/`expect()`/`panic!` в библиотечном коде (тесты и примеры — можно).
- Никаких реальных сетевых вызовов в тестах. Microsoft-тесты — только на парсерах/мапперах ошибок
  и на моках HTTP, без интернета.
- `cargo fmt` обязателен, `cargo clippy --all-targets --all-features -- -D warnings` — цель.

## 1. Точные версии — строго latest (проверено на crates.io 2026-12-04)

```toml
serde          = { version = "1.0.229", features = ["derive"] }
serde_json     = "1.0.154"
uuid           = { version = "1.29.3", features = ["v3", "v4", "serde"] }
thiserror      = "2.0.21"
async-trait    = "0.1.92"
tracing        = "0.1.44"
zeroize        = "1.9.2"
secrecy        = "0.10.3"
tokio          = { version = "1.54.1", features = ["sync", "time", "rt", "macros"] }
reqwest        = { version = "0.13.5", default-features = false, features = ["json", "http2", "native-tls"] }
oauth2         = { version = "5.0.0", default-features = false }   # без встроенных HTTP/TLS
keyring        = { version = "4.2.0" }                             # default feature "v1" = platform store
sha2           = "0.11.3"
md-5           = "0.11.0"                                          # md5 для offline UUID
```

`base64`, `anyhow`, `zeroize` в итоге не понадобились (pkce и base64url делает `oauth2`,
секреты чистятся `secrecy`/`ZeroizeOnDrop`) — зависимости минимальные. Лицензия проекта — MIT.

Из-за виртуального манифеста примеры живут в `crates/auth/examples/`, интеграционные тесты —
в `crates/auth/tests/` (root-level `tests/`/`examples/` Cargo не собирает в virtual workspace).

Важно про `oauth2 5.0`: его фича `reqwest` тянет `reqwest ^0.12`, поэтому включать её нельзя.
Вместо этого в `auth-microsoft/src/http.rs` реализуется адаптер под публичный трейт
`oauth2::AsyncHttpClient` на базе `reqwest 0.13` через blanket-impl для замыкания
`|req: oauth2::HttpRequest| async { ... }` (типы `http` crate совместимы). Никаких
`oauth2-reqwest` (он только alpha) и никаких двух версий reqwest в графе.

TLS — `native-tls` (schannel на Windows, без cmake/aws-lc), потому что хост
`x86_64-pc-windows-gnu`. `base64` в дереве будет двух версий (0.22 внутри oauth2 + 0.23 у нас) —
это нормально, публичный API не страдает.

MSRV: `rust-version = "1.88"` (требование keyring).

## 2. Структура

```text
minecraft-auth/
├── Cargo.toml                # [workspace], resolver = "3"
├── README.md
├── LICENSE-MIT / LICENSE-APACHE
├── CONTRACT.md
├── crates/
│   ├── auth-core/
│   ├── auth-microsoft/
│   ├── auth-offline/
│   ├── auth-storage/
│   └── auth/                 # package name = "minecraft-auth"
├── examples/
│   ├── basic.rs
│   ├── multi_account.rs
│   └── microsoft_device_code.rs
└── tests/
    ├── offline.rs
    ├── providers.rs
    └── storage.rs
```

`crates/auth/Cargo.toml`:

```toml
[package]
name = "minecraft-auth"
[lib]
name = "minecraft_auth"

[features]
default = ["microsoft", "offline", "secure-storage"]
microsoft = ["dep:auth-microsoft"]
offline = ["dep:auth-offline"]
secure-storage = ["auth-storage/keyring"]
```

`auth-storage` без фичи `keyring` = память + JSON-метаданные с `SecretStore`-абстракцией.
`auth-microsoft` и `auth-offline` обязаны зависеть только от `auth-core`.

## 3. auth-core — точный публичный контракт

### 3.1 `account.rs`

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AccountProvider {
    Microsoft,
    Offline,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MinecraftProfile {
    pub uuid: Uuid,
    pub username: String,
    pub skin: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub id: Uuid,                 // внутренний id лаунчера
    pub provider: AccountProvider,
    pub profile: MinecraftProfile,
    pub created_at: i64,          // unix seconds
    pub last_used_at: Option<i64>,
}

impl Account {
    pub fn new(provider: AccountProvider, profile: MinecraftProfile) -> Self;
    pub fn is_offline(&self) -> bool;
    pub fn touch(&mut self, now: i64);
}
```

`Serialize` у `Account` не должен содержать токенов — их там нет структурно.

### 3.2 `profile.rs`

```rust
pub const USERNAME_MIN_LEN: usize = 3;
pub const USERNAME_MAX_LEN: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidUsername(pub String);   // Display без паники

pub fn validate_username(username: &str) -> Result<(), InvalidUsername>;
pub fn sanitize_username(username: &str) -> String; // trim, обрезать до 16
```

Правило: 3..=16 символов, только ASCII `[A-Za-z0-9_]`. Всё остальное — `InvalidUsername`.

### 3.3 `token.rs` — разные типы на каждый этап, наружу только `expose()`

```rust
macro_rules! secret_token { ... } // или ручные impl, без макросов-франкенштейнов

pub struct MicrosoftAccessToken(/* приватно */);
pub struct MicrosoftRefreshToken(/* приватно */);
pub struct XboxLiveToken(/* приватно */);
pub struct XstsToken(/* приватно */);
pub struct MinecraftAccessToken(/* приватно */);

// у каждого:
impl XxxToken {
    pub fn new(value: impl Into<String>) -> Self;
    pub fn expose(&self) -> &str;
    pub fn into_secret(self) -> secrecy::SecretString;
}
impl std::fmt::Debug for XxxToken { /* "XxxToken(**redacted**)" */ }
// НЕТ Clone? Clone можно, но Debug/Display/Serialize — только redacted/no-op.
// Serialize не реализуем вообще.
```

`XstsToken` дополнительно несёт `user_hash`:

```rust
pub struct XstsToken { token: SecretString, user_hash: String }
impl XstsToken {
    pub fn new(token: impl Into<String>, user_hash: impl Into<String>) -> Self;
    pub fn expose(&self) -> &str;
    pub fn user_hash(&self) -> &str;
    pub fn identity_token(&self) -> SecretString; // "XBL3.0 x=<user_hash>;<token>"
}
```

### 3.4 `session.rs`

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum LicenseStatus {
    Licensed,
    Offline,
    Unknown,
}

#[derive(Debug, Clone)]
pub struct AuthSession {
    pub account: Account,
    pub minecraft_access_token: Option<MinecraftAccessToken>, // None у offline
    pub expires_at: i64,                    // unix seconds
    pub credentials: StoredCredentials,     // см. storage.rs, без Debug-утечек
    pub license: LicenseStatus,
}

impl AuthSession {
    pub fn is_expired_at(&self, now: i64) -> bool;   // now >= expires_at - 60
    pub fn expires_in(&self, now: i64) -> i64;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceCodePrompt {
    pub verification_uri: String,
    pub user_code: String,
    pub expires_in: std::time::Duration,
    pub message: String,
}
```

### 3.5 `storage.rs`

```rust
#[derive(Clone, Default)]
pub struct StoredCredentials {
    pub microsoft_refresh_token: Option<MicrosoftRefreshToken>,
    pub minecraft_access_token: Option<MinecraftAccessToken>,
    pub minecraft_expires_at: Option<i64>,
    pub xbox_user_hash: Option<String>,
}

#[async_trait::async_trait]
pub trait AccountStorage: Send + Sync {
    async fn list_accounts(&self) -> Result<Vec<Account>, AuthError>;
    async fn upsert_account(&self, account: &Account) -> Result<(), AuthError>;
    async fn remove_account(&self, id: Uuid) -> Result<(), AuthError>;

    async fn load_credentials(&self, id: Uuid) -> Result<Option<StoredCredentials>, AuthError>;
    async fn save_credentials(&self, id: Uuid, credentials: &StoredCredentials) -> Result<(), AuthError>;
    async fn delete_credentials(&self, id: Uuid) -> Result<(), AuthError>;

    async fn active_account(&self) -> Result<Option<Uuid>, AuthError>;
    async fn set_active_account(&self, id: Option<Uuid>) -> Result<(), AuthError>;
}
```

`StoredCredentials` реализует `Debug` вручную (без токенов) и НЕ реализует `Serialize`;
сериализация — только внутри `auth-storage` через приватный DTO.

### 3.6 `provider.rs`

```rust
#[async_trait::async_trait]
pub trait AuthProvider: Send + Sync {
    fn id(&self) -> &'static str;                  // "microsoft", "offline"
    fn provider(&self) -> AccountProvider;

    /// Полный интерактивный вход. Для offline без username — ошибка.
    async fn authenticate(&self) -> Result<AuthSession, AuthError>;

    /// Обновление по сохранённым credentials (после рестарта приложения).
    async fn refresh(
        &self,
        account: &Account,
        credentials: &StoredCredentials,
    ) -> Result<AuthSession, AuthError>;

    /// То же, что authenticate(), но с колбэком для показа user_code.
    /// Дефолтная реализация просто зовёт authenticate() (offline и сторонние провайдеры).
    async fn authenticate_with_prompt(
        &self,
        _on_prompt: &(dyn Fn(DeviceCodePrompt) + Send + Sync),
    ) -> Result<AuthSession, AuthError> {
        self.authenticate().await
    }
}
```

`OfflineProvider` дополнительно имеет инхерентный `create_profile(&self, username: &str) -> Result<Account, AuthError>`.
Фасад зовёт его, трейт-метод `authenticate()` у оффлайна возвращает `AuthError::ProviderUnsupported`.

### 3.7 `error.rs`

```rust
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AuthError {
    #[error("oauth error: {0}")]                 OAuth(String),
    #[error("microsoft error: {0}")]             Microsoft(String),
    #[error("xbox live error: {0}")]             XboxLive(String),
    #[error("xsts error: {0}")]                  Xsts(String),
    #[error("minecraft service error: {0}")]     MinecraftService(String),
    #[error("invalid credentials")]              InvalidCredentials,
    #[error("invalid profile: {0}")]             InvalidProfile(String),
    #[error("account does not own minecraft java edition")] EntitlementMissing,
    #[error("token expired")]                    TokenExpired,
    #[error("storage error: {0}")]               Storage(String),
    #[error("unknown provider: {0}")]            ProviderNotFound(String),
    #[error("provider does not support this operation: {0}")] ProviderUnsupported(&'static str),
    #[error("network error: {0}")]               Network(String),
    #[error("account not found: {0}")]           AccountNotFound(Uuid),
    #[error("configuration error: {0}")]         Configuration(String),
}

pub type Result<T> = std::result::Result<T, AuthError>;
```

Плюс мапперы Xbox `XErr`:

```rust
pub fn xsts_error_from_xerr(xerr: u32) -> AuthError;  // 2148916227 -> XboxLive("banned"), ...
pub fn describe_xerr(xerr: u32) -> &'static str;
```

Тексты — человеческие, без токенов.

### 3.8 `lib.rs`

`pub mod account; pub mod error; pub mod profile; pub mod provider; pub mod session; pub mod storage; pub mod token;`
плюс re-exports всех публичных типов в корень. `pub fn now_unix() -> i64`.

## 4. auth-offline

```rust
pub struct OfflineProvider { /* без полей */ }

impl OfflineProvider {
    pub fn new() -> Self;
    pub fn create_profile(&self, username: &str) -> Result<Account, AuthError>; // синхронный
    pub fn uuid_for(username: &str) -> Uuid;   // стабильный offline UUID
}
```

UUID: Java-совместимый `nameUUIDFromBytes("OfflinePlayer:" + name)`:
MD5 от UTF-8 байт, затем `bytes[6] = (bytes[6] & 0x0f) | 0x30`, `bytes[8] = (bytes[8] & 0x3f) | 0x80`.
Никаких namespace-UUID из `uuid` crate — они дают другой результат.

Переименование профиля: `OfflineProvider::rename(&self, account: &Account, new_username: &str) -> Result<Account, AuthError>`
(новый uuid, сохраняет `id`? нет — новый Account с тем же `id` и `created_at`, новым profile).
Реализация `AuthProvider`: `authenticate` -> `ProviderUnsupported("offline")`, `refresh` возвращает
сессию с пустыми credentials и `MinecraftAccessToken::new("offline")`? Нет — оффлайн не имеет токена.
Тогда `refresh` -> `ProviderUnsupported`. Фасад для offline сессию собирает сам. Так честнее.

Тесты: валидация, детерминизм uuid (эталонные значения посчитать и зашить), кейсы 3/16/17/недопустимые символы, уникальность, rename.

## 5. auth-microsoft — полная цепочка

Провайдер:

```rust
pub struct MicrosoftProvider { /* client_id, http, endpoints */ }

impl MicrosoftProvider {
    pub fn new(client_id: impl Into<String>) -> Self;
    pub fn with_http_client(self, http: reqwest::Client) -> Self;

    pub async fn request_device_code(&self) -> Result<DeviceCodePrompt, AuthError>;
    pub async fn poll_device_code(&self, prompt: &DeviceCodePrompt) -> Result<AuthSession, AuthError>;
    pub async fn authenticate_with_device_code<F>(&self, on_prompt: F) -> Result<AuthSession, AuthError>
    where F: FnOnce(&DeviceCodePrompt) + Send;

    /// authorization code + PKCE (для лаунчеров с локальным http-listener)
    pub fn authorization_url(&self) -> Result<AuthorizationRequest, AuthError>;
    pub async fn exchange_authorization_code(&self, req: &AuthorizationRequest, code: &str) -> Result<AuthSession, AuthError>;

    pub async fn exchange_microsoft_code(&self, ms_access: &MicrosoftAccessToken) -> Result<AuthSession, AuthError>;
}
```

`AuthorizationRequest { url: String, state: String, pkce_verifier: String }` (verifier — секрет, Debug redacted).

Эндпоинты (проверено по minecraft.wiki + MS docs):

| Этап | Метод/URL |
|---|---|
| device code | `POST https://login.microsoftonline.com/consumers/oauth2/v2.0/devicecode` |
| token | `POST https://login.microsoftonline.com/consumers/oauth2/v2.0/token` |
| authorize | `GET  https://login.microsoftonline.com/consumers/oauth2/v2.0/authorize` |
| Xbox Live | `POST https://user.auth.xboxlive.com/user/authenticate` |
| XSTS | `POST https://xsts.auth.xboxlive.com/xsts/authorize` |
| MC login | `POST https://api.minecraftservices.com/authentication/login_with_xbox` |
| entitlements | `GET  https://api.minecraftservices.com/entitlements/mcstore` |
| profile | `GET  https://api.minecraftservices.com/minecraft/profile` |

Детали:
- scope: `XboxLive.signin offline_access`; для device flow PKCE не нужен, для auth-code — S256.
- device flow grant: `urn:ietf:params:oauth:grant-type:device_code`, поля `client_id`, `device_code`.
- XBL: `Properties { AuthMethod: "RPS", SiteName: "user.auth.xboxlive.com", RpsTicket: "d=<ms_access_token>" }`,
  `RelyingParty: "http://auth.xboxlive.com"`, `TokenType: "JWT"`.
- XSTS: `Properties { SandboxId: "RETAIL", UserTokens: [xbl_token] }`,
  `RelyingParty: "rp://api.minecraftservices.com/"`, `TokenType: "JWT"`.
- MC login: `{ "identityToken": "XBL3.0 x=<uhs>;<xsts>" }` -> `access_token`, `expires_in` (обычно 86400).
- Entitlement: ищем `product_minecraft` или `game_minecraft`; если нет — `EntitlementMissing`.
- Profile: `{ id, name, skins: [{ id, state, url, variant }] }`; берём активированный skin (`state == "ACTIVE"`) в `MinecraftProfile.skin`.
- XSTS 401 с телом `{ "XErr": 2148916238, ... }` маппим через `xsts_error_from_xerr`.
- 403 на `login_with_xbox` с "Invalid app registration" — отдельная понятная ошибка (`Configuration`),
  с текстом «Azure-приложение не одобрено Mojang, заявка через aka.ms/mce-reviewappid».
- `expires_at` = `now + expires_in`, отнимать safety margin на уровне `AuthSession::is_expired_at`.

Ошибки: тело ответа парсить терпимо, в сообщение класть статус + короткий `error`/`XErr`,
никогда не класть токены. Ретраев нет: polling device-code делает сам `oauth2`
(`DeviceAccessTokenRequest::request_async(http, sleep_fn, None)` — внутри уже есть
`authorization_pending`/`slow_down`/`expired_token` и таймаут по `expires_in`).

HTTP-клиент: один `reqwest::Client` на провайдера, обязательно
`redirect(reqwest::redirect::Policy::none())` (защита от SSRF, требование oauth2 docs),
таймаут 30 c. Адаптер для `oauth2::AsyncHttpClient` — замыкание, без `unsafe`:

```rust
let http = |req: oauth2::HttpRequest| {
    let client = client.clone();
    async move { /* reqwest 0.13 -> oauth2::HttpResponse */ }
};
```

Device flow: `client.exchange_device_code().add_scope("XboxLive.signin offline_access")`
-> `StandardDeviceAuthorizationResponse`; затем `client.exchange_device_access_token(&details)`.
PKCE (auth-code flow): `PkceCodeChallenge::new_random_sha256()`, `state` — случайный,
сравнение `state` при возврате кода обязательно.

Тесты без сети: маппинг XErr, парсинг profile, парсинг entitlement, разбор device-code ошибок,
сборка `identityToken` (не логируется), проверка что `Debug` токенов не содержит значения.

## 6. auth-storage

```rust
pub struct MemoryStorage { /* RwLock */ }          // всегда доступен
impl MemoryStorage { pub fn new() -> Self; }

#[async_trait]
pub trait SecretStore: Send + Sync {
    async fn set(&self, key: &str, value: &str) -> Result<(), AuthError>;
    async fn get(&self, key: &str) -> Result<Option<String>, AuthError>;
    async fn delete(&self, key: &str) -> Result<(), AuthError>;
}

pub struct InMemorySecretStore { ... }

#[cfg(feature = "keyring")]
pub struct KeyringSecretStore { service: String }
#[cfg(feature = "keyring")]
impl KeyringSecretStore { pub fn new(service: impl Into<String>) -> Self; }

pub struct JsonFileStorage { /* path, Arc<dyn SecretStore>, tokio::sync::Mutex */ }
impl JsonFileStorage {
    pub fn new(path: impl Into<PathBuf>, secrets: Arc<dyn SecretStore>) -> Self;
    pub async fn initialize(&self) -> Result<(), AuthError>;
}
```

Метаданные: `{ "version": 1, "active_account": "...", "accounts": [ ... ] }` — только `Account`,
никаких токенов. Запись атомарная: temp-файл в той же папке + `rename`. На unix — права 0600
(`std::os::unix::fs::PermissionsExt`, cfg-gated).

Секреты: JSON `StoredCredentials` кладём в `SecretStore` под ключом `account:{id}:credentials`,
в keyring — `Entry::new(service, &format!("account:{id}"))`. Ошибки keyring → `AuthError::Storage`,
без токенов.

`Async` методы не должны держать `std::sync::MutexGuard` через `.await`.

Тесты: memory CRUD, json roundtrip (tempdir через `std::env::temp_dir()` + уникальный suffix,
без `tempfile`-крейта), секретов нет в файле метаданных, активный аккаунт, удаление чистит секреты.

## 7. auth (фасад)

```rust
pub struct AuthManager { /* Arc<Inner> */ }

impl AuthManager {
    pub fn builder() -> AuthManagerBuilder;
    pub async fn new(storage: Arc<dyn AccountStorage>) -> Result<Self>;

    pub fn register_provider(&self, provider: Arc<dyn AuthProvider>);
    pub fn provider_ids(&self) -> Vec<&'static str>;

    pub async fn add_microsoft(&self) -> Result<Account, AuthError>;
    pub async fn add_microsoft_with_prompt<F>(&self, on_prompt: F) -> Result<Account, AuthError>
    where F: Fn(DeviceCodePrompt) + Send + Sync + 'static;

    pub async fn add_offline(&self, username: &str) -> Result<Account, AuthError>;
    pub async fn remove(&self, account_id: Uuid) -> Result<(), AuthError>;
    pub async fn get_accounts(&self) -> Result<Vec<Account>, AuthError>;
    pub async fn get_account(&self, account_id: Uuid) -> Result<Option<Account>, AuthError>;
    pub async fn refresh(&self, account_id: Uuid) -> Result<Account, AuthError>;

    pub async fn get_active_account(&self) -> Result<Option<Account>, AuthError>;
    pub async fn set_active_account(&self, account_id: Option<Uuid>) -> Result<(), AuthError>;
    pub async fn get_session(&self, account_id: Uuid) -> Result<AuthSession, AuthError>;
}

pub struct AuthManagerBuilder { ... }
impl AuthManagerBuilder {
    pub fn storage(self, storage: Arc<dyn AccountStorage>) -> Self;
    pub fn microsoft_client_id(self, client_id: impl Into<String>) -> Self; // feature microsoft
    pub fn provider(self, provider: Arc<dyn AuthProvider>) -> Self;
    pub async fn build(self) -> Result<AuthManager, AuthError>;
}
```

Семантика:
- `add_microsoft` по умолчанию логирует prompt через `tracing::info!` (без кода? код можно — не секрет)
  и поллит; `add_microsoft_with_prompt` отдаёт prompt в колбэк лаунчера.
- `refresh` — per-account async mutex; если после лока сессия ещё свежая, вернуть аккаунт без сети.
  Оффлайн-аккаунты: `refresh` возвращает `ProviderUnsupported`.
- `get_session` — если MC-токен истёк/скоро истечёт, обновляет; для оффлайна возвращает сессию
  с `MinecraftAccessToken::new("offline")`? Нет: оффлайн-сессии токен не нужен. Возвращаем
  `AuthError::ProviderUnsupported("offline")`? Плохо для лаунчера. Решение: `get_session` для offline
  возвращает `AuthSession` с `expires_at = i64::MAX` и `MinecraftAccessToken` из username?
  Нет, фейковый токен = ложный лицензионный статус.

  **Финал:** `AuthSession` получает `pub license: LicenseStatus`:
  ```rust
  #[non_exhaustive]
  pub enum LicenseStatus { Licensed, Offline, Unknown }
  ```
  У оффлайна `license: Offline`, `minecraft_access_token` — `None` (поле `Option<MinecraftAccessToken>`).
  Для Microsoft — `Some`, `Licensed`. Это честно и не даёт выдать пиратку за лицензию.

- `remove` — удаляет аккаунт + credentials, если он активный — сбрасывает active.
- `list/get` — из storage, обновляют `last_used_at` только при `set_active_account`/`get_session`.

## 8. Ответственность агентов

| Агент | Пишет | Не трогает |
|---|---|---|
| A (core+offline) | `Cargo.toml` (workspace), `crates/auth-core/**`, `crates/auth-offline/**`, `rustfmt.toml` | всё остальное |
| B (microsoft) | `crates/auth-microsoft/**` | core/offline/storage/facade |
| C (storage+facade) | `crates/auth-storage/**`, `crates/auth/**` | core/offline/microsoft |
| D (docs+QA) | `examples/**`, `tests/**`, `README.md`, `LICENSE-*`, `.github/**`, правки по мелочи | публичные API без согласования |

Если агенту нужна правка в чужом крейте — он **не правит**, а пишет в отчёте `BLOCKER: ...`
и тимлид решает.
