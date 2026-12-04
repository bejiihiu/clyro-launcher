//! Modpack installation.
//!
//! Turns a resolved pack and its lockfile into launcher install work, layers the
//! pack's overrides on top and commits the result as one transactional operation.
//! Reuses the launcher downloader and content store instead of its own copies.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
