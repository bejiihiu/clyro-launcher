//! Minecraft services login (`api.minecraftservices.com`).
//!
//! The identity token from XSTS buys a Minecraft access token. That one is good for
//! a day, which is why the session carries an expiry timestamp.

use auth_core::AuthError;
use serde::Deserialize;

use crate::oauth::{self, MINECRAFT_LOGIN_URL};

/// Default Minecraft token lifetime when the response omits `expires_in`.
const DEFAULT_EXPIRES_IN: i64 = 86_400;

/// Result of a successful Minecraft login.
///
/// `access_token` is a bearer credential: no `Debug` on purpose.
pub(crate) struct MinecraftSession {
    pub(crate) access_token: String,
    pub(crate) expires_in: i64,
}

#[derive(Debug, Deserialize)]
struct LoginResponse {
    access_token: String,
    #[serde(default = "default_expires_in")]
    expires_in: i64,
}

fn default_expires_in() -> i64 {
    DEFAULT_EXPIRES_IN
}

/// Build the JSON body for the login call.
///
/// Kept public inside the crate so the token format can be asserted without a
/// network round trip. Never log the resulting value.
pub(crate) fn login_payload(identity_token: &str) -> serde_json::Value {
    serde_json::json!({ "identityToken": identity_token })
}

/// Exchange an XSTS identity token for a Minecraft access token.
pub(crate) async fn login(
    client: &reqwest::Client,
    identity_token: &str,
) -> Result<MinecraftSession, AuthError> {
    let response = client
        .post(MINECRAFT_LOGIN_URL)
        .json(&login_payload(identity_token))
        .send()
        .await
        .map_err(|err| AuthError::Network(format!("minecraft login request failed: {err}")))?;

    let status = response.status();
    let text = response.text().await.map_err(|err| {
        AuthError::Network(format!("could not read minecraft login response: {err}"))
    })?;

    if !status.is_success() {
        return Err(failure(status.as_u16(), &text));
    }

    parse_login_response(&text)
}

/// Parse the login JSON body.
pub(crate) fn parse_login_response(text: &str) -> Result<MinecraftSession, AuthError> {
    let parsed: LoginResponse = serde_json::from_str(text).map_err(|err| {
        AuthError::MinecraftService(format!("could not parse minecraft login response: {err}"))
    })?;

    if parsed.access_token.is_empty() {
        return Err(AuthError::MinecraftService(
            "minecraft login response is missing the access token".to_string(),
        ));
    }

    Ok(MinecraftSession {
        access_token: parsed.access_token,
        expires_in: parsed.expires_in.max(0),
    })
}

/// Map a failed login.
///
/// The 403 "Invalid app registration" is the one people hit after registering an
/// Azure app on their own: Mojang has to approve it first. Say so instead of
/// dumping a bare status code.
fn failure(status: u16, body: &str) -> AuthError {
    let lower = body.to_ascii_lowercase();
    if status == 403 && lower.contains("invalid app registration") {
        return AuthError::Configuration(
            "the Azure application is not approved by Mojang. Request approval at \
             https://aka.ms/mce-reviewappid and try again once it is granted"
                .to_string(),
        );
    }

    let detail = oauth::short_error(body).unwrap_or_else(|| "no details".to_string());
    AuthError::MinecraftService(format!("HTTP {status}: {detail}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_normal_login() {
        let session =
            parse_login_response(r#"{"access_token":"mc-token","expires_in":86400}"#).unwrap();
        assert_eq!(session.access_token, "mc-token");
        assert_eq!(session.expires_in, 86_400);
    }

    #[test]
    fn missing_expiry_falls_back_to_a_day() {
        let session = parse_login_response(r#"{"access_token":"mc-token"}"#).unwrap();
        assert_eq!(session.expires_in, DEFAULT_EXPIRES_IN);
    }

    #[test]
    fn empty_token_is_rejected() {
        let err = parse_login_response(r#"{"access_token":"","expires_in":10}"#)
            .err()
            .unwrap();
        assert!(matches!(err, AuthError::MinecraftService(_)), "{err}");
    }

    #[test]
    fn invalid_app_registration_is_configuration() {
        let body = r#"{"path":"/authentication/login_with_xbox","errorMessage":"Invalid app registration. Please ensure your Azure application is approved."}"#;
        let err = failure(403, body);
        assert!(matches!(err, AuthError::Configuration(_)), "{err}");
        assert!(err.to_string().contains("mce-reviewappid"), "{err}");
    }

    #[test]
    fn other_failures_keep_the_status() {
        let err = failure(500, "");
        assert!(err.to_string().contains("500"), "{err}");
    }

    #[test]
    fn identity_token_payload_uses_the_contract_field() {
        let payload = login_payload("XBL3.0 x=uhs;token");
        assert_eq!(payload["identityToken"], "XBL3.0 x=uhs;token");
    }
}
