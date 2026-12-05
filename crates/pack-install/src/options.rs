//! Install options and the explicit confirmations they require.
//!
//! The defaults are deliberately conservative: install for the client, skip
//! optional content, never touch user-owned files and never run installer
//! processors. Anything that can destroy local data or execute third-party code
//! has to be requested twice - once in the options and once in the
//! [`PackInstallConfirmations`] block.

use std::collections::BTreeSet;
use std::path::PathBuf;

use launcher_install::ProcessorConsent;
use pack_core::Environment;
use serde::{Deserialize, Serialize};

use crate::error::PackInstallError;

/// Explicit agreements a destructive plan needs before it can run.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PackInstallConfirmations {
    /// Proceed even when the plan reports content that will not be installed.
    pub accept_loss: bool,
    /// Allow the pack to replace `user_data` and `preserve` files.
    pub overwrite_user_data: bool,
    /// Individual protected paths the user agreed to replace. This is additive
    /// to [`Self::overwrite_user_data`] and lets a UI confirm one file.
    pub overwrite_paths: BTreeSet<String>,
}

impl PackInstallConfirmations {
    /// True when `path` may be replaced despite its protected policy.
    pub fn allows_overwrite(&self, path: &str) -> bool {
        self.overwrite_user_data || self.overwrite_paths.contains(path)
    }
}

/// Knobs that shape planning and execution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PackInstallOptions {
    /// Which environment is installed.
    pub side: Environment,
    /// Install artifacts marked optional (or carrying an optional side matrix).
    pub include_optional: bool,
    /// Treat a lossy plan (for example a protected override that would be
    /// skipped) as an error unless [`PackInstallConfirmations::accept_loss`] is set.
    pub fail_on_loss: bool,
    /// Consent and bounds for Forge/NeoForge installer processors.
    pub processor_consent: ProcessorConsent,
    /// Absolute Java executable used to run installer processors.
    ///
    /// The runtime manager picks it; the installer never guesses a JVM. A pack
    /// without processor steps does not need it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processor_java: Option<PathBuf>,
    /// Maximum artifact transfers in flight.
    pub concurrency: usize,
    /// Re-hash existing target files before trusting them.
    pub verify: bool,
    /// Explicit user agreements for destructive or lossy work.
    pub confirmations: PackInstallConfirmations,
}

impl Default for PackInstallOptions {
    fn default() -> Self {
        Self {
            side: Environment::Client,
            include_optional: false,
            fail_on_loss: false,
            processor_consent: ProcessorConsent::default(),
            processor_java: None,
            concurrency: 4,
            verify: true,
            confirmations: PackInstallConfirmations::default(),
        }
    }
}

impl PackInstallOptions {
    /// Client install with defaults.
    pub fn client() -> Self {
        Self::default()
    }

    /// Server install with defaults.
    pub fn server() -> Self {
        Self {
            side: Environment::Server,
            ..Self::default()
        }
    }

    /// Select the environment.
    #[must_use]
    pub const fn with_side(mut self, side: Environment) -> Self {
        self.side = side;
        self
    }

    /// Include optional content.
    #[must_use]
    pub const fn with_optional(mut self, include: bool) -> Self {
        self.include_optional = include;
        self
    }

    /// Change the transfer concurrency.
    #[must_use]
    pub const fn with_concurrency(mut self, concurrency: usize) -> Self {
        self.concurrency = concurrency;
        self
    }

    /// Turn existing-file verification on or off.
    #[must_use]
    pub const fn with_verify(mut self, verify: bool) -> Self {
        self.verify = verify;
        self
    }

    /// Replace the processor consent block.
    #[must_use]
    pub fn with_processors(mut self, consent: ProcessorConsent) -> Self {
        self.processor_consent = consent;
        self
    }

    /// Set the absolute Java executable used by installer processors.
    #[must_use]
    pub fn with_processor_java(mut self, java: impl Into<PathBuf>) -> Self {
        self.processor_java = Some(java.into());
        self
    }

    /// Replace the confirmation block.
    #[must_use]
    pub fn with_confirmations(mut self, confirmations: PackInstallConfirmations) -> Self {
        self.confirmations = confirmations;
        self
    }

    /// Reject values the engine cannot execute.
    pub fn validate(&self) -> Result<(), PackInstallError> {
        if self.concurrency == 0 || self.concurrency > 64 {
            return Err(PackInstallError::Options(
                "concurrency must be between 1 and 64".to_owned(),
            ));
        }
        if self.processor_consent.max_runtime_secs == 0 {
            return Err(PackInstallError::Options(
                "processor max runtime must be greater than zero".to_owned(),
            ));
        }
        if let Some(limit) = self.processor_consent.max_memory_bytes
            && limit < 16 * 1024 * 1024
        {
            return Err(PackInstallError::Options(
                "processor memory limit must be at least 16 MiB".to_owned(),
            ));
        }
        if let Some(java) = &self.processor_java {
            if java.as_os_str().is_empty() {
                return Err(PackInstallError::Options(
                    "processor Java path is empty".to_owned(),
                ));
            }
            if !java.is_absolute() {
                return Err(PackInstallError::Options(
                    "processor Java path must be absolute".to_owned(),
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_conservative() {
        let options = PackInstallOptions::default();
        assert_eq!(options.side, Environment::Client);
        assert!(!options.include_optional);
        assert!(!options.processor_consent.enabled);
        assert!(!options.confirmations.overwrite_user_data);
        options.validate().expect("defaults are valid");
    }

    #[test]
    fn concurrency_is_bounded() {
        let mut options = PackInstallOptions {
            concurrency: 0,
            ..PackInstallOptions::default()
        };
        assert!(options.validate().is_err());
        options.concurrency = 65;
        assert!(options.validate().is_err());
        options.concurrency = 8;
        assert!(options.validate().is_ok());
    }

    #[test]
    fn per_path_confirmation_only_allows_that_path() {
        let confirmations = PackInstallConfirmations {
            overwrite_paths: BTreeSet::from(["config/a.json".to_owned()]),
            ..PackInstallConfirmations::default()
        };
        assert!(confirmations.allows_overwrite("config/a.json"));
        assert!(!confirmations.allows_overwrite("options.txt"));
    }

    #[test]
    fn options_roundtrip_through_json() {
        let options = PackInstallOptions::server().with_optional(true);
        let text = serde_json::to_string(&options).expect("serialize");
        let back: PackInstallOptions = serde_json::from_str(&text).expect("deserialize");
        assert_eq!(options, back);
    }
}
