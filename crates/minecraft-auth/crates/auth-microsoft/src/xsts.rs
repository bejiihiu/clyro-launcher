//! Xbox Live security token service (`xsts.auth.xboxlive.com`).
//!
//! Swaps an Xbox Live token for an XSTS token scoped to Minecraft services. The
//! 401 responses here are the interesting part: they carry an `XErr` number that
//! says *why* the account can't get in (banned, no Xbox profile, kids account, …).

use auth_core::{AuthError, XstsToken};
use serde::Deserialize;

use crate::oauth::{self, XSTS_URL};

#[derive(Debug, Deserialize)]
struct XstsResponse {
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

/// Authorize the Xbox Live token against the retail sandbox for Minecraft.
pub(crate) async fn authorize(
    client: &reqwest::Client,
    xbox_live_token: &str,
) -> Result<XstsToken, AuthError> {
    let body = serde_json::json!({
        "Properties": {
            "SandboxId": "RETAIL",
            "UserTokens": [xbox_live_token],
        },
        "RelyingParty": "rp://api.minecraftservices.com/",
        "TokenType": "JWT",
    });

    let response = client
        .post(XSTS_URL)
        .json(&body)
        .send()
        .await
        .map_err(|err| AuthError::Network(format!("xsts request failed: {err}")))?;

    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|err| AuthError::Network(format!("could not read xsts response: {err}")))?;

    if !status.is_success() {
        return Err(failure(status.as_u16(), &text));
    }

    parse_response(&text)
}

/// Parse a successful XSTS body into the core token type.
pub(crate) fn parse_response(text: &str) -> Result<XstsToken, AuthError> {
    let parsed: XstsResponse = serde_json::from_str(text)
        .map_err(|err| AuthError::Xsts(format!("could not parse xsts response: {err}")))?;

    let user_hash = parsed
        .display_claims
        .xui
        .into_iter()
        .find_map(|claim| (!claim.uhs.is_empty()).then_some(claim.uhs))
        .ok_or_else(|| AuthError::Xsts("xsts response is missing the user hash".to_string()))?;

    if parsed.token.is_empty() {
        return Err(AuthError::Xsts(
            "xsts response is missing the token".to_string(),
        ));
    }

    Ok(XstsToken::new(parsed.token, user_hash))
}

/// Turn an XSTS failure body into a human error.
///
/// `XErr` is the only machine-readable bit in there, and the core crate owns the
/// number-to-text table, so we just hand it over.
pub(crate) fn failure(status: u16, body: &str) -> AuthError {
    if let Some(xerr) = oauth::parse_xerr(body) {
        return auth_core::xsts_error_from_xerr(xerr);
    }
    let detail = oauth::short_error(body).unwrap_or_else(|| "no details".to_string());
    AuthError::Xsts(format!("HTTP {status}: {detail}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
        "Token": "xsts-token",
        "DisplayClaims": { "xui": [ { "uhs": "uhs-value" } ] }
    }"#;

    // the six XErr numbers the docs actually enumerate. all of them have to map
    // to a real explanation instead of the generic fallback.
    const KNOWN_XERR: [u32; 6] = [
        2_148_916_227, // banned
        2_148_916_233, // no xbox profile yet
        2_148_916_235, // xbox live unavailable in this country
        2_148_916_236, // adult verification required
        2_148_916_237, // adult verification required (second flavour)
        2_148_916_238, // child account, needs a family
    ];

    #[test]
    fn parses_token_and_hash() {
        let token = parse_response(SAMPLE).unwrap();
        assert_eq!(token.expose(), "xsts-token");
        assert_eq!(token.user_hash(), "uhs-value");
    }

    #[test]
    fn empty_claims_are_rejected() {
        let err = parse_response(r#"{"Token":"t","DisplayClaims":{"xui":[]}}"#).unwrap_err();
        assert!(matches!(err, AuthError::Xsts(_)), "{err}");
    }

    #[test]
    fn all_six_xerr_codes_map_to_something_human() {
        let fallback = "HTTP 401: no details";
        for code in KNOWN_XERR {
            let body = format!(r#"{{"XErr":{code},"Message":"x","Redirect":"https://x"}}"#);
            let err = failure(401, &body);
            match &err {
                AuthError::XboxLive(_) | AuthError::Xsts(_) | AuthError::Microsoft(_) => {}
                other => panic!("unexpected mapping for {code}: {other}"),
            }
            let text = err.to_string();
            assert!(!text.is_empty(), "code {code} produced an empty message");
            assert!(
                !text.contains(fallback),
                "code {code} fell back to {fallback}"
            );
            assert!(
                !auth_core::describe_xerr(code).is_empty(),
                "code {code} has no description"
            );
        }
    }

    #[test]
    fn unknown_xerr_still_maps() {
        let err = failure(401, r#"{"XErr":1,"Message":"mystery"}"#);
        assert!(matches!(
            err,
            AuthError::XboxLive(_) | AuthError::Xsts(_) | AuthError::Microsoft(_)
        ));
    }

    #[test]
    fn plain_failure_keeps_status() {
        let err = failure(503, r#"{"Message":"service down"}"#);
        assert!(err.to_string().contains("503"), "{err}");
    }
}
