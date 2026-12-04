//! Where secrets actually live.
//!
//! Metadata (accounts) is boring JSON on disk; credentials are a separate beast. Every
//! backend plugs in a [`SecretStore`], so the JSON file never learns what a token looks
//! like — and neither does anyone reading it without the keyring.

use std::collections::HashMap;

use async_trait::async_trait;
use auth_core::AuthError;
use tokio::sync::RwLock;

/// Key/value box for credentials.
///
/// Keys are opaque to the store; the JSON backend uses `account:{id}:credentials`.
/// Implementations should be cheap to share behind an `Arc`.
#[async_trait]
pub trait SecretStore: Send + Sync {
    /// Stores `value` under `key`, replacing whatever was there.
    async fn set(&self, key: &str, value: &str) -> Result<(), AuthError>;

    /// Reads a secret back. `Ok(None)` means "nothing stored", not an error.
    async fn get(&self, key: &str) -> Result<Option<String>, AuthError>;

    /// Drops a secret. Deleting a key that does not exist is not an error.
    async fn delete(&self, key: &str) -> Result<(), AuthError>;
}

/// In-process secret store. Good for tests and `MemoryStorage`-style setups.
#[derive(Debug, Default)]
pub struct InMemorySecretStore {
    entries: RwLock<HashMap<String, String>>,
}

impl InMemorySecretStore {
    /// Creates an empty store.
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl SecretStore for InMemorySecretStore {
    async fn set(&self, key: &str, value: &str) -> Result<(), AuthError> {
        self.entries
            .write()
            .await
            .insert(key.to_owned(), value.to_owned());
        Ok(())
    }

    async fn get(&self, key: &str) -> Result<Option<String>, AuthError> {
        Ok(self.entries.read().await.get(key).cloned())
    }

    async fn delete(&self, key: &str) -> Result<(), AuthError> {
        self.entries.write().await.remove(key);
        Ok(())
    }
}

/// Platform credential store: Windows Credential Manager, macOS Keychain, Secret Service
/// on everything else.
///
/// The service name is up to the app (usually the launcher name). Each account gets its
/// own entry under that service, so a keyring dump at least groups them nicely before
/// leaking everything anyway.
#[cfg(feature = "keyring")]
#[derive(Debug)]
pub struct KeyringSecretStore {
    service: String,
}

#[cfg(feature = "keyring")]
impl KeyringSecretStore {
    /// Creates a store bound to one service name.
    pub fn new(service: impl Into<String>) -> Self {
        Self {
            service: service.into(),
        }
    }

    fn entry(&self, key: &str) -> Result<keyring::Entry, AuthError> {
        keyring::Entry::new(&self.service, keyring_user(key)).map_err(|_| keyring_error())
    }
}

#[cfg(feature = "keyring")]
fn keyring_user(key: &str) -> &str {
    // our keys end with ":credentials", the keyring entry is just `account:{id}`.
    key.strip_suffix(":credentials").unwrap_or(key)
}

#[cfg(feature = "keyring")]
fn keyring_error() -> AuthError {
    // deliberately vague: keyring errors can carry platform details we do not want in logs
    AuthError::Storage("keyring access failed".to_owned())
}

#[cfg(feature = "keyring")]
#[async_trait]
impl SecretStore for KeyringSecretStore {
    async fn set(&self, key: &str, value: &str) -> Result<(), AuthError> {
        // keyring has no async api; these calls are quick os round-trips
        self.entry(key)?
            .set_password(value)
            .map_err(|_| keyring_error())
    }

    async fn get(&self, key: &str) -> Result<Option<String>, AuthError> {
        match self.entry(key)?.get_password() {
            Ok(secret) => Ok(Some(secret)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(_) => Err(keyring_error()),
        }
    }

    async fn delete(&self, key: &str) -> Result<(), AuthError> {
        match self.entry(key)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(_) => Err(keyring_error()),
        }
    }
}
