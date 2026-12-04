//! Installation engine.
//!
//! Turns a resolved installation into a plan, downloads and verifies artifacts,
//! extracts natives, runs loader processors under an explicit policy and commits
//! the result transactionally. Loader-specific behaviour lives in adapters.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
