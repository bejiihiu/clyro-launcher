//! Download queue commands.

use std::num::NonZeroU32;
use std::path::PathBuf;
use std::time::Duration;

use launcher_download::{
    DownloadPriority, DownloadProgress, DownloadState, DownloadStats, DownloadTask,
};
use launcher_utils::OperationId;
use serde::{Deserialize, Serialize};

use crate::config::{
    LauncherConfig, NetworkConfig, NetworkSetting, NetworkSettings, NetworkUpdate,
};
use crate::error::ApiError;
use crate::events::DownloadPriorityView;
use crate::launcher::Launcher;

/// One file to fetch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadRequest {
    /// Absolute http(s) URL.
    pub url: String,
    /// Absolute destination path.
    pub destination: PathBuf,
    /// Expected size, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_size: Option<u64>,
    /// Expected SHA-1, when the source publishes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_sha1: Option<String>,
    /// Expected SHA-256, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_sha256: Option<String>,
    /// Scheduling class.
    #[serde(default)]
    pub priority: DownloadPriorityView,
}

impl From<DownloadPriorityView> for DownloadPriority {
    fn from(value: DownloadPriorityView) -> Self {
        match value {
            DownloadPriorityView::Critical => Self::Critical,
            DownloadPriorityView::Normal => Self::Normal,
            DownloadPriorityView::Background => Self::Background,
        }
    }
}

/// Queue limits advertised by the facade.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadLimits {
    /// Global concurrency.
    pub global: usize,
    /// Per-host concurrency.
    pub per_host: usize,
    /// Optional per-host request rate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests_per_second: Option<u32>,
}

impl DownloadLimits {
    fn validate(&self) -> Result<(), ApiError> {
        launcher_download::DownloadLimits {
            global: self.global,
            per_host: self.per_host,
            requests_per_second: self.requests_per_second,
        }
        .validate()
        .map_err(|error| ApiError::invalid(error.to_string()))
    }
}

impl Launcher {
    /// Every task this process knows.
    pub async fn downloads(&self) -> Vec<DownloadProgress> {
        self.inner.downloads.list().await
    }

    /// One task snapshot.
    pub async fn download(&self, id: &str) -> Option<DownloadProgress> {
        self.inner.downloads.snapshot(id).await
    }

    /// Enqueue one file. Returns the task id.
    pub async fn enqueue_download(&self, request: DownloadRequest) -> Result<String, ApiError> {
        self.require_online()?;
        if request.destination.as_os_str().is_empty() {
            return Err(ApiError::invalid("download destination is empty"));
        }
        let task_id = uuid::Uuid::new_v4().to_string();
        let operation = OperationId::new();
        self.inner.operations.bind_download(&task_id, operation);

        let mut task = DownloadTask::new(request.url, request.destination)
            .with_id(task_id.clone())
            .with_priority(DownloadPriority::from(request.priority));
        if let Some(size) = request.expected_size {
            task = task.with_expected_size(size);
        }
        if let Some(sha1) = request.expected_sha1 {
            task = task.with_expected_sha1(sha1);
        }
        if let Some(sha256) = request.expected_sha256 {
            task = task.with_expected_sha256(sha256);
        }
        self.inner.downloads.enqueue(task).await?;
        Ok(task_id)
    }

    /// Pause a queued or active task.
    pub async fn pause_download(&self, id: &str) -> Result<(), ApiError> {
        self.inner.downloads.pause(id).await?;
        Ok(())
    }

    /// Resume a paused task.
    pub async fn resume_download(&self, id: &str) -> Result<(), ApiError> {
        self.inner.downloads.resume(id).await?;
        Ok(())
    }

    /// Cancel a task and remove its partial file.
    pub async fn cancel_download(&self, id: &str) -> Result<(), ApiError> {
        self.inner.downloads.cancel(id).await?;
        Ok(())
    }

    /// Retry a failed or cancelled task.
    pub async fn retry_download(&self, id: &str) -> Result<(), ApiError> {
        self.inner.downloads.retry(id).await?;
        Ok(())
    }

    /// Remove a terminal task.
    pub async fn remove_download(&self, id: &str) -> Result<(), ApiError> {
        self.inner.downloads.remove(id).await?;
        Ok(())
    }

    /// Delete finished rows older than `older_than_secs`.
    pub async fn clear_finished_downloads(&self, older_than_secs: u64) -> Result<usize, ApiError> {
        Ok(self
            .inner
            .downloads
            .clear_finished(Duration::from_secs(older_than_secs))
            .await?)
    }

    /// Aggregate counters.
    pub async fn download_stats(&self) -> DownloadStats {
        self.inner.downloads.stats().await
    }

    /// Wait for a task to reach a terminal state.
    pub async fn wait_download(&self, id: &str) -> Result<DownloadState, ApiError> {
        Ok(self.inner.downloads.wait(id).await?)
    }

