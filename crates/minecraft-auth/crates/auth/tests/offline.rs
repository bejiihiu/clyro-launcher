//! Integration tests for the offline path: profile creation, UUID determinism,
//! username validation and multiple independent accounts.
//!
//! Everything here runs against `MemoryStorage`, so there is no disk and no network.

use std::sync::Arc;

use minecraft_auth::{AuthError, AuthManager, LicenseStatus, MemoryStorage};

async fn manager() -> AuthManager {
    AuthManager::new(Arc::new(MemoryStorage::new()))
        .await
        .expect("memory storage never fails to build")
}

#[tokio::test]
async fn creates_an_offline_profile() {
    let auth = manager().await;
    let account = auth.add_offline("Steve").await.unwrap();

    assert!(account.is_offline());
    assert_eq!(account.profile.username, "Steve");
    assert!(account.profile.skin.is_none());
    assert!(account.created_at > 0);
    assert!(account.last_used_at.is_none());

    assert_eq!(auth.get_accounts().await.unwrap(), vec![account]);
}

#[tokio::test]
async fn uuid_matches_the_java_reference_value() {
    let auth = manager().await;
    let account = auth.add_offline("Steve").await.unwrap();

    // computed the same way as java.util.UUID.nameUUIDFromBytes("OfflinePlayer:Steve")
    assert_eq!(
        account.profile.uuid.to_string(),
        "5627dd98-e6be-3c21-b8a8-e92344183641"
    );
}

#[tokio::test]
async fn the_same_name_always_gets_the_same_uuid() {
    let auth = manager().await;

    let first = auth.add_offline("Alex").await.unwrap();
    let second = auth.add_offline("Alex").await.unwrap();

    assert_eq!(first.profile.uuid, second.profile.uuid);
    // the launcher id is new for every stored account, even for a repeated name
    assert_ne!(first.id, second.id);
}

#[tokio::test]
async fn names_are_case_sensitive() {
    let auth = manager().await;
    let upper = auth.add_offline("Steve").await.unwrap();
    let lower = auth.add_offline("steve").await.unwrap();

    assert_ne!(upper.profile.uuid, lower.profile.uuid);
}

#[tokio::test]
async fn surrounding_whitespace_is_trimmed() {
    let auth = manager().await;
    let account = auth.add_offline("  Steve  ").await.unwrap();

    assert_eq!(account.profile.username, "Steve");
    assert_eq!(
        account.profile.uuid.to_string(),
        "5627dd98-e6be-3c21-b8a8-e92344183641"
    );
}

#[tokio::test]
async fn invalid_usernames_are_rejected() {
    let auth = manager().await;

    for name in [
        "",                  // empty
        "ab",                // too short
        "abcdefghijklmnopq", // 17 chars, rejected instead of silently truncated
        "bad name",          // space
        "dash-name",         // dash
        "Кирилл",            // non-ascii
        "steve🚀",           // emoji
    ] {
        let error = auth.add_offline(name).await.unwrap_err();
        assert!(
            matches!(error, AuthError::InvalidProfile(_)),
            "{name:?} should be rejected, got {error:?}"
        );
    }

    assert!(auth.get_accounts().await.unwrap().is_empty());
}

#[tokio::test]
async fn several_profiles_stay_independent() {
    let auth = manager().await;

    let steve = auth.add_offline("Steve").await.unwrap();
    let alex = auth.add_offline("Alex").await.unwrap();
    let notch = auth.add_offline("Notch").await.unwrap();

    let accounts = auth.get_accounts().await.unwrap();
    assert_eq!(accounts.len(), 3);

    let ids: std::collections::HashSet<_> = accounts.iter().map(|account| account.id).collect();
    assert_eq!(ids.len(), 3);

    let uuids: std::collections::HashSet<_> = accounts
        .iter()
        .map(|account| account.profile.uuid)
        .collect();
    assert_eq!(uuids.len(), 3);

    // removing one does not touch the others
    auth.remove(alex.id).await.unwrap();
    let left: Vec<_> = auth
        .get_accounts()
        .await
        .unwrap()
        .into_iter()
        .map(|account| account.id)
        .collect();
    assert_eq!(left.len(), 2);
    assert!(left.contains(&steve.id));
    assert!(left.contains(&notch.id));
}

#[tokio::test]
async fn an_offline_session_is_honest_about_its_licence() {
    let auth = manager().await;
    let account = auth.add_offline("Steve").await.unwrap();

    let session = auth.get_session(account.id).await.unwrap();

    assert_eq!(session.license, LicenseStatus::Offline);
    assert!(session.minecraft_access_token.is_none());
    assert!(session.credentials.microsoft_refresh_token.is_none());
    assert_eq!(session.expires_at, i64::MAX);
    // no real clock will ever call this session expired
    assert!(!session.is_expired_at(minecraft_auth::now_unix()));
    // opening a session counts as using the account
    assert!(session.account.last_used_at.is_some());
}
