//! GitLab repository integration.
//!
//! Reads releases and project metadata through the GitLab API and publishes pack
//! releases, using tokens from the credential store.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
