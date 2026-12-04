//! Offline profiles and Java-compatible UUIDs.
//!
//! The UUID algorithm has to match what the vanilla server does for `online-mode=false`,
//! otherwise every offline player gets a fresh inventory on every connect. Java computes
//! `UUID.nameUUIDFromBytes("OfflinePlayer:" + name)`: MD5 over the UTF-8 bytes, then the
//! version and variant bits are patched in. The `uuid` crate's name-based constructors
//! would produce the same hash with a different prefix/namespace setup, so we do the MD5
//! by hand.

use auth_core::{Account, AccountProvider, AuthError, MinecraftProfile, validate_username};
use md5::{Digest, Md5};
use uuid::Uuid;

/// Builds the Java `nameUUIDFromBytes` UUID for an offline player name.
///
/// The name is used verbatim (callers validate/sanitize first) so the result stays stable
/// and matches vanilla.
pub(crate) fn offline_uuid(username: &str) -> Uuid {
    // Это не «взлом лицензии», это ровно то, что делает ванильный сервер в offline-mode.
    // Совесть, как и лицензия, остаётся за кадром — uuid просто стабильный.
    let digest = Md5::digest(format!("OfflinePlayer:{username}").as_bytes());
    let mut bytes: [u8; 16] = digest.into();

    // version 3 (name-based, MD5) и variant RFC 4122 — как в java.util.UUID
    bytes[6] = (bytes[6] & 0x0f) | 0x30;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;

    Uuid::from_bytes(bytes)
}

/// Validates a name and builds a fresh offline account for it.
pub(crate) fn create_account(username: &str) -> Result<Account, AuthError> {
    let profile = build_profile(username)?;
    Ok(Account::new(AccountProvider::Offline, profile))
}

/// Renames an existing offline account: same local id and creation time, new profile.
pub(crate) fn rename_account(account: &Account, new_username: &str) -> Result<Account, AuthError> {
    let profile = build_profile(new_username)?;
    Ok(Account {
        id: account.id,
        provider: AccountProvider::Offline,
        profile,
        created_at: account.created_at,
        last_used_at: account.last_used_at,
    })
}

fn build_profile(username: &str) -> Result<MinecraftProfile, AuthError> {
    // только trim: резать ник молча нельзя — юзер ввёл одно имя, а получил бы другое
    let name = username.trim();
    validate_username(name).map_err(|error| AuthError::InvalidProfile(error.to_string()))?;

    Ok(MinecraftProfile {
        uuid: offline_uuid(name),
        username: name.to_owned(),
        skin: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uuid_of(username: &str) -> String {
        offline_uuid(username).to_string()
    }

    #[test]
    fn matches_java_reference_uuids() {
        // посчитано один раз по алгоритму java.util.UUID.nameUUIDFromBytes
        assert_eq!(uuid_of("Steve"), "5627dd98-e6be-3c21-b8a8-e92344183641");
        assert_eq!(uuid_of("Alex"), "36532b5e-c442-3dbb-a24c-c7e55d0f979a");
        assert_eq!(uuid_of("Notch"), "b50ad385-829d-3141-a216-7e7d7539ba7f");
    }

    #[test]
    fn uuid_is_deterministic() {
        assert_eq!(offline_uuid("Steve"), offline_uuid("Steve"));
        assert_eq!(uuid_of("Player_1"), uuid_of("Player_1"));
    }

    #[test]
    fn uuid_is_case_sensitive() {
        assert_ne!(offline_uuid("Steve"), offline_uuid("steve"));
        assert_ne!(offline_uuid("Alex"), offline_uuid("alex"));
    }

    #[test]
    fn uuid_has_version_3_and_rfc_variant() {
        let bytes = offline_uuid("Steve").into_bytes();
        assert_eq!(bytes[6] >> 4, 3);
        assert_eq!(bytes[8] & 0xc0, 0x80);
    }

    #[test]
    fn different_names_give_different_uuids() {
        let mut seen = std::collections::HashSet::new();
        for name in ["Steve", "Alex", "Notch", "Player_1", "player_1"] {
            assert!(seen.insert(offline_uuid(name)));
        }
    }

    #[test]
    fn account_gets_the_same_uuid_as_uuid_for() {
        let account = create_account("Steve").unwrap();
        assert_eq!(account.profile.uuid, offline_uuid("Steve"));
        assert_eq!(account.profile.username, "Steve");
        assert!(account.profile.skin.is_none());
        assert!(account.is_offline());
    }

    #[test]
    fn create_account_accepts_boundary_names() {
        assert!(create_account("abc").is_ok());
        assert!(create_account("abcdefghijklmnop").is_ok());
        assert!(create_account("  Steve  ").is_ok());
    }

    #[test]
    fn create_account_trims_surrounding_whitespace() {
        let account = create_account("  Steve  ").unwrap();
        assert_eq!(account.profile.username, "Steve");
        assert_eq!(account.profile.uuid, offline_uuid("Steve"));
    }

    #[test]
    fn create_account_rejects_long_names_instead_of_truncating() {
        // 17 символов — это ошибка, а не молчаливая обрезка до 16
        assert!(matches!(
            create_account("abcdefghijklmnopq"),
            Err(AuthError::InvalidProfile(_))
        ));
    }

    #[test]
    fn create_account_rejects_bad_names() {
        for name in ["ab", "", "bad name", "Кирилл", "steve🚀"] {
            assert!(
                matches!(create_account(name), Err(AuthError::InvalidProfile(_))),
                "{name:?} should be rejected"
            );
        }
    }

    #[test]
    fn rename_keeps_id_and_created_at() {
        let original = create_account("Steve").unwrap();
        let renamed = rename_account(&original, "Alex").unwrap();

        assert_eq!(renamed.id, original.id);
        assert_eq!(renamed.created_at, original.created_at);
        assert_eq!(renamed.profile.username, "Alex");
        assert_eq!(renamed.profile.uuid, offline_uuid("Alex"));
    }

    #[test]
    fn rename_rejects_bad_names() {
        let original = create_account("Steve").unwrap();
        assert!(matches!(
            rename_account(&original, "x"),
            Err(AuthError::InvalidProfile(_))
        ));
        assert!(matches!(
            rename_account(&original, "abcdefghijklmnopq"),
            Err(AuthError::InvalidProfile(_))
        ));
    }
}
