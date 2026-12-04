//! The storage trait every backend implements.

use async_trait::async_trait;

use crate::error::CredentialError;
use crate::id::CredentialId;
use crate::secret::Secret;

/// Where secrets are persisted.
///
/// Implementations are shared behind an `Arc`, so the trait is object-safe and its futures
/// are `Send`. `KeyringStore` is the production backend; `MemoryStore` is for tests and
/// headless runs and must be chosen explicitly.
///
/// Implementations must not log, format or serialise secret values.
#[async_trait]
pub trait CredentialStore: Send + Sync {
    /// Stores `secret` under `id`, replacing any previous value.
    async fn set(&self, id: &CredentialId, secret: Secret) -> Result<(), CredentialError>;

    /// Reads the value stored under `id`.
    ///
    /// `Ok(None)` means "nothing stored"; a missing credential is not an error.
    async fn get(&self, id: &CredentialId) -> Result<Option<Secret>, CredentialError>;

    /// Removes the value stored under `id`.
    ///
    /// Deleting a credential that does not exist is not an error.
    async fn delete(&self, id: &CredentialId) -> Result<(), CredentialError>;

    /// Lists the ids this backend knows about that start with `prefix`.
    ///
    /// The OS keyring cannot enumerate credentials, so `KeyringStore` rejects this
    /// operation with [`CredentialError::Unsupported`]. Use
    /// [`crate::CredentialManager::list`] instead, which reads the non-secret index.
    async fn list(&self, prefix: &str) -> Result<Vec<CredentialId>, CredentialError>;

    /// Proves the backend is reachable without reading or writing a stored secret.
    async fn health_check(&self) -> Result<(), CredentialError>;

    /// A short, non-sensitive backend name for diagnostics and UI.
    fn backend_name(&self) -> &'static str;
}
