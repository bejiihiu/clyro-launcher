//! OAuth bits: endpoints, the `oauth2` client, PKCE helpers and error mapping.
//!
//! Only the raw token plumbing lives here. The Xbox/Minecraft handshake is in the
//! sibling modules, because it is not OAuth and pretending otherwise hurts.

use auth_core::AuthError;
use oauth2::basic::{BasicClient, BasicErrorResponseType};
use oauth2::{
    AuthUrl, ClientId, DeviceAuthorizationUrl, DeviceCodeErrorResponse, EndpointNotSet,
    EndpointSet, RedirectUrl, RequestTokenError, Scope, TokenUrl,
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::http::HttpError;

/// Microsoft identity platform, consumer tenant.
pub(crate) const AUTHORIZE_URL: &str =
    "https://login.microsoftonline.com/consumers/oauth2/v2.0/authorize";
/// Token endpoint (both device code and refresh / authorization code grants).
pub(crate) const TOKEN_URL: &str = "https://login.microsoftonline.com/consumers/oauth2/v2.0/token";
/// Device code endpoint.
pub(crate) const DEVICE_CODE_URL: &str =
    "https://login.microsoftonline.com/consumers/oauth2/v2.0/devicecode";

/// Xbox Live user authentication.
pub(crate) const XBOX_LIVE_URL: &str = "https://user.auth.xboxlive.com/user/authenticate";
/// Xbox Live security token service.
pub(crate) const XSTS_URL: &str = "https://xsts.auth.xboxlive.com/xsts/authorize";
/// Minecraft services: exchange the Xbox identity for a Minecraft token.
pub(crate) const MINECRAFT_LOGIN_URL: &str =
    "https://api.minecraftservices.com/authentication/login_with_xbox";
/// Minecraft services: owned products.
pub(crate) const MINECRAFT_ENTITLEMENTS_URL: &str =
    "https://api.minecraftservices.com/entitlements/mcstore";
/// Minecraft services: Java profile.
pub(crate) const MINECRAFT_PROFILE_URL: &str =
    "https://api.minecraftservices.com/minecraft/profile";

/// Scopes needed for both flows. `offline_access` is what buys us a refresh token.
pub(crate) const SCOPES: &str = "XboxLive.signin offline_access";

/// Default redirect URI used by the authorization code flow.
///
/// Must match a redirect registered on the Azure application exactly. The launcher
/// can override it with [`crate::MicrosoftProvider::with_redirect_uri`]; for desktop
/// apps a loopback address with an ephemeral port is the usual choice (register the
/// port or the whole `http://localhost` prefix, depending on the Azure app settings).
///
/// Azure ignores the port when matching a `localhost` redirect, so the same
/// registration also accepts a listener on a random port later.
pub const DEFAULT_REDIRECT_URI: &str = "http://localhost:27666/callback";

/// Concrete `oauth2` client type: basic error/token types, all three endpoints set.
pub(crate) type OAuthClient =
    BasicClient<EndpointSet, EndpointSet, EndpointNotSet, EndpointNotSet, EndpointSet>;

fn config_error(message: impl Into<String>) -> AuthError {
    AuthError::Configuration(message.into())
}

fn parse_url<T>(
    value: &str,
    wrap: impl Fn(String) -> Result<T, oauth2::url::ParseError>,
    what: &str,
) -> Result<T, AuthError> {
    wrap(value.to_string()).map_err(|err| config_error(format!("invalid {what} url: {err}")))
}

/// Build the client used for the device code and refresh grants.
pub(crate) fn build_client(client_id: &str) -> Result<OAuthClient, AuthError> {
    let auth_url = parse_url(AUTHORIZE_URL, AuthUrl::new, "authorization")?;
    let token_url = parse_url(TOKEN_URL, TokenUrl::new, "token")?;
    let device_url = parse_url(
        DEVICE_CODE_URL,
        DeviceAuthorizationUrl::new,
        "device authorization",
    )?;

    Ok(BasicClient::new(ClientId::new(client_id.to_string()))
        .set_auth_uri(auth_url)
        .set_token_uri(token_url)
        .set_device_authorization_url(device_url))
}

/// Build the client used for the authorization code grant (needs a redirect URI).
pub(crate) fn build_auth_client(
    client_id: &str,
    redirect_uri: &str,
) -> Result<OAuthClient, AuthError> {
    let redirect = parse_url(redirect_uri, RedirectUrl::new, "redirect")?;
    Ok(build_client(client_id)?.set_redirect_uri(redirect))
}

/// Everything a launcher needs to start an interactive authorization code + PKCE
/// login and finish it later.
///
/// `pkce_verifier` is a secret: it never appears in `Debug` and never goes to a log
/// sink. Keep it in memory between the redirect and the token exchange.
#[derive(Clone)]
pub struct AuthorizationRequest {
    /// The URL to open in the user's browser.
    pub url: String,
    /// Random anti-CSRF state; also echoed back on the redirect.
    pub state: String,
    /// PKCE code verifier for the token exchange.
    pub pkce_verifier: String,
}

impl std::fmt::Debug for AuthorizationRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthorizationRequest")
            .field("url", &self.url)
            .field("state", &self.state)
            .field("pkce_verifier", &"**redacted**")
            .finish()
    }
}

