//! Microsoft account provider for `minecraft-auth`.
//!
//! The full chain, in order:
//!
//! 1. Microsoft identity platform gives us an access token (device code or
//!    authorization code + PKCE).
//! 2. Xbox Live trades that for an Xbox Live token and a user hash.
//! 3. XSTS trades the Xbox Live token for a token scoped to Minecraft services.
//! 4. Minecraft services trade the XSTS identity token for a Minecraft token.
//! 5. Entitlements decide whether the account actually owns Java Edition.
//! 6. The Java profile gives us the uuid, name and active skin.
//!
//! Tokens never appear in `Debug`, `Display`, logs or error strings. The provider
//! itself is cheap to clone-free share behind an `Arc`; it holds one `reqwest`
//! client and one pending device code slot.

#![forbid(unsafe_code)]

mod entitlement;
mod http;
mod loopback;
mod minecraft;
mod oauth;
mod profile;
mod xbox_live;
mod xsts;

pub use oauth::{AuthorizationRequest, DEFAULT_REDIRECT_URI};

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use auth_core::{
    Account, AccountProvider, AuthError, AuthProvider, AuthSession, DeviceCodePrompt,
    LicenseStatus, MicrosoftAccessToken, MicrosoftRefreshToken, MinecraftAccessToken,
    StoredCredentials,
};
use oauth2::basic::BasicTokenResponse;
use oauth2::{
    AuthorizationCode, CsrfToken, PkceCodeChallenge, PkceCodeVerifier, RefreshToken,
    StandardDeviceAuthorizationResponse, TokenResponse,
};
use secrecy::ExposeSecret;

/// Raised when someone calls [`MicrosoftProvider::poll_device_code`] without a
/// matching [`MicrosoftProvider::request_device_code`] on the same provider value.
const NO_PENDING_DEVICE_CODE: &str =
    "no device code request is pending; call request_device_code first";

/// Microsoft account provider.
///
/// One instance is meant to be shared (`Arc<MicrosoftProvider>`) for the lifetime
/// of the launcher. Only one device code flow can be pending at a time; starting a
/// new one replaces the old one, which is fine because a user only signs in to one
/// account at a time.
pub struct MicrosoftProvider {
    client_id: String,
    http: reqwest::Client,
    redirect_uri: String,
    pending_device_code: Mutex<Option<Arc<StandardDeviceAuthorizationResponse>>>,
}

impl std::fmt::Debug for MicrosoftProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let pending = self
            .pending_device_code
            .lock()
            .map(|slot| slot.is_some())
            .unwrap_or(false);
        f.debug_struct("MicrosoftProvider")
            .field("client_id", &self.client_id)
            .field("redirect_uri", &self.redirect_uri)
            .field("pending_device_code", &pending)
            .finish_non_exhaustive()
    }
}

impl MicrosoftProvider {
    /// Create a provider with a freshly built HTTP client.
    ///
    /// `client_id` is the application (client) id from the Azure app registration.
    pub fn new(client_id: impl Into<String>) -> Self {
        Self {
            client_id: client_id.into(),
            http: http::build_client(),
            redirect_uri: DEFAULT_REDIRECT_URI.to_string(),
            pending_device_code: Mutex::new(None),
        }
    }

    /// Swap in a custom `reqwest` client (proxy, extra headers, tests, …).
    ///
    /// Redirects must stay disabled; pass a client built with
    /// `redirect(reqwest::redirect::Policy::none())`.
    pub fn with_http_client(mut self, http: reqwest::Client) -> Self {
        self.http = http;
        self
    }

    /// Override the redirect URI used by the authorization code flow.
    ///
    /// The value must be registered on the Azure application; otherwise Microsoft
    /// answers the authorize request with a redirect mismatch. Desktop launchers
    /// usually bind a loopback listener on an ephemeral port and pass that exact
    /// `http://127.0.0.1:<port>/…` URI here. Defaults to
    /// [`DEFAULT_REDIRECT_URI`].
    pub fn with_redirect_uri(mut self, uri: impl Into<String>) -> Self {
        self.redirect_uri = uri.into();
        self
    }

    /// Start a device code flow and return the prompt to show the user.
    pub async fn request_device_code(&self) -> Result<DeviceCodePrompt, AuthError> {
        let client = oauth::build_client(&self.client_id)?;
        let http = http::oauth_http(self.http.clone());

        let details: StandardDeviceAuthorizationResponse = client
            .exchange_device_code()
            .add_scope(oauth::scope())
            .request_async(&http)
            .await
            .map_err(oauth::map_token_error)?;

        self.remember_device_code(&details);
        Ok(prompt_from(&details))
    }

