//! Git repository layer.
//!
//! Clones, fetches, inspects and publishes Git repositories in pure Rust through
//! gix. Credentials come from the credential store; no system git binary is
//! required for core flows.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