    /// Persist and apply new queue limits.
    ///
    /// This is the narrow form of [`Launcher::update_network_settings`] for the
    /// downloads screen: the concurrency and rate subset is applied to the
    /// running scheduler immediately, and the same values are saved to
    /// `launcher.json`.
    pub async fn set_download_limits(&self, limits: DownloadLimits) -> Result<(), ApiError> {
        limits.validate()?;
        let mut network = self.current_network();
        network.concurrency.global = limits.global;
        network.concurrency.per_host = limits.per_host;
        network.concurrency.requests_per_second = limits.requests_per_second;
        self.update_network_settings(network)?;
        Ok(())
    }

    /// Replace the whole network policy.
    ///
    /// Validation runs before anything is touched. Concurrency and
    /// `requests_per_second` are pushed into the running scheduler through
    /// [`launcher_download::DownloadManager::set_limits`]. Proxy, timeouts,
    /// redirects, loopback-HTTP and offline mode are saved to `launcher.json`
    /// and only take effect on the next [`crate::Launcher::open`], because the
    /// HTTP clients captured them when the facade was built.
    ///
    /// The returned [`NetworkUpdate`] names what applied live and what needs a
    /// restart; both lists are empty when nothing changed.
    pub fn update_network_settings(
        &self,
        network: NetworkConfig,
    ) -> Result<NetworkUpdate, ApiError> {
        network.validate()?;
        let current = self.current_network();
        let mut update = NetworkUpdate::default();

        if network.concurrency.global != current.concurrency.global
            || network.concurrency.per_host != current.concurrency.per_host
        {
            update.live.push(NetworkSetting::Concurrency);
        }
        if network.concurrency.requests_per_second != current.concurrency.requests_per_second {
            update.live.push(NetworkSetting::RequestsPerSecond);
        }
        if network.proxy != current.proxy {
            update.restart_required.push(NetworkSetting::Proxy);
        }
        if network.connect_timeout_ms != current.connect_timeout_ms {
            update.restart_required.push(NetworkSetting::ConnectTimeout);
        }
        if network.request_timeout_ms != current.request_timeout_ms {
            update.restart_required.push(NetworkSetting::RequestTimeout);
        }
        if network.max_redirects != current.max_redirects {
            update.restart_required.push(NetworkSetting::MaxRedirects);
        }
        if network.allow_loopback_http != current.allow_loopback_http {
            update
                .restart_required
                .push(NetworkSetting::AllowLoopbackHttp);
        }
        if network.offline != current.offline {
            update.restart_required.push(NetworkSetting::Offline);
        }

        // Persist before the live swap: a bad config fails here and leaves the
        // running scheduler untouched. Validation above already rejected the
        // values the scheduler would refuse, so the live call cannot be the
        // first place an error shows up.
        let path = LauncherConfig::path_in(&self.inner.data_root);
        let mut config = LauncherConfig::load_or_default(&path)?;
        config.data_root = Some(self.inner.data_root.clone());
        config.network = network.clone();
        config.save(&path)?;

        self.inner
            .downloads
            .set_limits(launcher_download::DownloadLimits {
                global: network.concurrency.global,
                per_host: network.concurrency.per_host,
                requests_per_second: network.concurrency.requests_per_second,
            })
            .map_err(|error| ApiError::invalid(error.to_string()))?;

        *self
            .inner
            .network
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = network;

        Ok(update)
    }

    /// Current live queue limits.
    pub fn download_limits(&self) -> DownloadLimits {
        let limits = self.inner.downloads.limits();
        DownloadLimits {
            global: limits.global,
            per_host: limits.per_host,
            requests_per_second: limits.requests_per_second,
        }
    }

    /// Read-only network snapshot.
    ///
    /// Live concurrency/rate come from the running scheduler; the rest is the
    /// persisted policy the next open will use. The proxy endpoint is redacted.
    pub fn network_settings(&self) -> NetworkSettings {
        let network = self.current_network();
        let limits = self.inner.downloads.limits();
        NetworkSettings {
            global_concurrency: limits.global,
            per_host_concurrency: limits.per_host,
            requests_per_second: limits.requests_per_second,
            proxy: network
                .proxy
                .as_deref()
                .map(launcher_download::redact_proxy),
            connect_timeout_ms: network.connect_timeout_ms,
            request_timeout_ms: network.request_timeout_ms,
            max_redirects: network.max_redirects,
            allow_loopback_http: network.allow_loopback_http,
            offline: network.offline,
        }
    }

    fn current_network(&self) -> NetworkConfig {
        self.inner
            .network
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Validate a limits value without applying it.
    pub fn validate_download_limits(limits: &DownloadLimits) -> Result<(), ApiError> {
        limits.validate()
    }

    /// Convert the advertised rate into the `NonZeroU32` the manager wants.
    pub fn rate_limit(limits: &DownloadLimits) -> Option<NonZeroU32> {
        limits.requests_per_second.and_then(NonZeroU32::new)
    }

    /// Reject enqueueing when offline with a stable code (used by tests and the UI
    /// before it opens a queue dialog).
    pub fn assert_online(&self) -> Result<(), ApiError> {
        self.require_online()
    }
}
