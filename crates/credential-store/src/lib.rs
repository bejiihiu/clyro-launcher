//! Credential storage for the launcher.
//!
//! OAuth tokens and provider API keys live in the operating system's credential store,
//! never in manifests, logs, the database or a config file. This crate wraps the platform
//! store behind a typed async API and adds the two things the raw keyring cannot do:
//!
//! - a non-secret metadata index, so the UI can list which credentials exist (the OS API
//!   has no enumeration);
//! - a high-level manager with rotation timestamps, delete-all-for-account and provider
//!   token bundles.
//!
//! # Backends
//!
//! [`KeyringStore`] is the production backend: Windows Credential Manager, macOS Keychain,
//! Linux Secret Service. [`MemoryStore`] is a real in-process backend for tests and
//! headless runs, and is only used when the caller explicitly chooses it. There is no
//! plaintext fallback: a locked or missing OS store produces
//! [`CredentialError::Locked`] or [`CredentialError::Unavailable`].
//!
//! # Secrets
//!
//! A value is wrapped in [`Secret`], which has no `Display`, no `Serialize`, no `Clone`
//! and a redacted `Debug`. It zeroises on drop. The only way to read it is
//! [`Secret::expose`]. Ids ([`CredentialId`]) are not secrets and are safe to log.
//!
//! ```no_run
//! use std::sync::Arc;
//! use credential_store::{CredentialId, CredentialManager, KeyringStore, Secret};
//!
//! # async fn example() -> Result<(), credential_store::CredentialError> {
//! let store = Arc::new(KeyringStore::with_default_service());
//! let manager = CredentialManager::with_default_index(store)?;
//! let id = CredentialId::api_key("curseforge")?;
//! manager.set(&id, Secret::new("the key")).await?;
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod error;
mod id;
mod index;
mod keyring_store;
mod manager;
mod memory;
mod secret;
mod store;
mod token;

pub use error::CredentialError;
pub use id::{CredentialId, CredentialKind};
pub use index::{CredentialIndex, CredentialMetadata, default_index_path};
pub use keyring_store::{DEFAULT_SERVICE, KeyringStore};
pub use manager::CredentialManager;
pub use memory::MemoryStore;
pub use secret::Secret;
pub use store::CredentialStore;
pub use token::TokenBundle;
