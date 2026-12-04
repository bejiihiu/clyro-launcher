#![forbid(unsafe_code)]
//! Microsoft and offline authentication for Minecraft Java Edition.
//!
//! This crate is the façade: it wires an [`AccountStorage`]
//! together with one or more providers and exposes the handful of calls a launcher
//! actually needs. Protocol details live in `auth-microsoft`, the offline UUID maths in
//! `auth-offline`, and tokens in `auth-core`.
//!
//! ```
//! # async fn run() -> Result<(), minecraft_auth::AuthError> {
//! use minecraft_auth::{AuthManager, MemoryStorage};
//! use std::sync::Arc;
//!
//! let storage = Arc::new(MemoryStorage::new());
//! let auth = AuthManager::new(storage).await?;
//!
//! let account = auth.add_offline("Steve").await?;
//! let session = auth.get_session(account.id).await?;
//! assert!(session.minecraft_access_token.is_none());
//! # Ok(())
//! # }
//! ```
//!
//! ## Features
//!
//! - `microsoft` — the real login chain; needs a client id from the builder.
//! - `offline` — local profiles with Java-compatible UUIDs.
//! - `secure-storage` — platform keyring for credentials, via `auth-storage`.

mod manager;
mod tokens;

pub use manager::{AuthManager, AuthManagerBuilder};

// Re-export the type surface so a launcher only needs this one crate in its `use` list.
pub use auth_core::*;
pub use auth_storage::*;
