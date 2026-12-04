//! Local artifact-store provider.
//!
//! Resolves artifacts that are already present in the content-addressed store, so
//! reinstalls, imports and offline flows do not hit the network.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
