//! Minecraft Java profile (`/minecraft/profile`).
//!
//! The response has the UUID, the name and a list of skins. We keep the active skin
//! URL (or the first one if nothing is marked active) and throw the rest away.

use auth_core::{AuthError, MinecraftProfile};
use serde::Deserialize;
use uuid::Uuid;

use crate::oauth::{self, MINECRAFT_PROFILE_URL};

#[derive(Debug, Deserialize)]
struct ProfileResponse {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    skins: Vec<Skin>,
}

#[derive(Debug, Deserialize)]
struct Skin {
    #[serde(default)]
    state: String,
    #[serde(default)]
    url: String,
}

/// Parse the profile JSON into the core profile type.
pub(crate) fn parse_profile(text: &str) -> Result<MinecraftProfile, AuthError> {
    let parsed: ProfileResponse = serde_json::from_str(text).map_err(|err| {
        AuthError::MinecraftService(format!("could not parse minecraft profile: {err}"))
    })?;

    // `id` comes both hyphenated and plain depending on who is answering; the uuid
    // crate understands all of those spellings.
    let uuid = Uuid::parse_str(parsed.id.trim())
        .map_err(|_| AuthError::InvalidProfile("profile id is not a valid uuid".to_string()))?;

    let username = parsed.name.trim().to_string();
    auth_core::validate_username(&username)
        .map_err(|err| AuthError::InvalidProfile(format!("bad profile name: {err}")))?;

    let skin = pick_skin(&parsed.skins);

    Ok(MinecraftProfile {
        uuid,
        username,
        skin,
    })
}

/// Active skin first, then whatever else has a URL, then nothing.
fn pick_skin(skins: &[Skin]) -> Option<String> {
    let active = skins
        .iter()
        .find(|skin| skin.state.eq_ignore_ascii_case("ACTIVE") && !skin.url.is_empty());
    active
        .or_else(|| skins.iter().find(|skin| !skin.url.is_empty()))
        .map(|skin| skin.url.clone())
}

/// Fetch and parse the Java profile.
pub(crate) async fn fetch(
    client: &reqwest::Client,
    minecraft_access_token: &str,
) -> Result<MinecraftProfile, AuthError> {
    let response = client
        .get(MINECRAFT_PROFILE_URL)
        .bearer_auth(minecraft_access_token)
        .send()
        .await
        .map_err(|err| AuthError::Network(format!("profile request failed: {err}")))?;

    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|err| AuthError::Network(format!("could not read profile: {err}")))?;

    if !status.is_success() {
        match status.as_u16() {
            401 => return Err(AuthError::InvalidCredentials),
            404 => {
                return Err(AuthError::InvalidProfile(
                    "the account has no minecraft java profile".to_string(),
                ));
            }
            _ => {
                let detail = oauth::short_error(&text).unwrap_or_else(|| "no details".to_string());
                return Err(AuthError::MinecraftService(format!(
                    "profile: HTTP {}: {detail}",
                    status.as_u16()
                )));
            }
        }
    }

    parse_profile(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hyphenated_uuid() {
        let body = r#"{"id":"069a79f4-44e9-4726-a5be-fca90e38aaf5","name":"Notch","skins":[]}"#;
        let profile = parse_profile(body).unwrap();
        assert_eq!(profile.username, "Notch");
        assert_eq!(
            profile.uuid,
            Uuid::parse_str("069a79f4-44e9-4726-a5be-fca90e38aaf5").unwrap()
        );
        assert_eq!(profile.skin, None);
    }

    #[test]
    fn parses_plain_uuid() {
        let body = r#"{"id":"069a79f444e94726a5befca90e38aaf5","name":"Notch","skins":[]}"#;
        let profile = parse_profile(body).unwrap();
        assert_eq!(
            profile.uuid,
            Uuid::parse_str("069a79f4-44e9-4726-a5be-fca90e38aaf5").unwrap()
        );
    }

    #[test]
    fn picks_the_active_skin() {
        let body = r#"{
            "id":"069a79f4-44e9-4726-a5be-fca90e38aaf5",
            "name":"Notch",
            "skins":[
                {"id":"1","state":"INACTIVE","url":"https://textures.example/old.png","variant":"CLASSIC"},
                {"id":"2","state":"ACTIVE","url":"https://textures.example/new.png","variant":"SLIM"}
            ]
        }"#;
        let profile = parse_profile(body).unwrap();
        assert_eq!(
            profile.skin.as_deref(),
            Some("https://textures.example/new.png")
        );
    }

    #[test]
    fn falls_back_to_the_first_usable_skin() {
        let body = r#"{
            "id":"069a79f4-44e9-4726-a5be-fca90e38aaf5",
            "name":"Notch",
            "skins":[
                {"id":"1","state":"INACTIVE","url":"","variant":"CLASSIC"},
                {"id":"2","state":"INACTIVE","url":"https://textures.example/only.png","variant":"SLIM"}
            ]
        }"#;
        let profile = parse_profile(body).unwrap();
        assert_eq!(
            profile.skin.as_deref(),
            Some("https://textures.example/only.png")
        );
    }

    #[test]
    fn bad_uuid_is_invalid_profile() {
        let err = parse_profile(r#"{"id":"nope","name":"Notch"}"#).unwrap_err();
        assert!(matches!(err, AuthError::InvalidProfile(_)), "{err}");
    }

    #[test]
    fn bad_name_is_invalid_profile() {
        let body = r#"{"id":"069a79f4-44e9-4726-a5be-fca90e38aaf5","name":"not a name"}"#;
        let err = parse_profile(body).unwrap_err();
        assert!(matches!(err, AuthError::InvalidProfile(_)), "{err}");
    }
}
