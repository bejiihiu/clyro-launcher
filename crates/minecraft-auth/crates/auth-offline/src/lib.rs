#![forbid(unsafe_code)]
//! Offline provider for `minecraft-auth`.
//!
//! No Microsoft login, no tokens, no network: just a username and a UUID that the vanilla
//! server would compute for the same name. Useful for LAN worlds, mod development and
//! tests, and honest about what it is — an offline session never claims to be licensed.
//!
//! ```
//! use auth_offline::OfflineProvider;
//!
//! let provider = OfflineProvider::new();
//! let account = provider.create_profile("Steve").unwrap();
//! assert!(account.is_offline());
//! assert_eq!(account.profile.username, "Steve");
//! ```

mod profile;
mod provider;

pub use provider::OfflineProvider;
