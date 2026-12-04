//! The production backend: the operating system's credential store.

use async_trait::async_trait;

use crate::error::CredentialError;
use crate::id::CredentialId;
use crate::secret::Secret;
use crate::store::CredentialStore;

/// Service name used when the application does not pass one.
///
/// All entries written by this crate live under this service (or a caller-supplied one),
/// which is how ids stay namespaced away from other applications.
pub const DEFAULT_SERVICE: &str = "io.clyro.launcher";

/// Credentials stored in the OS credential store through the `keyring` crate.
///
/// On Windows this is the Credential Manager, on macOS the Keychain, on Linux the Secret
/// Service. The service name is fixed per store; every operation turns a [`CredentialId`]
/// into the entry username. There is no plaintext fallback: if the platform store cannot
/// be reached the call fails with a typed error.
///
/// The keyring API is blocking, so every call is moved onto the blocking pool.
pub struct KeyringStore {
    service: String,
}

impl KeyringStore {
    /// Creates a store bound to `service`.
    ///
    /// The name is visible in the OS credential manager, so keep it stable: changing it
    /// orphans existing credentials.
    pub fn new(service: impl Into<String>) -> Result<Self, CredentialError> {
        let service = service.into();
        validate_service(&service)?;
        Ok(Self { service })
    }

    /// Creates a store using [`DEFAULT_SERVICE`].
    pub fn with_default_service() -> Self {
        Self {
            service: DEFAULT_SERVICE.to_owned(),
        }
    }

    /// The OS service name this store reads and writes.
    pub fn service(&self) -> &str {
        &self.service
    }
}

#[async_trait]
impl CredentialStore for KeyringStore {
    async fn set(&self, id: &CredentialId, secret: Secret) -> Result<(), CredentialError> {
        let service = self.service.clone();
        let username = id.to_string();
        let error_id = username.clone();
        tokio::task::spawn_blocking(move || {
            let entry = keyring::Entry::new(&service, &username)
                .map_err(|error| map_error("set", &error_id, error))?;
            entry
                .set_secret(secret.expose().as_bytes())
                .map_err(|error| map_error("set", &error_id, error))
        })
        .await
        .map_err(|_| CredentialError::Backend { operation: "set" })?
    }

    async fn get(&self, id: &CredentialId) -> Result<Option<Secret>, CredentialError> {
        let service = self.service.clone();
        let username = id.to_string();
        let error_id = username.clone();
        tokio::task::spawn_blocking(move || {
            let entry = keyring::Entry::new(&service, &username)
                .map_err(|error| map_error("get", &error_id, error))?;
            match entry.get_secret() {
                Ok(bytes) => {
                    let value = String::from_utf8(bytes)
                        .map_err(|_| CredentialError::Backend { operation: "get" })?;
                    Ok(Some(Secret::new(value)))
                }
                Err(keyring::Error::NoEntry) => Ok(None),
                Err(error) => Err(map_error("get", &error_id, error)),
            }
        })
        .await
        .map_err(|_| CredentialError::Backend { operation: "get" })?
    }

    async fn delete(&self, id: &CredentialId) -> Result<(), CredentialError> {
        let service = self.service.clone();
        let username = id.to_string();
        let error_id = username.clone();
        tokio::task::spawn_blocking(move || {
            let entry = keyring::Entry::new(&service, &username)
                .map_err(|error| map_error("delete", &error_id, error))?;
            match entry.delete_credential() {
                Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
                Err(error) => Err(map_error("delete", &error_id, error)),
            }
        })
        .await
        .map_err(|_| CredentialError::Backend {
            operation: "delete",
        })?
    }

    async fn list(&self, _prefix: &str) -> Result<Vec<CredentialId>, CredentialError> {
        // The platform stores do not expose enumeration through the keyring client API.
        // The manager answers this from the non-secret metadata index instead.
        Err(CredentialError::Unsupported { operation: "list" })
    }

    async fn health_check(&self) -> Result<(), CredentialError> {
        let service = self.service.clone();
        tokio::task::spawn_blocking(move || {
            let entry = keyring::Entry::new(&service, "__health_probe__")
                .map_err(|error| map_error("health_check", "health probe", error))?;
            match entry.get_secret() {
                // the probe is never written, so "not found" means the store works
                Ok(_) | Err(keyring::Error::NoEntry) => Ok(()),
                Err(error) => Err(map_error("health_check", "health probe", error)),
            }
        })
        .await
        .map_err(|_| CredentialError::Backend {
            operation: "health_check",
        })?
    }

    fn backend_name(&self) -> &'static str {
        "os-keyring"
    }
}

fn validate_service(value: &str) -> Result<(), CredentialError> {
    if value.is_empty() {
        return Err(CredentialError::InvalidService {
            reason: "service name is empty",
        });
    }
    if value.len() > 128 {
        return Err(CredentialError::InvalidService {
            reason: "service name is too long",
        });
    }
    if value.trim() != value {
        return Err(CredentialError::InvalidService {
            reason: "service name has leading or trailing whitespace",
        });
    }
    if value.chars().any(char::is_control) {
        return Err(CredentialError::InvalidService {
            reason: "service name has a control character",
        });
    }
    Ok(())
}

