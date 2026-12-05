//! The one HTTP client every CurseForge request goes through.
//!
//! One `reqwest` client per launcher process, one `x-api-key` header read from
//! the OS credential store on demand. The key is never compiled in, never stored
//! on the client, and never put into a URL, log line or error. 429 and 5xx are
//! retried with exponential backoff; a server `Retry-After` pushes the next
//! attempt further out (capped so a broken server cannot park us).
//!
//! Numeric platform ids are discovered instead of hardcoded: the client resolves
//! Minecraft's game id through `/games` and section classes through
//! `/categories?classesOnly=true`, then caches both for the process lifetime.
//! Callers may supply ids explicitly in [`CurseForgeConfig`] to skip discovery.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use backon::{BackoffBuilder, ExponentialBuilder};
use credential_store::{CredentialId, CredentialStore};
use launcher_utils::RetryPolicy;
use pack_core::LoaderType;
use pack_resolver::{ProjectType, SearchQuery};
use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};
use reqwest::redirect;
use serde::de::DeserializeOwned;
use tokio::sync::Mutex;
use url::Url;

use crate::error::CurseForgeError;
use crate::models::{
    ApiResponse, Category, Game, Mod, ModFile, Paginated, SearchSort, SortOrder, loader_to_id,
};

/// Production API root.
pub const DEFAULT_BASE_URL: &str = "https://api.curseforge.com/v1/";

/// User-Agent sent on every request.
pub const USER_AGENT: &str = concat!(
    "ClyroLauncher/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/bejiihiu/clyro-launcher)"
);

/// CurseForge's API key header name.
const API_KEY_HEADER: &str = "x-api-key";

/// Optional section-class ids, when the caller already discovered them.
///
/// Empty fields are discovered through `/categories?classesOnly=true` once per
/// client. Supplying any field switches discovery off for the whole map, so a
/// caller that wants the discovered values should leave this at its default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClassIds {
    /// `Mods` class.
    pub mods: Option<u32>,
    /// `Modpacks` class.
    pub modpacks: Option<u32>,
    /// `Resource Packs` class.
    pub resource_packs: Option<u32>,
    /// `Shaders` class.
    pub shaders: Option<u32>,
    /// `Data Packs` class.
    pub datapacks: Option<u32>,
}

impl ClassIds {
    fn is_empty(self) -> bool {
        self.mods.is_none()
            && self.modpacks.is_none()
            && self.resource_packs.is_none()
            && self.shaders.is_none()
            && self.datapacks.is_none()
    }

    fn insert_into(self, map: &mut BTreeMap<u32, ProjectType>) {
        for (id, project_type) in [
            (self.mods, ProjectType::Mod),
            (self.modpacks, ProjectType::Modpack),
            (self.resource_packs, ProjectType::ResourcePack),
            (self.shaders, ProjectType::ShaderPack),
            (self.datapacks, ProjectType::Datapack),
        ] {
            if let Some(id) = id {
                map.insert(id, project_type);
            }
        }
    }
}

/// Client-wide configuration.
#[derive(Clone)]
pub struct CurseForgeConfig {
    /// API root. Parsed and validated by [`CurseForgeClient::new`].
    pub base_url: String,
    /// `User-Agent` sent on every request.
    pub user_agent: String,
    /// Minecraft's numeric game id. `None` discovers it through `/games`.
    pub game_id: Option<u64>,
    /// Known section-class ids. Empty discovers them through `/categories`.
    pub class_ids: ClassIds,
    /// TCP/TLS connect timeout.
    pub connect_timeout: Duration,
    /// Whole-request timeout, including the body.
    pub request_timeout: Duration,
    /// Maximum redirects before the request fails.
    pub max_redirects: usize,
    /// Refuse bodies larger than this instead of buffering them.
    pub max_body_bytes: usize,
    /// Retry budget for 429/5xx and transient transport failures.
    pub retry: RetryPolicy,
    /// Optional proxy URL (`http`, `https`, `socks5h` or `socks5`). Credentials in
    /// the URL are used for proxy authentication and never printed.
    pub proxy: Option<String>,
}

