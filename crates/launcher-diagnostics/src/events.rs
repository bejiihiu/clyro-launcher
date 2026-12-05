//! Domain-event to metrics bridge.
//!
//! The API facade pumps [`DomainEvent`]s into the UI. This module is an optional
//! second consumer: it turns the same stream into counters and histograms so the
//! diagnostics screen can show download volume, install duration and repair totals
//! without a second event bus.
//!
//! The bridge never keeps task ids as labels; it aggregates by outcome and by
//! operation, which keeps cardinality bounded.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use launcher_core::DomainEvent;
use launcher_utils::OperationId;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

use crate::metrics::{MetricsRegistry, names};

/// Pure event-to-metric mapper with a small table of in-flight operations.
#[derive(Debug, Clone)]
pub struct EventMetricsBridge {
    metrics: MetricsRegistry,
    started: Arc<Mutex<HashMap<OperationId, Instant>>>,
}

impl EventMetricsBridge {
    /// Wrap a registry.
    pub fn new(metrics: MetricsRegistry) -> Self {
        Self {
            metrics,
            started: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Registry this bridge writes to.
    pub fn metrics(&self) -> &MetricsRegistry {
        &self.metrics
    }

    /// Apply one event. Unknown future variants are ignored.
    pub fn handle(&self, event: &DomainEvent) {
        match event {
            DomainEvent::DownloadStarted { total, .. } => {
                self.metrics
                    .add_with(names::DOWNLOAD_TASKS_TOTAL, &[("state", "started")], 1);
                self.metrics.add_gauge(names::DOWNLOADS_ACTIVE, 1.0);
                if *total > 0 {
                    self.metrics.set_gauge(names::DOWNLOAD_PROGRESS_RATIO, 0.0);
                }
            }
            DomainEvent::DownloadCompleted { bytes, .. } => {
                self.metrics.add_gauge(names::DOWNLOADS_ACTIVE, -1.0);
                self.metrics.record_download_completed(*bytes);
            }
            DomainEvent::DownloadProgress { progress, .. } => {
                // aggregate only: per-task bytes would be unbounded cardinality
                if progress.total > 0 {
                    let fraction = progress.done as f64 / progress.total as f64;
                    self.metrics
                        .set_gauge(names::DOWNLOAD_PROGRESS_RATIO, fraction.clamp(0.0, 1.0));
                }
            }
            DomainEvent::InstallationStarted { .. } => {
                self.mark_started(operation_of(event));
                self.metrics
                    .add_with(names::INSTALL_TOTAL, &[("result", "started")], 1);
            }
            DomainEvent::InstallationCompleted { .. } => {
                self.observe_duration(operation_of(event));
                self.metrics
                    .add_with(names::INSTALL_TOTAL, &[("result", "completed")], 1);
            }
            DomainEvent::InstallationFailed { .. } => {
                self.observe_duration(operation_of(event));
                self.metrics
                    .add_with(names::INSTALL_TOTAL, &[("result", "failed")], 1);
            }
            DomainEvent::RepairCompleted { .. } => {
                self.metrics.inc(names::REPAIRS_COMPLETED_TOTAL);
            }
            DomainEvent::InstanceStateChanged { to, .. } => {
                self.metrics.add_with(
                    names::INSTANCE_STATE_CHANGES_TOTAL,
                    &[("to", to.as_str())],
                    1,
                );
            }
            _ => {}
        }
    }

    /// Consume a broadcast stream until the sender is dropped.
    ///
    /// Lagging behind is normal and non-fatal: skipped events only mean a few
    /// aggregate samples are missing, never a stalled UI.
    pub fn spawn(self, mut receiver: broadcast::Receiver<DomainEvent>) -> JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                match receiver.recv().await {
                    Ok(event) => self.handle(&event),
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        })
    }

    fn mark_started(&self, operation: OperationId) {
        lock(&self.started).insert(operation, Instant::now());
    }