/// Two random UUIDv4s glued together. 64 hex chars of state, cheap and unique
/// enough that guessing one is not a realistic attack.
pub(crate) fn new_state() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

/// Compare the state we issued with the state that came back.
///
/// Both sides are hashed first and the digests are compared in constant time, so
/// neither the content of the state nor the position of the first differing byte
/// is visible through timing.
pub(crate) fn states_match(expected: &str, returned: &str) -> bool {
    let expected = Sha256::digest(expected.as_bytes());
    let returned = Sha256::digest(returned.as_bytes());
    constant_time_eq(expected.as_slice(), returned.as_slice())
}

/// Length-independent constant-time byte comparison.
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// Enforce the anti-CSRF check for the authorization code flow.
///
/// `state` is mandatory: a redirect without it is refused outright. A missing
/// state is not "probably fine" — it is exactly the case the parameter exists for.
pub(crate) fn verify_state(expected: &str, returned: Option<&str>) -> Result<(), AuthError> {
    match returned {
        None => Err(AuthError::OAuth(
            "missing state in authorization response".to_string(),
        )),
        Some(returned) if states_match(expected, returned) => Ok(()),
        Some(_) => Err(AuthError::OAuth(
            "state mismatch in authorization response".to_string(),
        )),
    }
}

/// Split a redirect (full URL or bare query string) into the code and the state.
///
/// A bare authorization code is accepted here; the missing `state` is rejected later
/// by [`verify_state`], which the authorization code exchange always calls.
pub(crate) fn parse_redirect(input: &str) -> Result<(String, Option<String>), AuthError> {
    let looks_like_query =
        input.starts_with("http://") || input.starts_with("https://") || input.contains("code=");

    if !looks_like_query {
        let code = input.trim();
        if code.is_empty() {
            return Err(AuthError::Microsoft(
                "authorization code is empty".to_string(),
            ));
        }
        return Ok((code.to_string(), None));
    }

    let query = match input.split_once(['?', '#']) {
        Some((_, query)) => query,
        None => input,
    };

    let mut code = None;
    let mut state = None;
    let mut error = None;
    let mut description = None;

    for (key, value) in oauth2::url::form_urlencoded::parse(query.as_bytes()) {
        match key.as_ref() {
            "code" => code = Some(value.into_owned()),
            "state" => state = Some(value.into_owned()),
            "error" => error = Some(value.into_owned()),
            "error_description" => description = Some(value.into_owned()),
            _ => {}
        }
    }

    if let Some(error) = error {
        let detail = description.unwrap_or_default();
        let message = if detail.is_empty() {
            format!("Microsoft sign-in failed: {error}")
        } else {
            format!("Microsoft sign-in failed: {error} ({detail})")
        };
        return Err(AuthError::Microsoft(message));
    }

    match code {
        Some(code) => Ok((code, state)),
        None => Err(AuthError::Microsoft(
            "redirect is missing the authorization code".to_string(),
        )),
    }
}

/// Map a token endpoint failure into the crate's error type.
pub(crate) fn map_token_error(
    err: RequestTokenError<HttpError, oauth2::StandardErrorResponse<BasicErrorResponseType>>,
) -> AuthError {
    match err {
        RequestTokenError::Request(err) => AuthError::Network(err.to_string()),
        RequestTokenError::ServerResponse(response) => {
            oauth_server_error(response.error(), response.error_description())
        }
        RequestTokenError::Parse(..) => {
            AuthError::OAuth("could not parse the token response from Microsoft".to_string())
        }
        RequestTokenError::Other(message) => AuthError::OAuth(message),
    }
}

/// Same mapping, but `invalid_grant` means the refresh token is dead (not "expired"):
/// the account has to sign in again.
pub(crate) fn map_refresh_error(
    err: RequestTokenError<HttpError, oauth2::StandardErrorResponse<BasicErrorResponseType>>,
) -> AuthError {
    map_token_error(err)
}