impl std::fmt::Debug for CurseForgeConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CurseForgeConfig")
            .field("base_url", &self.base_url)
            .field("user_agent", &self.user_agent)
            .field("game_id", &self.game_id)
            .field("class_ids", &self.class_ids)
            .field("connect_timeout", &self.connect_timeout)
            .field("request_timeout", &self.request_timeout)
            .field("max_redirects", &self.max_redirects)
            .field("max_body_bytes", &self.max_body_bytes)
            .field("retry", &self.retry)
            .field("proxy", &self.proxy.as_deref().map(redact_proxy))
            .finish()
    }
}

impl Default for CurseForgeConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_owned(),
            user_agent: USER_AGENT.to_owned(),
            game_id: None,
            class_ids: ClassIds::default(),
            connect_timeout: Duration::from_secs(10),
            request_timeout: Duration::from_secs(60),
            max_redirects: 5,
            max_body_bytes: 16 * 1024 * 1024,
            retry: RetryPolicy::with_max_attempts(4)
                .with_base_delay(Duration::from_millis(250))
                .with_max_delay(Duration::from_secs(10)),
            proxy: None,
        }
    }
}

/// One search page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchPage {
    /// Zero-based first item.
    pub index: u32,
    /// Requested page size, clamped to `1..=50`.
    pub page_size: u32,
    /// Optional category filter.
    pub category_id: Option<u32>,
    /// Sort field.
    pub sort: SearchSort,
    /// Sort direction.
    pub order: SortOrder,
}

impl Default for SearchPage {
    fn default() -> Self {
        Self {
            index: 0,
            page_size: 20,
            category_id: None,
            sort: SearchSort::Relevancy,
            order: SortOrder::Desc,
        }
    }
}

/// Server-side filters for a project's file list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileFilters {
    /// Only files for this Minecraft version.
    pub game_version: Option<String>,
    /// Only files for this loader.
    pub loader: Option<LoaderType>,
}

/// One page of search results.
pub type SearchResults = Paginated<Mod>;

/// One page of a project's files.
pub type FileResults = Paginated<ModFile>;

/// Cached platform ids.
#[derive(Clone, Debug, Default)]
struct Catalog {
    game_id: Option<u64>,
    classes: BTreeMap<u32, ProjectType>,
    classes_loaded: bool,
}

/// Shared HTTP client for CurseForge.
#[derive(Clone)]
pub struct CurseForgeClient {
    inner: Arc<Inner>,
}

struct Inner {
    client: reqwest::Client,
    base: Url,
    credentials: Arc<dyn CredentialStore>,
    key_id: CredentialId,
    retry: RetryPolicy,
    max_body_bytes: usize,
    catalog: Mutex<Catalog>,
}

impl fmt::Debug for CurseForgeClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CurseForgeClient")
            .field("base_url", &self.inner.base)
            .finish_non_exhaustive()
    }
}

impl CurseForgeClient {
    /// Builds the client from explicit configuration and a credential store.
    pub fn new(
        config: CurseForgeConfig,
        credentials: Arc<dyn CredentialStore>,
    ) -> Result<Self, CurseForgeError> {
        if config.user_agent.trim().is_empty() {
            return Err(CurseForgeError::InvalidRequest {
                detail: "the CurseForge User-Agent must identify the launcher".to_owned(),
            });
        }
        if config.user_agent.contains(['\r', '\n']) {
            return Err(CurseForgeError::InvalidRequest {
                detail: "the CurseForge User-Agent must be a single header line".to_owned(),
            });
        }
        if config.max_body_bytes == 0 {
            return Err(CurseForgeError::InvalidRequest {
                detail: "max_body_bytes must be greater than zero".to_owned(),
            });
        }

        let mut base =
            Url::parse(&config.base_url).map_err(|error| CurseForgeError::InvalidRequest {
                detail: format!("invalid CurseForge base URL: {error}"),
            })?;
        if !matches!(base.scheme(), "http" | "https") {
            return Err(CurseForgeError::InvalidRequest {
                detail: "the CurseForge base URL must use http or https".to_owned(),
            });
        }
        if !base.path().ends_with('/') {
            let path = format!("{}/", base.path());
            base.set_path(&path);
        }

        let key_id = CredentialId::api_key(crate::error::PROVIDER_ID).map_err(|error| {
            CurseForgeError::InvalidRequest {
                detail: format!("could not build the CurseForge credential id: {error}"),
            }
        })?;

        let mut builder = reqwest::Client::builder()
            .user_agent(&config.user_agent)
            .connect_timeout(config.connect_timeout)
            .timeout(config.request_timeout)
            .redirect(redirect::Policy::limited(config.max_redirects));
        if let Some(proxy) = build_proxy(&config.proxy)? {
            builder = builder.proxy(proxy);
        }
        let client = builder
            .build()
            .map_err(|error| CurseForgeError::InvalidRequest {
                detail: format!("could not build the CurseForge HTTP client: {error}"),
            })?;

        let classes_loaded = !config.class_ids.is_empty();
        let mut classes = BTreeMap::new();
        config.class_ids.insert_into(&mut classes);
        Ok(Self {
            inner: Arc::new(Inner {
                client,
                base,
                credentials,
                key_id,
                retry: config.retry,
                max_body_bytes: config.max_body_bytes,
                catalog: Mutex::new(Catalog {
                    game_id: config.game_id,
                    classes,
                    classes_loaded,
                }),
            }),
        })
    }

