//! CurseForge provider.
//!
//! Resolves CurseForge projects and files through the official API. The API key is
//! user-provided at runtime and read from the credential store, never compiled in
//! or logged. Download distribution rules are enforced before a URL is returned.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