    /// Poll the token endpoint until the user finishes (or the code expires).
    ///
    /// The polling itself (including `authorization_pending`, `slow_down` and the
    /// overall `expires_in` timeout) is handled by `oauth2`; we only translate the
    /// final outcome.
    pub async fn poll_device_code(
        &self,
        prompt: &DeviceCodePrompt,
    ) -> Result<AuthSession, AuthError> {
        let details = self
            .pending_device_code()
            .ok_or_else(|| AuthError::Configuration(NO_PENDING_DEVICE_CODE.to_string()))?;

        if details.user_code().secret().as_str() != prompt.user_code {
            return Err(AuthError::Configuration(
                "this prompt does not match the pending device code request".to_string(),
            ));
        }

        let client = oauth::build_client(&self.client_id)?;
        let http = http::oauth_http(self.http.clone());

        let token: BasicTokenResponse = client
            .exchange_device_access_token(&details)
            .request_async(&http, |delay| tokio::time::sleep(delay), None)
            .await
            .map_err(oauth::map_device_error)?;

        // the device code is single use; don't leave it lying around
        self.forget_device_code();

        self.finish_login(&token, None, None).await
    }

    /// Device code flow with a callback instead of a log line.
    pub async fn authenticate_with_device_code<F>(
        &self,
        on_prompt: F,
    ) -> Result<AuthSession, AuthError>
    where
        F: FnOnce(&DeviceCodePrompt) + Send,
    {
        let prompt = self.request_device_code().await?;
        on_prompt(&prompt);
        self.poll_device_code(&prompt).await
    }

    /// Build an authorization code + PKCE request for launchers with a local
    /// HTTP listener.
    ///
    /// The URL already carries `code_challenge_method=S256` and a random `state`.
    /// It also carries the configured redirect URI; register that exact value on the
    /// Azure application (a loopback address with an ephemeral port is fine for
    /// desktop apps). Show the URL to the user (or open it), then pass the full
    /// redirect to [`Self::exchange_authorization_code`].
    pub fn authorization_url(&self) -> Result<AuthorizationRequest, AuthError> {
        let client = oauth::build_auth_client(&self.client_id, &self.redirect_uri)?;
        let state = oauth::new_state();
        let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();

        let (url, returned_state) = client
            .authorize_url(|| CsrfToken::new(state))
            .add_scope(oauth::scope())
            .set_pkce_challenge(challenge)
            .url();

        Ok(AuthorizationRequest {
            url: url.to_string(),
            state: returned_state.secret().to_string(),
            pkce_verifier: verifier.secret().to_string(),
        })
    }

    /// Finish the authorization code flow.
    ///
    /// `code` may be the raw authorization code, the full redirect URL or its query
    /// string. The returned `state` is mandatory and is compared with the one we
    /// issued (SHA-256 digests, constant-time compare); a missing or different state
    /// aborts before any token exchange.
    pub async fn exchange_authorization_code(
        &self,
        request: &AuthorizationRequest,
        code: &str,
    ) -> Result<AuthSession, AuthError> {
        let (code, returned_state) = oauth::parse_redirect(code)?;
        oauth::verify_state(&request.state, returned_state.as_deref())?;

        let client = oauth::build_auth_client(&self.client_id, &self.redirect_uri)?;
        let authorization_code = AuthorizationCode::new(code);
        let verifier = PkceCodeVerifier::new(request.pkce_verifier.clone());
        let http = http::oauth_http(self.http.clone());

        let token: BasicTokenResponse = client
            .exchange_code(authorization_code)
            .set_pkce_verifier(verifier)
            .request_async(&http)
            .await
            .map_err(oauth::map_token_error)?;

        self.finish_login(&token, None, None).await
    }

    /// Authorization code + PKCE with a local loopback listener.
    ///
    /// The listener binds `127.0.0.1:<port>` from the configured redirect URI
    /// ([`Self::with_redirect_uri`], default [`DEFAULT_REDIRECT_URI`], port 27666). The
    /// authorize URL is built and handed to `on_url`; the launcher opens it in a browser.
    /// This method then accepts a single `GET` on the redirect path, checks the state,
    /// answers the browser with a small page and exchanges the code for a session.
    ///
    /// The library never launches a browser itself, so `on_url` is the place to do it.
    /// Only `GET` on the configured path counts; anything else (favicon, `/`, a probe)
    /// gets a `404` and the listener keeps waiting, up to ten unrelated requests.
    /// Waiting is bounded by five minutes.
    ///
    /// The code and the tokens are never logged.
    pub async fn authenticate_with_browser<F>(&self, on_url: F) -> Result<AuthSession, AuthError>
    where
        F: FnOnce(&str) + Send,
    {
        let endpoint = loopback::CallbackEndpoint::parse(&self.redirect_uri)?;
        let listener = loopback::bind_callback_listener(&endpoint).await?;
        let request = self.authorization_url()?;

        on_url(&request.url);

        let query = loopback::accept_callback(listener, &endpoint, &request.state).await?;
        self.exchange_authorization_code(&request, &query).await
    }

