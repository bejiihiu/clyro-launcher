//! Runtime lifecycle events and the progress sink installers report through.
//!
//! Events carry ids, versions and byte counters only. Paths are already known
//! to the caller that started the operation, so they never belong in a broadcast
//! channel, and URLs are never included at all.

/// Stage of an install or update.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InstallPhase {
    /// Fetching and validating the remote manifest.
    Manifest,
    /// Moving files into the staging directory.
    Downloading,
    /// Re-checking size and digest after the transfer.
    Verifying,
    /// Extracting a JDK archive (Adoptium only).
    Extracting,
    /// Writing the manifest and registering the runtime.
    Registering,
}

impl InstallPhase {
    /// Stable label for logs and UI.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Manifest => "manifest",
            Self::Downloading => "downloading",
            Self::Verifying => "verifying",
            Self::Extracting => "extracting",
            Self::Registering => "registering",
        }
    }
}

/// One progress snapshot for an install operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstallProgress {
    /// Current stage.
    pub phase: InstallPhase,
    /// Files completed in this stage.
    pub files_done: usize,
    /// Files expected in this stage.
    pub files_total: usize,
    /// Bytes completed in this stage.
    pub bytes_done: u64,
    /// Bytes expected in this stage.
    pub bytes_total: u64,
}

impl InstallProgress {
    /// Start a stage with known totals.
    pub const fn new(phase: InstallPhase, files_total: usize, bytes_total: u64) -> Self {
        Self {
            phase,
            files_done: 0,
            files_total,
            bytes_done: 0,
            bytes_total,
        }
    }

    /// Completion in `0.0..=1.0`, or `0.0` when the total is unknown.
    pub fn fraction(&self) -> f64 {
        if self.bytes_total > 0 {
            (self.bytes_done as f64 / self.bytes_total as f64).clamp(0.0, 1.0)
        } else if self.files_total > 0 {
            (self.files_done as f64 / self.files_total as f64).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }
}

/// Callback an installer uses to publish progress without owning a channel.
pub type ProgressSink<'a> = &'a (dyn Fn(InstallProgress) + Send + Sync);

/// Public event stream exposed by [`crate::RuntimeManager`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeEvent {
    /// Discovery began.
    DiscoveryStarted,
    /// Discovery finished; warnings are non-fatal homes that looked broken.
    DiscoveryFinished {
        /// Runtimes found and registered.
        found: usize,
        /// Candidates that could not be read.
        warnings: usize,
    },
    /// Progress inside an install or update.
    InstallProgress(InstallProgress),
    /// A runtime was installed and registered.
    Installed {
        /// Runtime id.
        id: String,
        /// Full version string.
        version: String,
        /// Java major.
        major: u32,
    },
    /// A runtime was verified.
    Verified {
        /// Runtime id.
        id: String,
        /// Whether it is still usable.
        healthy: bool,
    },
    /// A runtime was removed.
    Removed {
        /// Runtime id.
        id: String,
    },
    /// An operation failed after emitting progress.
    Failed {
        /// Clean message with no secrets.
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_prefers_bytes_then_files() {
        let bytes = InstallProgress {
            bytes_done: 50,
            bytes_total: 200,
            files_done: 1,
            files_total: 2,
            ..InstallProgress::new(InstallPhase::Downloading, 2, 200)
        };
        assert!((bytes.fraction() - 0.25).abs() < f64::EPSILON);

        let files = InstallProgress {
            bytes_total: 0,
            files_done: 1,
            files_total: 4,
            ..InstallProgress::new(InstallPhase::Verifying, 4, 0)
        };
        assert!((files.fraction() - 0.25).abs() < f64::EPSILON);
        assert_eq!(
            InstallProgress::new(InstallPhase::Manifest, 0, 0).fraction(),
            0.0
        );
    }
}