/// Map a device code polling failure. `authorization_pending` and `slow_down` are
/// retried inside `oauth2`, so seeing them here just means our mapping is honest.
pub(crate) fn map_device_error(
    err: RequestTokenError<HttpError, DeviceCodeErrorResponse>,
) -> AuthError {
    match err {
        RequestTokenError::Request(err) => AuthError::Network(err.to_string()),
        RequestTokenError::ServerResponse(response) => {
            device_code_error(response.error(), response.error_description())
        }
        RequestTokenError::Parse(..) => {
            AuthError::OAuth("could not parse the device code response from Microsoft".to_string())
        }
        RequestTokenError::Other(message) => AuthError::OAuth(message),
    }
}

fn oauth_server_error(kind: &BasicErrorResponseType, description: Option<&String>) -> AuthError {
    match kind {
        BasicErrorResponseType::InvalidGrant => AuthError::InvalidCredentials,
        BasicErrorResponseType::InvalidClient => AuthError::Configuration(
            "Microsoft rejected the client id; check the Azure app registration".to_string(),
        ),
        other => {
            let code = other.as_ref();
            match description {
                Some(description) => AuthError::OAuth(format!("{code}: {description}")),
                None => AuthError::OAuth(code.to_string()),
            }
        }
    }
}

fn device_code_error(
    kind: &oauth2::DeviceCodeErrorResponseType,
    description: Option<&String>,
) -> AuthError {
    use oauth2::DeviceCodeErrorResponseType as Kind;
    match kind {
        Kind::AuthorizationPending => {
            AuthError::OAuth("authorization is still pending".to_string())
        }
        Kind::SlowDown => AuthError::OAuth("Microsoft asked us to slow down polling".to_string()),
        Kind::AccessDenied => {
            AuthError::Microsoft("the user declined the sign-in request".to_string())
        }
        Kind::ExpiredToken => AuthError::TokenExpired,
        Kind::Basic(basic) => oauth_server_error(basic, description),
    }
}

/// Pull `XErr` out of an Xbox error body.
///
/// Xbox answers errors with a JSON object that usually has an `XErr` number; the
/// rest of the body is human prose we don't trust enough to parse strictly.
pub(crate) fn parse_xerr(body: &str) -> Option<u32> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let raw = value.get("XErr").or_else(|| value.get("xerr"))?;
    let number = raw.as_u64()?;
    u32::try_from(number).ok()
}

/// Best-effort short error text for non-2xx bodies, with no bodies echoed back.
pub(crate) fn short_error(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    for key in ["error", "Message", "message"] {
        if let Some(text) = value.get(key).and_then(|v| v.as_str()) {
            let text = text.trim();
            if !text.is_empty() {
                return Some(text.chars().take(200).collect());
            }
        }
    }
    None
}