    /// Run the Xbox/Minecraft part of the chain for an already obtained Microsoft
    /// access token.
    ///
    /// Useful when the launcher handles the OAuth dance itself but still wants the
    /// rest of the flow (and the entitlement check) from here.
    pub async fn exchange_microsoft_code(
        &self,
        microsoft_access: &MicrosoftAccessToken,
    ) -> Result<AuthSession, AuthError> {
        self.finish_login_with(microsoft_access.expose(), None, None)
            .await
    }

    /// Check a returned OAuth `state` against the one issued in
    /// [`Self::authorization_url`]. Both sides are hashed before comparison.
    pub fn state_matches(&self, expected: &str, returned: &str) -> bool {
        oauth::states_match(expected, returned)
    }

    fn remember_device_code(&self, details: &StandardDeviceAuthorizationResponse) {
        if let Ok(mut slot) = self.pending_device_code.lock() {
            *slot = Some(Arc::new(details.clone()));
        }
    }

    fn pending_device_code(&self) -> Option<Arc<StandardDeviceAuthorizationResponse>> {
        self.pending_device_code
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(Arc::clone))
    }

    fn forget_device_code(&self) {
        if let Ok(mut slot) = self.pending_device_code.lock() {
            *slot = None;
        }
    }

    /// Turn an OAuth token response into a full session.
    async fn finish_login(
        &self,
        token: &BasicTokenResponse,
        account: Option<&Account>,
        previous_refresh: Option<String>,
    ) -> Result<AuthSession, AuthError> {
        let microsoft_access = token.access_token().secret().to_string();
        let refresh = token
            .refresh_token()
            .map(|refresh| refresh.secret().to_string())
            .or(previous_refresh);

        self.finish_login_with(&microsoft_access, account, refresh)
            .await
    }

    async fn finish_login_with(
        &self,
        microsoft_access: &str,
        account: Option<&Account>,
        refresh_token: Option<String>,
    ) -> Result<AuthSession, AuthError> {
        let xbox = xbox_live::authenticate(&self.http, microsoft_access).await?;
        let xsts = xsts::authorize(&self.http, &xbox.token).await?;

        // the user hash should be the same at both stages; if it isn't, something
        // very strange happened upstream and the identity token would be useless
        if xsts.user_hash() != xbox.user_hash {
            return Err(AuthError::Xsts(
                "xsts user hash does not match the xbox live one".to_string(),
            ));
        }

        let identity = xsts.identity_token();
        let minecraft = minecraft::login(&self.http, identity.expose_secret()).await?;

        // no license, no session — the rest of the chain is pointless
        entitlement::require_java(&self.http, &minecraft.access_token).await?;
        let profile = profile::fetch(&self.http, &minecraft.access_token).await?;

        let expires_at = auth_core::now_unix().saturating_add(minecraft.expires_in);
        let minecraft_token = MinecraftAccessToken::new(minecraft.access_token);
        let user_hash = xsts.user_hash().to_string();

        let account = match account {
            Some(existing) => {
                let mut account = existing.clone();
                account.profile = profile;
                account
            }
            None => Account::new(AccountProvider::Microsoft, profile),
        };

        Ok(AuthSession {
            account,
            minecraft_access_token: Some(minecraft_token.clone()),
            expires_at,
            credentials: StoredCredentials {
                microsoft_refresh_token: refresh_token.map(MicrosoftRefreshToken::new),
                minecraft_access_token: Some(minecraft_token),
                minecraft_expires_at: Some(expires_at),
                xbox_user_hash: Some(user_hash),
            },
            license: LicenseStatus::Licensed,
        })
    }
}

/// Build the user-facing prompt from the oauth2 response.
fn prompt_from(details: &StandardDeviceAuthorizationResponse) -> DeviceCodePrompt {
    let verification_uri = details.verification_uri().as_str().to_string();
    let user_code = details.user_code().secret().to_string();
    DeviceCodePrompt {
        message: format!(
            "Open {verification_uri} and enter the code {user_code} to sign in to Microsoft."
        ),
        verification_uri,
        user_code,
        expires_in: details.expires_in(),
    }
}

