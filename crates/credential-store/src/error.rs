//! Typed failures for credential storage.
//!
//! Error messages never carry a secret, and they never carry a backend error value: the
//! keyring error variants can contain raw credential blobs (for example `BadEncoding`),
//! so those are dropped at the mapping boundary instead of being stored as `source`.

use thiserror::Error;

/// Everything that can go wrong while storing, reading or indexing a credential.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum CredentialError {
    /// The OS credential store exists but cannot be opened right now (keychain locked,
    /// Secret Service not running, ...). Retrying after the user unlocks it may work.
    #[error("the credential store is locked")]
    Locked,

    /// Access to the OS credential store or the metadata index was denied.
    #[error("access to the credential store was denied")]
    Denied,

    /// There is no usable credential backend at all.
    #[error("no credential store is available")]
    Unavailable,

    /// Nothing is stored under this id.
    ///
    /// The id is not a secret, so it is safe to put in the message.
    #[error("credential `{id}` was not found")]
    NotFound {
        /// The id that was looked up.
        id: String,
    },

    /// A credential id failed validation.
    #[error("invalid credential id: {reason}")]
    InvalidId {
        /// Why the id was rejected. Never contains the rejected value.
        reason: &'static str,
    },

    /// A keyring service name failed validation.
    #[error("invalid credential service name: {reason}")]
    InvalidService {
        /// Why the service name was rejected.
        reason: &'static str,
    },

    /// The backend cannot perform this operation. The OS keyring, for example, has no
    /// way to enumerate entries, so [`crate::KeyringStore`] rejects `list`.
    #[error("operation `{operation}` is not supported by this credential backend")]
    Unsupported {
        /// The operation that was attempted.
        operation: &'static str,
    },

    /// The backend failed and the details are not safe to surface.
    #[error("credential backend failed during `{operation}`")]
    Backend {
        /// The operation that failed.
        operation: &'static str,
    },

    /// The non-secret metadata index could not be read.
    #[error("the credential index could not be read")]
    IndexRead,

    /// The non-secret metadata index could not be written.
    #[error("the credential index could not be written")]
    IndexWrite,

    /// The metadata index exists but does not parse, or has an unknown version.
    #[error("the credential index is corrupt")]
    IndexCorrupt,

    /// The operating system did not provide a directory for the metadata index.
    #[error("could not resolve a location for the credential index")]
    IndexPath,
}