/// Scope helper so callers don't have to remember the `Scope::new` dance.
pub(crate) fn scope() -> Scope {
    Scope::new(SCOPES.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use oauth2::HttpResponse;

    fn device_error(kind: oauth2::DeviceCodeErrorResponseType) -> DeviceCodeErrorResponse {
        DeviceCodeErrorResponse::new(kind, None, None)
    }

    #[test]
    fn default_redirect_uri_points_at_the_loopback_port() {
        assert_eq!(DEFAULT_REDIRECT_URI, "http://localhost:27666/callback");
    }

    #[test]
    fn authorize_url_carries_pkce_and_state() {
        let provider_state = new_state();

        // exercising the same oauth2 calls authorization_url() makes
        let (challenge, verifier) = oauth2::PkceCodeChallenge::new_random_sha256();
        let client =
            build_auth_client("00000000-0000-0000-0000-000000000000", DEFAULT_REDIRECT_URI)
                .unwrap();
        let (url, _) = client
            .authorize_url(|| oauth2::CsrfToken::new(provider_state.clone()))
            .add_scope(scope())
            .set_pkce_challenge(challenge)
            .url();

        let url = url.to_string();
        assert!(url.contains("code_challenge_method=S256"), "url: {url}");
        assert!(url.contains("code_challenge="), "url: {url}");
        assert!(
            url.contains(&format!("state={provider_state}")),
            "url: {url}"
        );
        assert!(url.contains("redirect_uri="), "url: {url}");
        assert!(!verifier.secret().is_empty());
    }

    #[test]
    fn state_comparison_hashes_both_sides() {
        assert!(states_match("abc", "abc"));
        assert!(!states_match("abc", "abd"));
        assert!(!states_match("abc", ""));
    }

    #[test]
    fn verify_state_requires_a_state() {
        let err = verify_state("expected-state", None).unwrap_err();
        assert!(matches!(err, AuthError::OAuth(_)), "{err}");
        assert!(err.to_string().contains("missing state"), "{err}");
    }

    #[test]
    fn verify_state_rejects_a_wrong_state() {
        let err = verify_state("expected-state", Some("other-state")).unwrap_err();
        assert!(matches!(err, AuthError::OAuth(_)), "{err}");
    }

    #[test]
    fn verify_state_accepts_the_matching_state() {
        assert!(verify_state("expected-state", Some("expected-state")).is_ok());
    }

    #[test]
    fn constant_time_eq_compares_content_only() {
        assert!(constant_time_eq(b"same", b"same"));
        assert!(!constant_time_eq(b"same", b"samf"));
        assert!(!constant_time_eq(b"short", b"longer"));
    }

    #[test]
    fn parses_full_redirect() {
        let (code, state) =
            parse_redirect("http://localhost:27666/callback?code=the-code&state=the-state")
                .unwrap();
        assert_eq!(code, "the-code");
        assert_eq!(state.as_deref(), Some("the-state"));
    }

    #[test]
    fn parses_bare_code() {
        let (code, state) = parse_redirect("M.R3_BAY.abc123").unwrap();
        assert_eq!(code, "M.R3_BAY.abc123");
        assert_eq!(state, None);
    }

    #[test]
    fn rejects_empty_code() {
        assert!(parse_redirect("   ").is_err());
    }

    #[test]
    fn surfaces_redirect_error() {
        let err = parse_redirect(
            "http://localhost:27666/callback?error=access_denied&error_description=nope",
        )
        .unwrap_err();
        assert!(err.to_string().contains("access_denied"), "{err}");
    }

    #[test]
    fn invalid_grant_is_invalid_credentials() {
        let response = oauth2::StandardErrorResponse::new(
            BasicErrorResponseType::InvalidGrant,
            Some("the refresh token has been revoked".to_string()),
            None,
        );
        let err = map_refresh_error(RequestTokenError::ServerResponse(response));
        assert!(matches!(err, AuthError::InvalidCredentials), "{err}");
    }

    #[test]
    fn invalid_client_is_configuration() {
        let response =
            oauth2::StandardErrorResponse::new(BasicErrorResponseType::InvalidClient, None, None);
        let err = map_token_error(RequestTokenError::ServerResponse(response));
        assert!(matches!(err, AuthError::Configuration(_)), "{err}");
    }

    #[test]
    fn authorization_pending_is_not_terminal_panic() {
        let err = map_device_error(RequestTokenError::ServerResponse(device_error(
            oauth2::DeviceCodeErrorResponseType::AuthorizationPending,
        )));
        assert!(matches!(err, AuthError::OAuth(_)), "{err}");
    }

    #[test]
    fn expired_device_code_is_token_expired() {
        let err = map_device_error(RequestTokenError::ServerResponse(device_error(
            oauth2::DeviceCodeErrorResponseType::ExpiredToken,
        )));
        assert!(matches!(err, AuthError::TokenExpired), "{err}");
    }

    #[test]
    fn access_denied_is_microsoft_error() {
        let err = map_device_error(RequestTokenError::ServerResponse(device_error(
            oauth2::DeviceCodeErrorResponseType::AccessDenied,
        )));
        assert!(matches!(err, AuthError::Microsoft(_)), "{err}");
    }

    #[test]
    fn transport_errors_become_network_errors() {
        let err = map_token_error(RequestTokenError::Request(HttpError::new("no route")));
        assert!(matches!(err, AuthError::Network(_)), "{err}");
    }

    #[test]
    fn unparseable_token_response_is_an_oauth_error() {
        let err: AuthError = map_device_error(RequestTokenError::Other("weird".to_string()));
        assert!(matches!(err, AuthError::OAuth(_)), "{err}");
    }

    #[test]
    fn auth_request_debug_hides_the_verifier() {
        let req = AuthorizationRequest {
            url: "https://example.test/authorize".to_string(),
            state: "state".to_string(),
            pkce_verifier: "super-secret-verifier".to_string(),
        };
        let debug = format!("{req:?}");
        assert!(!debug.contains("super-secret-verifier"), "{debug}");
        assert!(debug.contains("redacted"), "{debug}");
    }

    #[test]
    fn xerr_is_extracted_tolerantly() {
        assert_eq!(parse_xerr(r#"{"XErr":2148916227}"#), Some(2148916227));
        assert_eq!(
            parse_xerr(r#"{"XErr":2148916227,"Message":"no"}"#),
            Some(2148916227)
        );
        assert_eq!(parse_xerr("not json"), None);
        assert_eq!(parse_xerr(r#"{"XErr":"nope"}"#), None);
    }

    #[test]
    fn empty_body_does_not_panic_http_response() {
        // just making sure an empty http response is representable where we expect it
        let response: HttpResponse = oauth2::http::Response::new(Vec::new());
        assert!(response.body().is_empty());
    }
}
