//! Direct HTTP provider.
//!
//! Fetches artifacts from plain URLs with bounded redirects, host trust checks,
//! HTTPS enforcement and size limits. Resolution reads only headers: the
//! download manager owns the actual transfer, resume and hash verification.
//!
//! ```no_run
//! use provider_direct_http::DirectHttpProvider;
//!
//! # async fn example() -> Result<(), provider_direct_http::DirectHttpError> {
//! let provider = DirectHttpProvider::with_defaults()?;
//! let metadata = provider
//!     .resolve_url("https://example.org/artifacts/mod.jar")
//!     .await?;
//! # let _ = metadata;
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod error;
pub mod metadata;
pub mod provider;

pub use error::DirectHttpError;
pub use metadata::{content_disposition_filename, content_range_size};
pub use provider::{
    DirectHttpConfig, DirectHttpProvider, DirectMetadata, ProvidedMetadata, USER_AGENT,
    register_default_direct_http, register_direct_http,
};
