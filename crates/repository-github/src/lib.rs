//! GitHub repository integration.
//!
//! Reads releases and repository metadata through the GitHub API and publishes
//! pack releases. Authentication uses a token from the credential store with the
//! minimum scope the operation needs.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
