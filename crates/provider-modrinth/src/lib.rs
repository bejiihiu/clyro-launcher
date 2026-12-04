//! Modrinth provider.
//!
//! Resolves projects, versions and download URLs through the Modrinth API,
//! respects its rate limits and maps project metadata into the format-neutral
//! provider contracts.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
