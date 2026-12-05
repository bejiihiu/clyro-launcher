//! Logs, metrics and support bundles.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use launcher_core::InstanceId;
use launcher_diagnostics::bundle::{BundleReport, BundleRequest};
use launcher_diagnostics::metrics::MetricsSnapshot;
use serde_json::json;

use crate::error::{ApiError, ApiErrorCode};
use crate::launcher::Launcher;

/// How much of a log file is loaded when the UI asks for a tail.
pub const MAX_LOG_TAIL_BYTES: u64 = 512 * 1024;

impl Launcher {
    /// Last `lines` lines of an instance's game log, or the launcher log when
    /// `instance_id` is `None`.
    pub async fn logs_tail(
        &self,
        instance_id: Option<&InstanceId>,
        lines: usize,
    ) -> Result<Vec<String>, ApiError> {
        let directory = match instance_id {
            Some(id) => self.inner.instances.paths(id)?.logs_dir(),
            None => launcher_diagnostics::logging::log_directory(&self.inner.data_root),
        };
        let Some(file) = newest_log_file(&directory) else {
            return Ok(Vec::new());
        };
        let path = file.clone();
        tokio::task::spawn_blocking(move || read_tail(&path, lines))
            .await
            .map_err(|error| ApiError::internal(error.to_string()))?
    }

    /// Metrics snapshot for the diagnostics screen.
    pub fn metrics_snapshot(&self) -> MetricsSnapshot {
        self.inner.metrics.snapshot()
    }

    /// Prometheus text rendering, handy for bug reports and local scraping.
    pub fn metrics_prometheus(&self) -> String {
        self.inner.metrics.render_prometheus()
    }

    /// Export a redacted, bounded support ZIP.
    pub async fn export_diagnostic_bundle(
        &self,
        destination: impl Into<PathBuf>,
    ) -> Result<BundleReport, ApiError> {
        let config = &self.inner.config;
        let snapshot = json!({
            "dataRoot": self.inner.data_root,
            "network": {
                "concurrency": config.network.concurrency,
                "offline": config.network.offline,
                "connectTimeoutMs": config.network.connect_timeout_ms,
                "requestTimeoutMs": config.network.request_timeout_ms,
                "maxRedirects": config.network.max_redirects,
                "proxyConfigured": config.network.proxy.is_some(),
            },
            "java": {
                "preferSystem": config.java.prefer_system,
                "defaultMajor": config.java.default_major,
            },
            "services": {
                "mojang": config.services.mojang_manifest_url,
                "fabric": config.services.fabric_base_url,
                "quilt": config.services.quilt_base_url,
                "forge": config.services.forge_maven_url,
                "neoforge": config.services.neoforge_maven_url,
            },
            "startup": self.startup_report(),
        });
        let db_schema = self.inner.db.schema_version().await.ok();
        let request = BundleRequest::new(
            self.inner.data_root.clone(),
            destination.into(),
            env!("CARGO_PKG_VERSION"),
        )
        .with_config(snapshot);
        let mut request = request;
        request.db_schema_version = db_schema;
        request.storage_schema_version = launcher_storage::CURRENT_SCHEMA_VERSION;
        launcher_diagnostics::bundle::export(request)
            .await
            .map_err(ApiError::from)
    }
}

fn newest_log_file(directory: &Path) -> Option<PathBuf> {
    let preferred = directory.join("latest.log");
    if preferred.is_file() {
        return Some(preferred);
    }
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in std::fs::read_dir(directory).ok()?.flatten() {
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) != Some("log") {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let modified = metadata.modified().unwrap_or(std::time::UNIX_EPOCH);
        if best.as_ref().is_none_or(|(current, _)| modified > *current) {
            best = Some((modified, path));
        }
    }
    best.map(|(_, path)| path)
}

fn read_tail(path: &Path, lines: usize) -> Result<Vec<String>, ApiError> {
    if lines == 0 {
        return Ok(Vec::new());
    }
    let mut file = std::fs::File::open(path).map_err(|error| {
        ApiError::new(
            ApiErrorCode::Storage,
            format!("read log {}: {error}", path.display()),
        )
    })?;
    let length = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    let start = length.saturating_sub(MAX_LOG_TAIL_BYTES);
    if start > 0 {
        file.seek(SeekFrom::Start(start))
            .map_err(|error| ApiError::new(ApiErrorCode::Storage, format!("seek log: {error}")))?;
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|error| ApiError::new(ApiErrorCode::Storage, format!("read log: {error}")))?;
    let text = String::from_utf8_lossy(&bytes);
    let mut all: Vec<String> = text.lines().map(str::to_owned).collect();
    if start > 0 && !all.is_empty() {
        // the first line is probably cut in half
        all.remove(0);
    }
    let keep = lines.min(all.len());
    Ok(all.split_off(all.len() - keep))
}