#[async_trait]
impl AuthProvider for MicrosoftProvider {
    fn id(&self) -> &'static str {
        "microsoft"
    }

    fn provider(&self) -> AccountProvider {
        AccountProvider::Microsoft
    }

    /// Interactive login: device code flow, prompt goes to the log.
    ///
    /// The user code is not a secret (it is meant to be read aloud to a human), but
    /// tokens are never logged.
    async fn authenticate(&self) -> Result<AuthSession, AuthError> {
        self.authenticate_with_device_code(|prompt| {
            tracing::info!(
                verification_uri = %prompt.verification_uri,
                user_code = %prompt.user_code,
                "microsoft sign-in: open the url and enter the code"
            );
        })
        .await
    }

    /// Refresh a stored Microsoft refresh token through the whole chain.
    ///
    /// A missing refresh token or an `invalid_grant` answer means the account has to
    /// sign in again, hence `InvalidCredentials` rather than `TokenExpired`.
    async fn refresh(
        &self,
        account: &Account,
        credentials: &StoredCredentials,
    ) -> Result<AuthSession, AuthError> {
        let refresh = credentials
            .microsoft_refresh_token
            .as_ref()
            .ok_or(AuthError::InvalidCredentials)?;

        let client = oauth::build_client(&self.client_id)?;
        let refresh_token = RefreshToken::new(refresh.expose().to_string());
        let http = http::oauth_http(self.http.clone());

        let token: BasicTokenResponse = client
            .exchange_refresh_token(&refresh_token)
            .add_scope(oauth::scope())
            .request_async(&http)
            .await
            .map_err(oauth::map_refresh_error)?;

        // if Microsoft rotates nothing, keep the old refresh token around
        self.finish_login(&token, Some(account), Some(refresh.expose().to_string()))
            .await
    }

    async fn authenticate_with_prompt(
        &self,
        on_prompt: &(dyn Fn(DeviceCodePrompt) + Send + Sync),
    ) -> Result<AuthSession, AuthError> {
        let prompt = self.request_device_code().await?;
        on_prompt(prompt.clone());
        self.poll_device_code(&prompt).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use auth_core::XstsToken;

    #[test]
    fn provider_debug_redacts_pending_state() {
        let provider = MicrosoftProvider::new("client-id");
        let debug = format!("{provider:?}");
        assert!(debug.contains("client-id"));
        assert!(debug.contains("pending_device_code"));
    }

    #[test]
    fn tokens_do_not_leak_their_value_in_debug() {
        let access = MinecraftAccessToken::new("super-secret-mc-token");
        let debug = format!("{access:?}");
        assert!(!debug.contains("super-secret-mc-token"), "{debug}");

        let xsts = XstsToken::new("super-secret-xsts-token", "uhs");
        let debug = format!("{xsts:?}");
        assert!(!debug.contains("super-secret-xsts-token"), "{debug}");
    }

    #[test]
    fn identity_token_has_the_documented_shape() {
        let xsts = XstsToken::new("xsts-value", "user-hash");
        let identity = xsts.identity_token();
        assert_eq!(identity.expose_secret(), "XBL3.0 x=user-hash;xsts-value");
    }

    #[tokio::test]
    async fn poll_without_a_pending_request_is_a_configuration_error() {
        let provider = MicrosoftProvider::new("client-id");
        let prompt = DeviceCodePrompt {
            verification_uri: "https://microsoft.com/link".to_string(),
            user_code: "ABC-123".to_string(),
            expires_in: std::time::Duration::from_secs(900),
            message: "…".to_string(),
        };
        let err = provider.poll_device_code(&prompt).await.unwrap_err();
        assert!(matches!(err, AuthError::Configuration(_)), "{err}");
    }

    #[test]
    fn state_matches_is_exposed() {
        let provider = MicrosoftProvider::new("client-id");
        assert!(provider.state_matches("abc", "abc"));
        assert!(!provider.state_matches("abc", "xyz"));
    }

    #[test]
    fn custom_redirect_uri_lands_in_the_authorize_url() {
        let provider = MicrosoftProvider::new("client-id")
            .with_redirect_uri("http://127.0.0.1:51234/callback");
        let request = provider.authorization_url().unwrap();
        let url = &request.url;
        assert!(url.contains("redirect_uri="), "url: {url}");
        assert!(url.contains("127.0.0.1"), "url: {url}");
        assert!(url.contains("51234"), "url: {url}");
    }

    #[test]
    fn default_authorize_url_uses_port_27666() {
        let provider = MicrosoftProvider::new("client-id");
        let request = provider.authorization_url().unwrap();
        assert!(
            request.url.contains("redirect_uri="),
            "url: {}",
            request.url
        );
        assert!(request.url.contains("27666"), "url: {}", request.url);
    }
}