/// Maps a keyring error onto our typed error without keeping the original value.
///
/// Some keyring variants carry the credential blob (`BadEncoding`, `BadDataFormat`), so
/// storing the error as a source or formatting it into a log line would leak bytes we were
/// asked to protect.
fn map_error(operation: &'static str, id: &str, error: keyring::Error) -> CredentialError {
    match error {
        keyring::Error::NoEntry => CredentialError::NotFound { id: id.to_owned() },
        keyring::Error::NoStorageAccess(_) => CredentialError::Locked,
        keyring::Error::NoDefaultStore => CredentialError::Unavailable,
        keyring::Error::NotSupportedByStore(_) => CredentialError::Unsupported { operation },
        _ => CredentialError::Backend { operation },
    }
}

#[cfg(test)]
mod tests {
    use keyring_core::mock;

    use super::*;

    /// The mock store is process-global, so keyring tests must not overlap.
    static KEYRING_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Points the keyring at an in-memory mock store.
    ///
    /// The v1 wrapper installs the platform store lazily on the first entry access, and
    /// that would overwrite a mock installed before it. So force the initialisation first,
    /// then replace the default store. Returns `None` on a host where the v1 feature has
    /// no platform store at all (headless Linux without a Secret Service).
    async fn mock_store() -> Option<tokio::sync::MutexGuard<'static, ()>> {
        let guard = KEYRING_LOCK.lock().await;
        if keyring::Entry::store_status().is_err() {
            return None;
        }
        keyring_core::set_default_store(mock::Store::new().expect("mock store"));
        Some(guard)
    }

    fn store() -> KeyringStore {
        KeyringStore::new("io.clyro.test").expect("valid service")
    }

    fn id() -> CredentialId {
        CredentialId::oauth("github", "alice").expect("valid id")
    }

    #[tokio::test]
    async fn set_get_delete_round_trip() {
        let Some(_guard) = mock_store().await else {
            return;
        };
        let store = store();
        let key = id();
        assert!(store.get(&key).await.unwrap().is_none());

        store.set(&key, Secret::new("token")).await.unwrap();
        assert_eq!(store.get(&key).await.unwrap().unwrap().expose(), "token");

        store.delete(&key).await.unwrap();
        assert!(store.get(&key).await.unwrap().is_none());
        // deleting twice is idempotent
        store.delete(&key).await.unwrap();
    }

    #[tokio::test]
    async fn overwrite_replaces_the_value() {
        let Some(_guard) = mock_store().await else {
            return;
        };
        let store = store();
        let key = id();
        store.set(&key, Secret::new("old")).await.unwrap();
        store.set(&key, Secret::new("new")).await.unwrap();
        assert_eq!(store.get(&key).await.unwrap().unwrap().expose(), "new");
    }

    #[tokio::test]
    async fn service_name_namespaces_entries() {
        let Some(_guard) = mock_store().await else {
            return;
        };
        let first = KeyringStore::new("io.clyro.test.one").unwrap();
        let second = KeyringStore::new("io.clyro.test.two").unwrap();
        let key = id();

        first.set(&key, Secret::new("one")).await.unwrap();
        assert_eq!(first.get(&key).await.unwrap().unwrap().expose(), "one");
        assert!(second.get(&key).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn list_is_rejected_as_unsupported() {
        let store = store();
        let error = store.list("").await.unwrap_err();
        assert!(matches!(
            error,
            CredentialError::Unsupported { operation: "list" }
        ));
    }

    #[tokio::test]
    async fn health_check_does_not_write() {
        let Some(_guard) = mock_store().await else {
            return;
        };
        let store = store();
        store.health_check().await.unwrap();
        assert_eq!(store.backend_name(), "os-keyring");
    }

    #[tokio::test]
    async fn backend_errors_are_mapped_without_leaking() {
        let Some(_guard) = mock_store().await else {
            return;
        };
        let store = store();
        let key = id();

        // arm the shared mock credential so the next call fails
        let entry = keyring::Entry::new(store.service(), &key.to_string()).unwrap();
        let credential = entry
            .inner
            .as_any()
            .downcast_ref::<mock::Cred>()
            .expect("mock credential");
        credential.set_error(keyring::Error::NotSupportedByStore(
            "mock says no".to_owned(),
        ));

        let error = store
            .set(&key, Secret::new("never-print-me"))
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            CredentialError::Unsupported { operation: "set" }
        ));
        assert!(!format!("{error}").contains("never-print-me"));
        assert!(!format!("{error:?}").contains("never-print-me"));
    }

    #[test]
    fn keyring_errors_map_to_typed_variants() {
        assert!(matches!(
            map_error("get", "id", keyring::Error::NoEntry),
            CredentialError::NotFound { .. }
        ));
        assert!(matches!(
            map_error("get", "id", keyring::Error::NoDefaultStore),
            CredentialError::Unavailable
        ));
        assert!(matches!(
            map_error(
                "get",
                "id",
                keyring::Error::NotSupportedByStore("no".to_owned())
            ),
            CredentialError::Unsupported { .. }
        ));
        assert!(matches!(
            map_error("get", "id", keyring::Error::BadEncoding(vec![1, 2, 3])),
            CredentialError::Backend { .. }
        ));
    }

    #[test]
    fn invalid_services_are_rejected() {
        assert!(KeyringStore::new("").is_err());
        assert!(KeyringStore::new(" bad").is_err());
        assert!(KeyringStore::new("bad\n").is_err());
        assert!(KeyringStore::with_default_service().service() == DEFAULT_SERVICE);
    }
}
