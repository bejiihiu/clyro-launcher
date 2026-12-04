#![forbid(unsafe_code)]
//! Storage backends for `minecraft-auth`.
//!
//! The crate ships three pieces:
//!
//! - [`MemoryStorage`] — everything lives in RAM, handy for tests and throwaway sessions.
//! - [`JsonFileStorage`] — account metadata in a small JSON file, credentials in a
//!   [`SecretStore`] (keyring on desktop, in-memory otherwise).
//! - [`SecretStore`] — the narrow abstraction that keeps tokens out of the JSON file.
//!
//! Metadata never contains tokens: only [`auth_core::Account`] records and the active
//! account id. Credentials are serialized separately, and only inside this crate.

mod json;
mod memory;
mod secrets;
mod storage;

pub use json::JsonFileStorage;
pub use memory::MemoryStorage;
pub use secrets::{InMemorySecretStore, SecretStore};

#[cfg(feature = "keyring")]
pub use secrets::KeyringSecretStore;