    fn observe_duration(&self, operation: OperationId) {
        if let Some(started) = lock(&self.started).remove(&operation) {
            self.metrics.observe(
                names::INSTALL_DURATION_SECONDS,
                started.elapsed().as_secs_f64(),
            );
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Operation id carried by every event context.
fn operation_of(event: &DomainEvent) -> OperationId {
    use DomainEvent::{
        DownloadCompleted, DownloadProgress, DownloadStarted, InstallationCompleted,
        InstallationFailed, InstallationStarted, InstallationStepStarted, InstanceCreated,
        InstanceDeleted, InstanceReady, InstanceRenamed, InstanceStateChanged, MetadataResolved,
        ProcessExited, ProcessStarted, RepairCompleted,
    };
    let context = match event {
        InstanceCreated { context, .. }
        | InstanceDeleted { context, .. }
        | InstanceRenamed { context, .. }
        | InstanceStateChanged { context, .. }
        | InstallationStarted { context, .. }
        | MetadataResolved { context, .. }
        | DownloadStarted { context, .. }
        | DownloadProgress { context, .. }
        | DownloadCompleted { context, .. }
        | InstallationStepStarted { context, .. }
        | InstallationCompleted { context, .. }
        | InstallationFailed { context, .. }
        | RepairCompleted { context, .. }
        | InstanceReady { context, .. }
        | ProcessStarted { context, .. }
        | ProcessExited { context, .. } => context,
    };
    context.operation
}

#[cfg(test)]
mod tests {
    use super::*;
    use launcher_core::{EventContext, InstallationId, InstanceId, InstanceState};
    use launcher_utils::Progress;

    fn context() -> EventContext {
        EventContext::new(OperationId::new())
    }

    #[test]
    fn download_events_aggregate_bytes_and_active_gauge() {
        let metrics = MetricsRegistry::default();
        let bridge = EventMetricsBridge::new(metrics.clone());
        let context = context();
        bridge.handle(&DomainEvent::DownloadStarted {
            context: context.clone(),
            task_id: "a".to_owned(),
            total: 100,
        });
        bridge.handle(&DomainEvent::DownloadStarted {
            context: context.clone(),
            task_id: "b".to_owned(),
            total: 50,
        });
        bridge.handle(&DomainEvent::DownloadProgress {
            context: context.clone(),
            task_id: "a".to_owned(),
            progress: Progress::new(25, 100),
        });
        bridge.handle(&DomainEvent::DownloadCompleted {
            context,
            task_id: "a".to_owned(),
            bytes: 100,
        });
        assert_eq!(metrics.gauge_value(names::DOWNLOADS_ACTIVE, &[]), Some(1.0));
        assert_eq!(
            metrics.counter_value(names::DOWNLOAD_BYTES_TOTAL, &[]),
            Some(100)
        );
    }

    #[test]
    fn install_duration_is_observed() {
        let metrics = MetricsRegistry::default();
        let bridge = EventMetricsBridge::new(metrics.clone());
        let context = EventContext::new(OperationId::new())
            .with_instance(InstanceId::parse("survival").expect("instance"))
            .with_installation(
                InstallationId::parse(&OperationId::new().to_string()).expect("installation"),
            );
        bridge.handle(&DomainEvent::InstallationStarted {
            context: context.clone(),
            game_version: "1.21.1".to_owned(),
            loader: launcher_core::LoaderId::Vanilla,
        });
        bridge.handle(&DomainEvent::InstallationCompleted {
            context,
            generation: 1,
        });
        assert_eq!(
            metrics.counter_value(names::INSTALL_TOTAL, &[("result", "completed")]),
            Some(1)
        );
        assert_eq!(
            metrics.counter_value(names::INSTALL_DURATION_SECONDS, &[]),
            None,
            "histograms are not counters"
        );
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.histograms.len(), 1);
        assert_eq!(snapshot.histograms[0].count, 1);
    }

    #[test]
    fn state_changes_and_repairs_are_counted() {
        let metrics = MetricsRegistry::default();
        let bridge = EventMetricsBridge::new(metrics.clone());
        bridge.handle(&DomainEvent::InstanceStateChanged {
            context: context(),
            from: InstanceState::Downloading,
            to: InstanceState::Ready,
        });
        bridge.handle(&DomainEvent::RepairCompleted {
            context: context(),
            generation: 2,
        });
        assert_eq!(
            metrics.counter_value(names::INSTANCE_STATE_CHANGES_TOTAL, &[("to", "ready")]),
            Some(1)
        );
        assert_eq!(
            metrics.counter_value(names::REPAIRS_COMPLETED_TOTAL, &[]),
            Some(1)
        );
    }
}