    /// Builds the client with launcher defaults.
    pub fn with_defaults(credentials: Arc<dyn CredentialStore>) -> Result<Self, CurseForgeError> {
        Self::new(CurseForgeConfig::default(), credentials)
    }

    /// API root actually in use.
    pub fn base_url(&self) -> &Url {
        &self.inner.base
    }

    /// Runs one search page.
    pub async fn search_mods(
        &self,
        query: &SearchQuery,
        class_id: Option<u32>,
        page: SearchPage,
    ) -> Result<SearchResults, CurseForgeError> {
        let game_id = self.game_id().await?;
        let mut url = self.endpoint(&["mods", "search"])?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("gameId", &game_id.to_string());
            pairs.append_pair("index", &page.index.to_string());
            pairs.append_pair("pageSize", &page.page_size.clamp(1, 50).to_string());
            pairs.append_pair("sortField", &page.sort.as_u32().to_string());
            pairs.append_pair("sortOrder", page.order.as_str());
            if !query.text.trim().is_empty() {
                pairs.append_pair("searchFilter", &query.text);
            }
            if let Some(version) = query.game_version.as_deref()
                && !version.is_empty()
            {
                pairs.append_pair("gameVersion", version);
            }
            if let Some(loader) = query.loader {
                pairs.append_pair("modLoaderType", &loader_to_id(loader).to_string());
            }
            if let Some(category_id) = page.category_id {
                pairs.append_pair("categoryId", &category_id.to_string());
            }
            if let Some(class_id) = class_id {
                pairs.append_pair("classId", &class_id.to_string());
            }
        }
        self.get_json(
            url,
            Resource {
                kind: "search",
                id: "mods",
            },
        )
        .await
    }

    /// Fetches a project by numeric id or slug.
    pub async fn project(&self, id_or_slug: &str) -> Result<Mod, CurseForgeError> {
        validate_lookup("project", id_or_slug)?;
        let url = self.endpoint(&["mods", id_or_slug])?;
        let response: ApiResponse<Mod> = self
            .get_json(
                url,
                Resource {
                    kind: "project",
                    id: id_or_slug,
                },
            )
            .await?;
        Ok(response.data)
    }

    /// Fetches one page of a project's files.
    pub async fn project_files(
        &self,
        mod_id: u64,
        filters: &FileFilters,
        page: SearchPage,
    ) -> Result<FileResults, CurseForgeError> {
        let id = mod_id.to_string();
        let mut url = self.endpoint(&["mods", &id, "files"])?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("index", &page.index.to_string());
            pairs.append_pair("pageSize", &page.page_size.clamp(1, 50).to_string());
            if let Some(version) = filters.game_version.as_deref()
                && !version.is_empty()
            {
                pairs.append_pair("gameVersion", version);
            }
            if let Some(loader) = filters.loader {
                pairs.append_pair("modLoaderType", &loader_to_id(loader).to_string());
            }
        }
        self.get_json(
            url,
            Resource {
                kind: "files",
                id: &id,
            },
        )
        .await
    }

    /// Fetches one file of a project.
    pub async fn project_file(
        &self,
        mod_id: u64,
        file_id: u64,
    ) -> Result<ModFile, CurseForgeError> {
        let mod_id_text = mod_id.to_string();
        let file_id_text = file_id.to_string();
        let url = self.endpoint(&["mods", &mod_id_text, "files", &file_id_text])?;
        let response: ApiResponse<ModFile> = self
            .get_json(
                url,
                Resource {
                    kind: "file",
                    id: &file_id_text,
                },
            )
            .await?;
        Ok(response.data)
    }

    /// Fetches files by id in one POST.
    pub async fn files_by_ids(&self, file_ids: &[u64]) -> Result<Vec<ModFile>, CurseForgeError> {
        if file_ids.is_empty() {
            return Err(CurseForgeError::InvalidRequest {
                detail: "file lookup needs at least one id".to_owned(),
            });
        }
        let url = self.endpoint(&["mods", "files"])?;
        let body = serde_json::json!({ "fileIds": file_ids });
        let response: ApiResponse<Vec<ModFile>> = self
            .post_json(
                url,
                &body,
                Resource {
                    kind: "file",
                    id: "batch",
                },
            )
            .await?;
        Ok(response.data)
    }

    /// Asks the dedicated endpoint for a download URL.
    ///
    /// The result is short-lived. Store the project/file ids and a hash, never
    /// the URL itself.
    pub async fn file_download_url(
        &self,
        mod_id: u64,
        file_id: u64,
    ) -> Result<Option<String>, CurseForgeError> {
        let mod_id_text = mod_id.to_string();
        let file_id_text = file_id.to_string();
        let url = self.endpoint(&["mods", &mod_id_text, "files", &file_id_text, "download-url"])?;
        let response: ApiResponse<Option<String>> = self
            .get_json(
                url,
                Resource {
                    kind: "file",
                    id: &file_id_text,
                },
            )
            .await?;
        Ok(response.data.filter(|value| !value.trim().is_empty()))
    }

    /// Lists every game CurseForge knows.
    pub async fn games(&self) -> Result<Vec<Game>, CurseForgeError> {
        let url = self.endpoint(&["games"])?;
        let response: ApiResponse<Vec<Game>> = self
            .get_json(
                url,
                Resource {
                    kind: "game",
                    id: "all",
                },
            )
            .await?;
        Ok(response.data)
    }

    /// Lists categories for a game.
    pub async fn categories(
        &self,
        game_id: u64,
        classes_only: bool,
    ) -> Result<Vec<Category>, CurseForgeError> {
        let mut url = self.endpoint(&["categories"])?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("gameId", &game_id.to_string());
            if classes_only {
                pairs.append_pair("classesOnly", "true");
            }
        }
        let response: ApiResponse<Vec<Category>> = self
            .get_json(
                url,
                Resource {
                    kind: "category",
                    id: "all",
                },
            )
            .await?;
        Ok(response.data)
    }

    /// Minecraft's numeric game id, discovered once when not configured.
    pub async fn game_id(&self) -> Result<u64, CurseForgeError> {
        let catalog = self.catalog().await?;
        catalog.game_id.ok_or(CurseForgeError::NotFound {
            kind: "game",
            id: "minecraft".to_owned(),
        })
    }

    /// Section class id for a project type, when the catalog knows it.
    pub async fn class_id_for(&self, project_type: ProjectType) -> Option<u32> {
        let map = self.class_map().await.ok()?;
        map.iter()
            .find_map(|(id, kind)| (*kind == project_type).then_some(*id))
    }

    /// Project type for a section class id.
    pub async fn project_type_for_class(&self, class_id: Option<u32>) -> ProjectType {
        let Some(class_id) = class_id else {
            return ProjectType::Other;
        };
        match self.class_map().await {
            Ok(map) => map.get(&class_id).copied().unwrap_or(ProjectType::Other),
            Err(error) => {
                tracing::debug!(code = error.code(), "could not map a curseforge class id");
                ProjectType::Other
            }
        }
    }

    /// Class id map, with configured values merged over discovered ones.
    pub async fn class_map(&self) -> Result<BTreeMap<u32, ProjectType>, CurseForgeError> {
        Ok(self.catalog().await?.classes)
    }

    async fn catalog(&self) -> Result<Catalog, CurseForgeError> {
        let mut catalog = self.inner.catalog.lock().await;
        if catalog.game_id.is_none() {
            let games = self.games().await?;
            let game = games
                .iter()
                .find(|game| game.slug.eq_ignore_ascii_case("minecraft"))
                .ok_or(CurseForgeError::NotFound {
                    kind: "game",
                    id: "minecraft".to_owned(),
                })?;
            catalog.game_id = Some(game.id);
        }
        if !catalog.classes_loaded {
            let game_id = catalog.game_id.unwrap_or_default();
            let categories = self.categories(game_id, true).await?;
            for category in categories {
                if let Some(project_type) = project_type_from_class(&category) {
                    catalog.classes.insert(category.id, project_type);
                }
            }
            catalog.classes_loaded = true;
        }
        Ok(catalog.clone())
    }

    /// Builds an absolute URL below the API root.
    pub(crate) fn endpoint(&self, segments: &[&str]) -> Result<Url, CurseForgeError> {
        let mut url = self.inner.base.clone();
        {
            let mut path =
                url.path_segments_mut()
                    .map_err(|_| CurseForgeError::InvalidRequest {
                        detail: "the CurseForge base URL cannot be appended to".to_owned(),
                    })?;
            // a base ending in `/` has an empty trailing segment; drop it so
            // joins do not produce `//`
            path.pop_if_empty();
            for segment in segments {
                path.push(segment);
            }
        }
        Ok(url)
    }

    async fn get_json<T>(&self, url: Url, resource: Resource<'_>) -> Result<T, CurseForgeError>
    where
        T: DeserializeOwned,
    {
        let key = self.api_key().await?;
        let build = || {
            self.inner
                .client
                .get(url.clone())
                .header(API_KEY_HEADER, key.clone())
        };
        self.execute(&url, resource, build).await
    }

    async fn post_json<T>(
        &self,
        url: Url,
        body: &serde_json::Value,
        resource: Resource<'_>,
    ) -> Result<T, CurseForgeError>
    where
        T: DeserializeOwned,
    {
        let key = self.api_key().await?;
        let build = || {
            self.inner
                .client
                .post(url.clone())
                .header(API_KEY_HEADER, key.clone())
                .json(body)
        };
        self.execute(&url, resource, build).await
    }

    async fn api_key(&self) -> Result<HeaderValue, CurseForgeError> {
        let secret = self
            .inner
            .credentials
            .get(&self.inner.key_id)
            .await
            .map_err(|error| CurseForgeError::Credential {
                message: error.to_string(),
            })?;
        let Some(secret) = secret else {
            return Err(CurseForgeError::MissingApiKey);
        };
        if secret.is_empty() {
            return Err(CurseForgeError::MissingApiKey);
        }
        HeaderValue::from_str(secret.expose()).map_err(|_| CurseForgeError::InvalidRequest {
            detail: "the stored CurseForge API key is not a valid header value".to_owned(),
        })
    }

    async fn execute<T, F>(
        &self,
        url: &Url,
        resource: Resource<'_>,
        mut build: F,
    ) -> Result<T, CurseForgeError>
    where
        T: DeserializeOwned,
        F: FnMut() -> reqwest::RequestBuilder,
    {
        let attempts = self.inner.retry.attempts();
        let mut delays = backoff(&self.inner.retry);
        let mut attempt: u32 = 1;
        loop {
            let response = match build().send().await {
                Ok(response) => response,
                Err(source) => {
                    let retryable = is_transport_error(&source);
                    let error = CurseForgeError::Network {
                        url: url.to_string(),
                        source,
                    };
                    if !retryable || attempt >= attempts {
                        return Err(error);
                    }
                    let delay = next_delay(&mut delays, &self.inner.retry, None);
                    tracing::warn!(
                        attempt,
                        delay_ms = delay.as_millis(),
                        "curseforge request failed, retrying"
                    );
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                    continue;
                }
            };

            let status = response.status().as_u16();
            match status {
                200..=299 => return self.read_json(url, response).await,
                401 | 403 => {
                    let message = read_error_body(response).await;
                    return Err(CurseForgeError::InvalidApiKey { message });
                }
                404 => {
                    return Err(CurseForgeError::NotFound {
                        kind: resource.kind,
                        id: resource.id.to_owned(),
                    });
                }
                429 => {
                    let retry_after = parse_retry_after(response.headers());
                    let error = CurseForgeError::RateLimited {
                        retry_after_secs: retry_after.map(|delay| delay.as_secs()),
                    };
                    if attempt >= attempts {
                        return Err(error);
                    }
                    let delay = next_delay(&mut delays, &self.inner.retry, retry_after);
                    tracing::warn!(
                        attempt,
                        delay_ms = delay.as_millis(),
                        "curseforge rate limited the request, retrying"
                    );
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                }
                status if (500..=599).contains(&status) => {
                    let retry_after = parse_retry_after(response.headers());
                    let message = read_error_body(response).await;
                    let error = CurseForgeError::Api { status, message };
                    if attempt >= attempts {
                        return Err(error);
                    }
                    let delay = next_delay(&mut delays, &self.inner.retry, retry_after);
                    tracing::warn!(
                        attempt,
                        status,
                        delay_ms = delay.as_millis(),
                        "curseforge server error, retrying"
                    );
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                }
                status => {
                    let message = read_error_body(response).await;
                    return Err(CurseForgeError::Api { status, message });
                }
            }
        }
    }

    async fn read_json<T>(
        &self,
        url: &Url,
        mut response: reqwest::Response,
    ) -> Result<T, CurseForgeError>
    where
        T: DeserializeOwned,
    {
        if let Some(declared) = response.content_length()
            && declared > self.inner.max_body_bytes as u64
        {
            return Err(CurseForgeError::BodyTooLarge {
                url: url.to_string(),
                size: declared,
                limit: self.inner.max_body_bytes,
            });
        }
        let mut body = Vec::new();
        loop {
            let chunk = response
                .chunk()
                .await
                .map_err(|source| CurseForgeError::Network {
                    url: url.to_string(),
                    source,
                })?;
            let Some(chunk) = chunk else {
                break;
            };
            if body.len().saturating_add(chunk.len()) > self.inner.max_body_bytes {
                return Err(CurseForgeError::BodyTooLarge {
                    url: url.to_string(),
                    size: (body.len() + chunk.len()) as u64,
                    limit: self.inner.max_body_bytes,
                });
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&body).map_err(|source| CurseForgeError::Parse {
            url: url.to_string(),
            source,
        })
    }
}

/// One resource in the request log, used to build `NotFound` errors.
#[derive(Clone, Copy)]
struct Resource<'a> {
    kind: &'static str,
    id: &'a str,
}

