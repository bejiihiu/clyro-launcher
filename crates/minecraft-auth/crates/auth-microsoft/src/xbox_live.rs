//! Xbox Live user authentication (`user.auth.xboxlive.com`).
//!
//! Takes a Microsoft access token, returns an Xbox Live token plus the user hash
//! (`uhs`) that XSTS and Minecraft need later.

use auth_core::AuthError;
use serde::Deserialize;

use crate::oauth::{self, XBOX_LIVE_URL};

/// A successful Xbox Live authentication.
///
/// `token` is a bearer credential, so no `Debug` here on purpose.
pub(crate) struct XboxTicket {
    pub(crate) token: String,
    pub(crate) user_hash: String,
}

#[derive(Debug, Deserialize)]
struct XboxLiveResponse {
    #[serde(rename = "Token")]
    token: String,
    #[serde(rename = "DisplayClaims")]
    display_claims: DisplayClaims,
}

#[derive(Debug, Deserialize)]
struct DisplayClaims {
    #[serde(default)]
    xui: Vec<XuiClaim>,
}

#[derive(Debug, Deserialize)]
struct XuiClaim {
    #[serde(default)]
    uhs: String,
}

/// Authenticate against Xbox Live with an RPS ticket built from the MS token.
pub(crate) async fn authenticate(
    client: &reqwest::Client,
    microsoft_access_token: &str,
) -> Result<XboxTicket, AuthError> {
    let body = serde_json::json!({
        "Properties": {
            "AuthMethod": "RPS",
            "SiteName": "user.auth.xboxlive.com",
            "RpsTicket": format!("d={microsoft_access_token}"),
        },
        "RelyingParty": "http://auth.xboxlive.com",
        "TokenType": "JWT",
    });

    let response = client
        .post(XBOX_LIVE_URL)
        .json(&body)
        .send()
        .await
        .map_err(|err| AuthError::Network(format!("xbox live request failed: {err}")))?;

    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|err| AuthError::Network(format!("could not read xbox live response: {err}")))?;

    if !status.is_success() {
        return Err(failure(status.as_u16(), &text));
    }

    parse_response(&text)
}

/// Parse the Xbox Live JSON body. Kept separate so tests can hit it offline.
pub(crate) fn parse_response(text: &str) -> Result<XboxTicket, AuthError> {
    let parsed: XboxLiveResponse = serde_json::from_str(text)
        .map_err(|err| AuthError::XboxLive(format!("could not parse xbox live response: {err}")))?;

    let user_hash = parsed
        .display_claims
        .xui
        .into_iter()
        .find_map(|claim| (!claim.uhs.is_empty()).then_some(claim.uhs))
        .ok_or_else(|| {
            AuthError::XboxLive("xbox live response is missing the user hash".to_string())
        })?;

    if parsed.token.is_empty() {
        return Err(AuthError::XboxLive(
            "xbox live response is missing the token".to_string(),
        ));
    }

    Ok(XboxTicket {
        token: parsed.token,
        user_hash,
    })
}

fn failure(status: u16, body: &str) -> AuthError {
    if let Some(xerr) = oauth::parse_xerr(body) {
        return auth_core::xsts_error_from_xerr(xerr);
    }
    let detail = oauth::short_error(body).unwrap_or_else(|| "no details".to_string());
    AuthError::XboxLive(format!("HTTP {status}: {detail}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
        "IssueInstant": "2026-12-04T00:00:00Z",
        "NotAfter": "2026-12-18T00:00:00Z",
        "Token": "xbl-token-value",
        "DisplayClaims": { "xui": [ { "uhs": "1234567890" } ] }
    }"#;

    #[test]
    fn parses_token_and_user_hash() {
        let ticket = parse_response(SAMPLE).unwrap();
        assert_eq!(ticket.token, "xbl-token-value");
        assert_eq!(ticket.user_hash, "1234567890");
    }

    #[test]
    fn missing_claims_is_an_error() {
        let err = parse_response(r#"{"Token":"abc","DisplayClaims":{"xui":[]}}"#)
            .err()
            .unwrap();
        assert!(matches!(err, AuthError::XboxLive(_)), "{err}");
    }

    #[test]
    fn missing_token_is_an_error() {
        let err = parse_response(r#"{"Token":"","DisplayClaims":{"xui":[{"uhs":"u"}]}}"#)
            .err()
            .unwrap();
        assert!(matches!(err, AuthError::XboxLive(_)), "{err}");
    }

    #[test]
    fn error_body_with_xerr_maps_through_core() {
        let err = failure(401, r#"{"XErr":2148916238,"Message":"child account"}"#);
        assert_eq!(
            err.to_string(),
            auth_core::xsts_error_from_xerr(2148916238).to_string()
        );
    }

    #[test]
    fn error_body_without_details_still_reports_status() {
        let err = failure(500, "");
        assert!(err.to_string().contains("500"), "{err}");
    }
}
