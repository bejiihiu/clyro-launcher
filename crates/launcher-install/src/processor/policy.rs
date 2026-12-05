//! Default-deny execution policy for installer processors.
//!
//! Forge and NeoForge installers describe arbitrary Java programs. The metadata
//! is external data, so the engine never spawns anything until the caller has
//! made an explicit decision. The default policy is `enabled: false`, which
//! turns every run into [`ProcessorDenied::PolicyDisabled`].
//!
//! Consent is not the only control: even with `enabled: true` the engine checks
//! the jar's manifest main class against an allowlist, keeps the working
//! directory under staging, builds a minimal environment, bounds runtime and
//! memory, and makes a best effort to block JVM networking when the caller has
//! not allowed it.
//!
//! # What `allow_network: false` actually does
//!
//! A JVM is not a sandbox. When networking is off we point the standard
//! `java.net` proxy properties at a closed loopback port, which stops ordinary
//! HTTP/HTTPS client code. A processor that opens raw sockets or uses a native
//! transport can still reach the network. Real isolation needs an OS sandbox;
//! this flag is an honest best effort, not a guarantee. It defaults to `false`
//! because most processors only touch files.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

/// Default runtime cap for one processor.
pub const DEFAULT_MAX_RUNTIME: Duration = Duration::from_secs(300);

/// Default per-stream output cap (stdout and stderr are captured separately).
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// Controls whether and how installer processors may run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessorPolicy {
    /// Explicit user consent. `false` denies every processor.
    pub enabled: bool,

    /// Main classes that may run. Checked against the jar manifest.
    pub allowed_main_classes: BTreeSet<String>,

    /// Add the main classes found in this installer's jars to the allowlist.
    ///
    /// Enabling the policy is the consent decision; derivation scopes that
    /// consent to the exact processors in this installer. Set this to `false`
    /// when the caller wants to pin the allowlist itself.
    pub derive_main_classes: bool,

    /// Hard wall-clock limit for one processor.
    pub max_runtime: Duration,

    /// JVM heap limit, translated to `-Xmx`.
    pub max_memory_bytes: Option<u64>,

    /// Whether the JVM may use the network. See the module docs for limits.
    pub allow_network: bool,

    /// Working directory. Relative paths are resolved under the staging root;
    /// absolute paths must still end up inside it.
    pub working_dir: Option<PathBuf>,

    /// Environment variable names copied from the launcher process.
    ///
    /// Everything else is omitted (`env_clear`). `TMP`, `TEMP` and `TMPDIR`
    /// are always set to a staging-owned temp directory regardless of this list.
    pub env_allowlist: Vec<String>,

    /// Maximum bytes kept from each of stdout and stderr.
    pub max_output_bytes: usize,
}

impl Default for ProcessorPolicy {
    fn default() -> Self {
        Self::disabled()
    }
}

impl ProcessorPolicy {
    /// The safe default: nothing may run.
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            allowed_main_classes: BTreeSet::new(),
            derive_main_classes: true,
            max_runtime: DEFAULT_MAX_RUNTIME,
            max_memory_bytes: None,
            allow_network: false,
            working_dir: None,
            env_allowlist: default_env_allowlist(),
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
        }
    }

    /// An enabled policy that derives its main-class allowlist from the installer.
    pub fn consent() -> Self {
        Self {
            enabled: true,
            ..Self::disabled()
        }
    }

    /// Replace the runtime limit.
    #[must_use]
    pub fn with_max_runtime(mut self, max_runtime: Duration) -> Self {
        self.max_runtime = max_runtime;
        self
    }

    /// Replace the JVM heap limit.
    #[must_use]
    pub const fn with_memory_limit(mut self, max_memory_bytes: u64) -> Self {
        self.max_memory_bytes = Some(max_memory_bytes);
        self
    }

    /// Allow or deny JVM networking.
    #[must_use]
    pub const fn with_network(mut self, allow_network: bool) -> Self {
        self.allow_network = allow_network;
        self
    }

    /// Set an explicit working directory.
    #[must_use]
    pub fn with_working_dir(mut self, working_dir: impl Into<PathBuf>) -> Self {
        self.working_dir = Some(working_dir.into());
        self
    }

    /// Replace the environment allowlist.
    #[must_use]
    pub fn with_env_allowlist(mut self, names: impl IntoIterator<Item = String>) -> Self {
        self.env_allowlist = names.into_iter().collect();
        self
    }

    /// Pin one allowed main class.
    #[must_use]
    pub fn allow_main_class(mut self, main_class: impl Into<String>) -> Self {
        self.allowed_main_classes.insert(main_class.into());
        self
    }

    /// Stop deriving the allowlist from the installer.
    #[must_use]
    pub const fn without_derivation(mut self) -> Self {
        self.derive_main_classes = false;
        self
    }

    /// Replace the output cap (applies to each stream).
    #[must_use]
    pub const fn with_max_output_bytes(mut self, max_output_bytes: usize) -> Self {
        self.max_output_bytes = max_output_bytes;
        self
    }
}

fn default_env_allowlist() -> Vec<String> {
    #[cfg(windows)]
    {
        [
            "PATH",
            "PATHEXT",
            "SystemRoot",
            "WINDIR",
            "COMSPEC",
            "USERPROFILE",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect()
    }
    #[cfg(not(windows))]
    {
        ["PATH", "HOME", "LANG", "LC_ALL"]
            .into_iter()
            .map(str::to_owned)
            .collect()
    }
}
