//! Git-backed provider.
//!
//! Serves pack files and releases from Git repositories through the repository
//! layer, with commit-addressed provenance for every artifact.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