fn project_type_from_class(category: &Category) -> Option<ProjectType> {
    let slug = category.slug.to_ascii_lowercase();
    let name = category.name.to_ascii_lowercase();
    let token = if slug.is_empty() { name } else { slug };
    if token.contains("modpack") {
        Some(ProjectType::Modpack)
    } else if token.contains("resource") {
        Some(ProjectType::ResourcePack)
    } else if token.contains("shader") {
        Some(ProjectType::ShaderPack)
    } else if token.contains("data") && token.contains("pack") {
        Some(ProjectType::Datapack)
    } else if token == "mods" || token == "mod" {
        Some(ProjectType::Mod)
    } else {
        None
    }
}

fn validate_lookup(kind: &'static str, value: &str) -> Result<(), CurseForgeError> {
    let valid = !value.is_empty()
        && value.len() <= 128
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    if valid {
        Ok(())
    } else {
        Err(CurseForgeError::InvalidRequest {
            detail: format!("`{value}` is not a valid {kind} id or slug"),
        })
    }
}

fn backoff(retry: &RetryPolicy) -> impl Iterator<Item = Duration> {
    let base = retry.base_delay.min(retry.max_delay);
    let builder = ExponentialBuilder::new()
        .with_factor(2.0)
        .with_min_delay(base)
        .with_max_delay(retry.max_delay)
        .with_max_times(retry.attempts().saturating_sub(1) as usize);
    let builder = if retry.jitter {
        builder.with_jitter()
    } else {
        builder
    };
    builder.build()
}

