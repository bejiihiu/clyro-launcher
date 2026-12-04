//! Java runtime manager.
//!
//! Discovers installed JVMs, provisions the runtime a version needs, checks
//! compatibility and extracts native libraries for the target platform.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
