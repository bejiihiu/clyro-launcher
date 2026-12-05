//! Diagnostics and observability for the launcher.
//!
//! Six modules that share one redaction policy:
//!
//! - [`logging`] - global `tracing` subscriber (console + rotating JSON file),
//!   operation/instance/installation spans and a redacted panic hook.
//! - [`redact`] - token, header, cookie, URL and private-path scrubbing used by
//!   logs, crash reports and the support bundle.
//! - [`metrics`] - in-process counters/gauges/histograms with a snapshot and
//!   Prometheus-style text rendering (no server).
//! - [`integrity`] - a read-only [`launcher_storage::IntegrityScanner`] run plus a
//!   repair service that fetches only missing or corrupt files through
//!   [`launcher_download::DownloadManager`], verifies them, restores references and
//!   re-scans.
//! - [`bundle`] - a bounded, deterministic, redacted diagnostic ZIP with a hashed
//!   manifest.
//! - [`events`] - optional domain-event to metrics bridge.
//!
//! # Example
//!
//! ```
//! use launcher_diagnostics::metrics::MetricsRegistry;
//!
//! let metrics = MetricsRegistry::default();
//! metrics.record_cache_lookup(true);
//! metrics.record_cache_lookup(false);
//! assert_eq!(metrics.cache_hit_ratio(), Some(0.5));
//! assert!(metrics.render_prometheus().contains("launcher_cache_hits_total 1"));
//! ```
//!
//! # Secrets
//!
//! Every public sink goes through [`redact::Redactor`] before bytes leave the
//! process. No token, authorization header, cookie or private path is ever written
//! to a log line, crash report or bundle entry.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod error;

pub mod bundle;
pub mod events;
pub mod integrity;
pub mod logging;
pub mod metrics;
pub mod redact;

pub use error::{DiagnosticsError, ErrorCategory, Recoverability, SuggestedAction};

#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::{Mutex, MutexGuard, OnceLock};

    /// Serialise tests that touch process-global state (the tracing subscriber).
    pub(crate) fn serial() -> MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        let mutex = LOCK.get_or_init(|| Mutex::new(()));
        match mutex.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}
