//! Built-in namespaces for launcher subsystems.
//!
//! Each preset is a flat top-level namespace. Keeping them flat matches
//! `cachegirl`'s exact-match isolation: one subsystem cannot see or release
//! another subsystem's resources, while quotas and cleanup still cover the
//! whole manager.

use std::fmt;

use crate::config::CacheQuota;

/// A launcher subsystem's dedicated cache namespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CachePreset {
    /// Partially downloaded files and resume scratch for `launcher-download`.
    DownloadScratch,
    /// Staging trees used while an installation is being assembled.
    InstallStaging,
    /// Working directories for Forge/NeoForge installer processors.
    ProcessorStaging,
    /// Staging for Java runtime downloads and extraction.
    RuntimeStaging,
    /// Small HTTP response bodies and ETag side data from provider clients.
    ProviderHttpCache,
    /// Temporary repair inputs and verification scratch for diagnostics.
    DiagnosticsRepair,
    /// Scratch space for pack format import/export.
    FormatStaging,
    /// Finished diagnostic support bundles awaiting the user.
    DiagnosticsBundles,
}

impl CachePreset {
    /// Every preset, in a stable order.
    pub const ALL: [CachePreset; 8] = [
        CachePreset::DownloadScratch,
        CachePreset::InstallStaging,
        CachePreset::ProcessorStaging,
        CachePreset::RuntimeStaging,
        CachePreset::ProviderHttpCache,
        CachePreset::DiagnosticsRepair,
        CachePreset::FormatStaging,
        CachePreset::DiagnosticsBundles,
    ];

    /// Namespace name used in `cachegirl`.
    pub const fn as_str(self) -> &'static str {
        match self {
            CachePreset::DownloadScratch => "download-scratch",
            CachePreset::InstallStaging => "install-staging",
            CachePreset::ProcessorStaging => "processor-staging",
            CachePreset::RuntimeStaging => "runtime-staging",
            CachePreset::ProviderHttpCache => "provider-http",
            CachePreset::DiagnosticsRepair => "diagnostics-repair",
            CachePreset::FormatStaging => "format-staging",
            CachePreset::DiagnosticsBundles => "diagnostics-bundles",
        }
    }

    /// Default quota for this namespace.
    ///
    /// The sum can exceed the manager total on purpose: the manager cap is the
    /// hard ceiling, these are per-subsystem fairness limits.
    pub const fn default_quota(self) -> CacheQuota {
        match self {
            CachePreset::DownloadScratch => CacheQuota::limited(2 * 1024 * 1024 * 1024, 1_024),
            CachePreset::InstallStaging => CacheQuota::limited(1024 * 1024 * 1024, 256),
            CachePreset::ProcessorStaging => CacheQuota::limited(2 * 1024 * 1024 * 1024, 512),
            CachePreset::RuntimeStaging => CacheQuota::limited(2 * 1024 * 1024 * 1024, 256),
            CachePreset::ProviderHttpCache => CacheQuota::limited(256 * 1024 * 1024, 8_192),
            CachePreset::DiagnosticsRepair => CacheQuota::limited(1024 * 1024 * 1024, 1_024),
            CachePreset::FormatStaging => CacheQuota::limited(512 * 1024 * 1024, 512),
            CachePreset::DiagnosticsBundles => CacheQuota::limited(256 * 1024 * 1024, 64),
        }
    }
}

impl fmt::Display for CachePreset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_preset_has_a_unique_valid_name() {
        let mut names: Vec<&str> = CachePreset::ALL.iter().map(|p| p.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), CachePreset::ALL.len());
        for name in names {
            assert!(
                name.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')),
                "{name}"
            );
            assert!(!name.starts_with('.') && !name.ends_with('.'));
        }
    }

    #[test]
    fn default_quotas_are_positive() {
        for preset in CachePreset::ALL {
            let quota = preset.default_quota();
            assert!(quota.max_bytes.is_some_and(|b| b > 0), "{preset}");
            assert!(quota.max_resources.is_some_and(|c| c > 0), "{preset}");
        }
    }
}
