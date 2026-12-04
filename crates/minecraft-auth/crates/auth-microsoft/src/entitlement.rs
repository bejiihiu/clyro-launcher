//! Minecraft entitlements (`/entitlements/mcstore`).
//!
//! Owning the game is checked here, once, right after login. Everything downstream
//! (profile, launch) assumes a licensed account.

use auth_core::AuthError;
use serde::Deserialize;

use crate::oauth::{self, MINECRAFT_ENTITLEMENTS_URL};

#[derive(Debug, Deserialize)]
struct Entitlements {
    #[serde(default)]
    items: Vec<Entitlement>,
}

#[derive(Debug, Deserialize)]
struct Entitlement {
    #[serde(default)]
    name: String,
}

/// Product names that mean "this account owns Java Edition".
const JAVA_PRODUCTS: [&str; 2] = ["product_minecraft", "game_minecraft"];

/// Check the mcstore payload for a Java Edition entitlement.
pub(crate) fn owns_java(text: &str) -> Result<bool, AuthError> {
    let parsed: Entitlements = serde_json::from_str(text).map_err(|err| {
        AuthError::MinecraftService(format!("could not parse entitlements response: {err}"))
    })?;

    Ok(parsed
        .items
        .iter()
        .any(|item| JAVA_PRODUCTS.contains(&item.name.as_str())))
}

/// Fetch entitlements and require Java Edition ownership.
pub(crate) async fn require_java(
    client: &reqwest::Client,
    minecraft_access_token: &str,
) -> Result<(), AuthError> {
    let response = client
        .get(MINECRAFT_ENTITLEMENTS_URL)
        .bearer_auth(minecraft_access_token)
        .send()
        .await
        .map_err(|err| AuthError::Network(format!("entitlements request failed: {err}")))?;

    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|err| AuthError::Network(format!("could not read entitlements: {err}")))?;

    if !status.is_success() {
        if status.as_u16() == 401 {
            return Err(AuthError::InvalidCredentials);
        }
        let detail = oauth::short_error(&text).unwrap_or_else(|| "no details".to_string());
        return Err(AuthError::MinecraftService(format!(
            "entitlements: HTTP {}: {detail}",
            status.as_u16()
        )));
    }

    if owns_java(&text)? {
        Ok(())
    } else {
        // лицензия не нашлась: игра-то всё равно запустится, но совесть останется
        // на триал-версии, которая напоминает о себе каждые пять минут
        Err(AuthError::EntitlementMissing)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn product_minecraft_counts() {
        let body = r#"{"items":[{"name":"product_minecraft","signature":"x"}]}"#;
        assert!(owns_java(body).unwrap());
    }

    #[test]
    fn game_minecraft_counts() {
        let body = r#"{"items":[{"name":"game_minecraft","signature":"x"}]}"#;
        assert!(owns_java(body).unwrap());
    }

    #[test]
    fn other_products_do_not_count() {
        let body = r#"{"items":[{"name":"product_game_pass_ultimate"},{"name":"legacy"}]}"#;
        assert!(!owns_java(body).unwrap());
    }

    #[test]
    fn empty_store_does_not_count() {
        assert!(!owns_java(r#"{"items":[]}"#).unwrap());
    }

    #[test]
    fn junk_is_an_error_not_a_false_positive() {
        let err = owns_java("not json").unwrap_err();
        assert!(matches!(err, AuthError::MinecraftService(_)), "{err}");
    }
}
