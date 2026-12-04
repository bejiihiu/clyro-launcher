//! Public launcher facade.
//!
//! The only crate the desktop UI is allowed to call. Wraps the instance, storage,
//! download, install, launch, backup, diagnostics and modpack layers behind stable
//! types and a typed event stream; long work runs on tokio and reports progress as
//! events, not as callbacks into the UI.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
