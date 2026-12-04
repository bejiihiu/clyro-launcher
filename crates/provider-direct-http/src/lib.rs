//! Direct HTTP provider.
//!
//! Fetches artifacts from plain URLs with bounded redirects, size limits, hash
//! verification and optional credentials from the credential store.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
