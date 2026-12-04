//! Typed errors for diffing.
//!
//! Only boundary failures are errors here: reading a file, hashing a large file
//! or being handed an instance snapshot with two entries for one path. A semantic
//! difference is data, not an error.

use std::io;
use std::path::PathBuf;

/// Something went wrong while reading or hashing file content.
#[derive(Debug, thiserror::Error)]
pub enum DiffError {
    /// A file could not be opened or read.
    #[error("failed to read `{path}`")]
    Io {
        /// Path that failed.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: io::Error,
    },
    /// A large file could not be hashed.
    #[error("failed to hash `{path}`")]
    Hash {
        /// Path that failed.
        path: PathBuf,
        /// Underlying error from the shared hashing helpers.
        #[source]
        source: launcher_utils::UtilsError,
    },
    /// The local snapshot lists the same path twice, so its state is ambiguous.
    #[error("instance snapshot contains `{path}` more than once")]
    DuplicatePath {
        /// Repeated instance-relative path.
        path: String,
    },
}