fn next_delay(
    backoff: &mut impl Iterator<Item = Duration>,
    retry: &RetryPolicy,
    retry_after: Option<Duration>,
) -> Duration {
    let base = backoff.next().unwrap_or(retry.max_delay);
    match retry_after {
        Some(server) => server.max(base).min(retry.max_delay),
        None => base.min(retry.max_delay),
    }
}

fn is_transport_error(error: &reqwest::Error) -> bool {
    error.is_timeout() || error.is_connect() || error.is_body()
}

/// `Retry-After` arrives as delta-seconds or an HTTP date.
fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let raw = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(seconds) = raw.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let date = httpdate::parse_http_date(raw).ok()?;
    Some(
        date.duration_since(SystemTime::now())
            .unwrap_or(Duration::ZERO),
    )
}

async fn read_error_body(mut response: reqwest::Response) -> String {
    // never buffer a hostile error body just to make a log line
    let mut buffer = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        let remaining = 1024usize.saturating_sub(buffer.len());
        if remaining == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
        if buffer.len() >= 1024 {
            break;
        }
    }
    let message = String::from_utf8_lossy(&buffer).trim().to_owned();
    if message.is_empty() {
        "request failed".to_owned()
    } else {
        message
    }
}

fn build_proxy(raw: &Option<String>) -> Result<Option<reqwest::Proxy>, CurseForgeError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let url = validate_proxy_url(raw)?;
    let proxy =
        reqwest::Proxy::all(url.as_str()).map_err(|error| CurseForgeError::InvalidRequest {
            detail: format!(
                "could not configure the CurseForge proxy: {}",
                error.without_url()
            ),
        })?;
    Ok(Some(proxy))
}

