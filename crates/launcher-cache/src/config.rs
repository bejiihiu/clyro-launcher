//! Cache configuration: root, quotas, TTL and recovery thresholds.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use crate::error::{CacheError, CacheResult};
use crate::preset::CachePreset;

const GIB: u64 = 1024 * 1024 * 1024;

/// A byte/count limit. `None` means "no limit" for that dimension.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheQuota {
    /// Maximum tracked bytes, or `None` for unlimited.
    pub max_bytes: Option<u64>,
    /// Maximum live resource count, or `None` for unlimited.
    pub max_resources: Option<u64>,
}

impl CacheQuota {
    /// Explicit limits; pass `None` to leave a dimension unlimited.
    pub const fn new(max_bytes: Option<u64>, max_resources: Option<u64>) -> Self {
        Self {
            max_bytes,
            max_resources,
        }
    }

    /// No limits at all.
    pub const fn unlimited() -> Self {
        Self::new(None, None)
    }

    /// Only a byte limit.
    pub const fn bytes(max_bytes: u64) -> Self {
        Self::new(Some(max_bytes), None)
    }

    /// Only a resource-count limit.
    pub const fn resources(max_resources: u64) -> Self {
        Self::new(None, Some(max_resources))
    }

    /// Both a byte and a resource-count limit.
    pub const fn limited(max_bytes: u64, max_resources: u64) -> Self {
        Self::new(Some(max_bytes), Some(max_resources))
    }

    /// True when neither dimension is limited.
    pub const fn is_unlimited(&self) -> bool {
        self.max_bytes.is_none() && self.max_resources.is_none()
    }

    pub(crate) fn to_namespace_quota(self) -> cachegirl::NamespaceQuota {
        cachegirl::NamespaceQuota {
            max_bytes: self.max_bytes,
            max_resources: self.max_resources,
        }
    }
}

/// Everything the cache facade needs to open one manager.
///
/// The root is the only required path. Quotas are applied when a namespace is
/// first opened: an explicit entry in [`CacheConfig::namespace_quotas`] wins,
/// otherwise the preset default is used.
#[derive(Clone, Debug)]
pub struct CacheConfig {
    /// Directory that owns every file resource. Defaults to
    /// `<data root>/cache`; `cachegirl` canonicalizes it on open.
    pub root: PathBuf,
    /// Manager-wide cap across all namespaces.
    pub total_quota: CacheQuota,
    /// Per-namespace caps, keyed by namespace name.
    pub namespace_quotas: BTreeMap<String, CacheQuota>,
    /// Fallback fixed TTL for resources that do not set their own.
    pub default_ttl: Option<Duration>,
    /// Advisory sweep interval for the host scheduler.
    ///
    /// The facade never spawns a thread or timer; the owning task/scheduler
    /// should call [`crate::LauncherCache::cleanup_expired`] on this cadence.
    pub cleanup_interval: Option<Duration>,
    /// Age after which a lock-less instance directory is considered stale
    /// during startup recovery.
    pub stale_instance_after: Duration,
}

impl Default for CacheConfig {
    fn default() -> Self {
        let root = launcher_utils::default_data_root()
            .map(|data| data.join("cache"))
            .unwrap_or_else(|_| std::env::temp_dir().join("clyro-launcher-cache"));
        Self {
            root,
            total_quota: CacheQuota::limited(4 * GIB, 50_000),
            namespace_quotas: default_namespace_quotas(),
            default_ttl: Some(Duration::from_secs(24 * 60 * 60)),
            cleanup_interval: Some(Duration::from_secs(10 * 60)),
            stale_instance_after: Duration::from_secs(60 * 60),
        }
    }
}

impl CacheConfig {
    /// Default configuration rooted at `<data_root>/cache`.
    pub fn for_data_root(data_root: impl Into<PathBuf>) -> Self {
        Self {
            root: data_root.into().join("cache"),
            ..Self::default()
        }
    }

    /// Reject configurations that `cachegirl` would refuse later anyway.
    pub fn validate(&self) -> CacheResult<()> {
        if self.root.as_os_str().is_empty() {
            return Err(CacheError::config("cache root must not be empty"));
        }
        if self.total_quota.max_bytes == Some(0) {
            return Err(CacheError::config(
                "total_quota.max_bytes must be at least 1 byte",
            ));
        }
        if self.total_quota.max_resources == Some(0) {
            return Err(CacheError::config(
                "total_quota.max_resources must be at least 1",
            ));
        }
        Ok(())
    }
}

/// Default quota map for every preset namespace.
pub fn default_namespace_quotas() -> BTreeMap<String, CacheQuota> {
    CachePreset::ALL
        .iter()
        .map(|preset| (preset.as_str().to_owned(), preset.default_quota()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_has_positive_limits_and_a_cache_suffix() {
        let config = CacheConfig::default();
        assert!(config.total_quota.max_bytes.is_some_and(|b| b > 0));
        assert!(config.total_quota.max_resources.is_some_and(|c| c > 0));
        assert!(config.root.ends_with("cache"));
        assert_eq!(config.namespace_quotas.len(), CachePreset::ALL.len());
        config.validate().unwrap();
    }

    #[test]
    fn for_data_root_appends_one_cache_segment() {
        let config = CacheConfig::for_data_root("/srv/clyro");
        assert_eq!(config.root, PathBuf::from("/srv/clyro/cache"));
    }

    #[test]
    fn zero_manager_limits_are_rejected() {
        let config = CacheConfig {
            total_quota: CacheQuota::bytes(0),
            ..CacheConfig::default()
        };
        assert!(matches!(config.validate(), Err(CacheError::Config { .. })));

        let config = CacheConfig {
            total_quota: CacheQuota::resources(0),
            ..CacheConfig::default()
        };
        assert!(matches!(config.validate(), Err(CacheError::Config { .. })));
    }

    #[test]
    fn unlimited_quota_reports_itself() {
        assert!(CacheQuota::unlimited().is_unlimited());
        assert!(!CacheQuota::bytes(1).is_unlimited());
        assert!(!CacheQuota::resources(1).is_unlimited());
    }
}