fn validate_proxy_url(raw: &str) -> Result<Url, CurseForgeError> {
    let url = Url::parse(raw).map_err(|_| CurseForgeError::InvalidRequest {
        detail: "proxy URL is not a valid absolute URL".to_owned(),
    })?;
    if !matches!(url.scheme(), "http" | "https" | "socks5h" | "socks5") {
        return Err(CurseForgeError::InvalidRequest {
            detail: "proxy URL must use http, https, socks5h or socks5".to_owned(),
        });
    }
    if url.host().is_none() {
        return Err(CurseForgeError::InvalidRequest {
            detail: "proxy URL must name a host".to_owned(),
        });
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(CurseForgeError::InvalidRequest {
            detail: "proxy URL must not contain a query or fragment".to_owned(),
        });
    }
    Ok(url)
}

fn redact_proxy(raw: &str) -> String {
    match Url::parse(raw) {
        Ok(url) => {
            let host = url.host_str().unwrap_or("<unknown>");
            match url.port() {
                Some(port) => format!("{}://{host}:{port}", url.scheme()),
                None => format!("{}://{host}", url.scheme()),
            }
        }
        Err(_) => "<invalid proxy>".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_accepts_seconds_and_http_dates() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, "9".parse().expect("header"));
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(9)));
        headers.insert(
            RETRY_AFTER,
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().expect("header"),
        );
        assert_eq!(parse_retry_after(&headers), Some(Duration::ZERO));
    }

    #[test]
    fn lookup_gate_rejects_path_characters() {
        assert!(validate_lookup("project", "create").is_ok());
        assert!(validate_lookup("project", "123456").is_ok());
        assert!(validate_lookup("project", "../etc/passwd").is_err());
        assert!(validate_lookup("project", "a/b").is_err());
        assert!(validate_lookup("project", "").is_err());
    }

    #[test]
    fn class_names_map_to_project_types() {
        let cases = [
            ("mods", "Mods", Some(ProjectType::Mod)),
            ("modpacks", "Modpacks", Some(ProjectType::Modpack)),
            (
                "resource-packs",
                "Resource Packs",
                Some(ProjectType::ResourcePack),
            ),
            ("shaders", "Shaders", Some(ProjectType::ShaderPack)),
            ("data-packs", "Data Packs", Some(ProjectType::Datapack)),
            ("worlds", "Worlds", None),
        ];
        for (slug, name, expected) in cases {
            let category = Category {
                slug: slug.to_owned(),
                name: name.to_owned(),
                ..Category::default()
            };
            assert_eq!(project_type_from_class(&category), expected);
        }
    }

    #[test]
    fn proxy_is_validated_and_redacted() {
        let config = CurseForgeConfig {
            proxy: Some("http://user:secret@proxy.example:8080".to_owned()),
            ..CurseForgeConfig::default()
        };
        let rendered = format!("{config:?}");
        assert!(!rendered.contains("secret"));
        assert!(rendered.contains("http://proxy.example:8080"));

        assert!(build_proxy(&Some("ftp://proxy.example".to_owned())).is_err());
        assert!(
            build_proxy(&Some("socks5h://127.0.0.1:1080".to_owned()))
                .expect("socks5h proxy")
                .is_some()
        );
    }
}
