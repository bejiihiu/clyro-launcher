//! The public facade: enqueue, schedule, control, observe and recover downloads.
//!
//! One manager owns one process-wide queue. Live state lives in memory; every
//! transition is mirrored into `launcher-db` so a restart can pick the queue up
//! again. See [`DownloadManagerConfig`] for concurrency, retry and disk-reserve
//! knobs.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use launcher_db::{Database, DownloadTaskRecord};
use launcher_storage::{CasStore, LinkPolicy};
use launcher_utils::{RetryPolicy, SpeedEstimator, now_unix};
use tokio::sync::{Mutex, broadcast, mpsc, watch};

use crate::events::{DownloadEvent, DownloadStats};
use crate::http::{HttpConfig, HttpTransport, RateGate, Transport, TransportError};
use crate::persist::{self, PersistState};
use crate::scheduler::{Scheduler, SchedulerConfig};
use crate::task::{
    DownloadError, DownloadProgress, DownloadState, DownloadTask, ErrorCategory, TaskId,
    ValidatedTask,
};
use crate::transfer::{self, TransferControl, TransferOutcome, TransferRequest};

/// Manager configuration.
#[derive(Debug, Clone)]
pub struct DownloadManagerConfig {
    /// Transfers running at once across all hosts.
    pub global_concurrency: usize,
    /// Transfers running at once per host.
    pub per_host_concurrency: usize,
    /// Optional request-start rate limit per host, in requests per second.
    pub requests_per_second: Option<NonZeroU32>,
    /// Retry budget and backoff shape.
    pub retry: RetryPolicy,
    /// Extra free space to keep on the destination volume.
    pub reserve_bytes: u64,
    /// Reject new work when this many tasks are pending (queued, active or paused).
    pub max_pending: usize,
    /// Minimum interval between progress events for one task.
    pub progress_interval: Duration,
    /// How CAS objects are materialized into destinations.
    pub link_policy: LinkPolicy,
    /// Hard ceiling on one response body, enforced in the transfer loop even when
    /// the server does not declare a size. Keep in sync with the transport's
    /// [`HttpConfig::max_body_bytes`] (the default does this for you).
    pub max_body_bytes: u64,
    /// Broadcast channel capacity; slow subscribers drop the oldest events.
    pub event_buffer: usize,
}

impl Default for DownloadManagerConfig {
    fn default() -> Self {
        Self {
            global_concurrency: 4,
            per_host_concurrency: 2,
            requests_per_second: None,
            retry: RetryPolicy::default(),
            reserve_bytes: 64 * 1024 * 1024,
            max_pending: 10_000,
            progress_interval: Duration::from_millis(250),
            link_policy: LinkPolicy::Auto,
            max_body_bytes: crate::http::DEFAULT_MAX_BODY_BYTES,
            event_buffer: 1024,
        }
    }
}

/// Highest accepted global concurrency. A value above this is almost certainly
/// a typo and would open a socket storm.
pub const MAX_GLOBAL_CONCURRENCY: usize = 64;

/// Highest accepted per-host request-start rate.
pub const MAX_REQUESTS_PER_SECOND: u32 = 10_000;

/// Live concurrency and rate limits.
///
/// The manager reads these on every dispatcher pass, so [`DownloadManager::set_limits`]
/// can change them while work is queued. Transfers that already started keep their
/// slot until they finish; nothing is cancelled and no task is leaked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadLimits {
    /// Transfers running at once across every host (`1..=64`).
    pub global: usize,
    /// Transfers running at once for one host (`1..=global`).
    pub per_host: usize,
    /// Optional per-host request-start rate. Zero is rejected.
    pub requests_per_second: Option<u32>,
}

impl Default for DownloadLimits {
    fn default() -> Self {
        Self {
            global: 4,
            per_host: 2,
            requests_per_second: None,
        }
    }
}

impl DownloadLimits {
    /// Reject zero, inverted and oversized limits before they reach the scheduler.
    pub fn validate(self) -> Result<(), DownloadError> {
        if self.global == 0 || self.global > MAX_GLOBAL_CONCURRENCY {
            return Err(DownloadError::InvalidLimits {
                reason: format!(
                    "global concurrency must be between 1 and {MAX_GLOBAL_CONCURRENCY}"
                ),
            });
        }
        if self.per_host == 0 || self.per_host > self.global {
            return Err(DownloadError::InvalidLimits {
                reason: "per-host concurrency must be between 1 and the global limit".to_owned(),
            });
        }
        if let Some(rate) = self.requests_per_second
            && (rate == 0 || rate > MAX_REQUESTS_PER_SECOND)
        {
            return Err(DownloadError::InvalidLimits {
                reason: format!(
                    "requests per second must be between 1 and {MAX_REQUESTS_PER_SECOND}"
                ),
            });
        }
        Ok(())
    }
}

/// Read-only network settings snapshot for the API layer.
///
/// `proxy` is the redacted endpoint (`scheme://host:port`); credentials never
/// cross this boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkSettings {
    /// Transfers running at once across every host.
    pub global_concurrency: usize,
    /// Transfers running at once for one host.
    pub per_host_concurrency: usize,
    /// Per-host request-start rate, when one is configured.
    pub requests_per_second: Option<u32>,
    /// Redacted proxy endpoint, when one is configured.
    pub proxy: Option<String>,
    /// Hard ceiling on one response body.
    pub max_body_bytes: u64,
}

/// What recovery did with the rows it found.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    /// Rows verified from a complete part or an existing destination.
    pub completed: usize,
    /// Rows deleted because their URL/path/state was unusable.
    pub dropped: usize,
    /// Partial files removed because they were larger than the expected size.
    pub truncated: usize,
    /// Rows requeued for a transfer (including partial resumes).
    pub requeued: usize,
}

/// Download manager. Cloneable; every clone shares the same queue and events.
#[derive(Clone)]
pub struct DownloadManager {
    inner: Arc<ManagerInner>,
}

struct ManagerInner {
    db: Database,
    config: DownloadManagerConfig,
    transport: Arc<dyn Transport>,
    cas: Option<CasStore>,
    scheduler: Scheduler,
    rate: RateGate,
    events: broadcast::Sender<DownloadEvent>,
    tasks: Mutex<HashMap<TaskId, TaskEntry>>,
    groups: Mutex<HashMap<TransferKey, Group>>,
    enqueue_lock: Mutex<()>,
    started: AtomicBool,
    shutdown: AtomicBool,
}

struct TaskEntry {
    task: DownloadTask,
    validated: ValidatedTask,
    key: TransferKey,
    state: DownloadState,
    downloaded: u64,
    total: Option<u64>,
    attempts: u32,
    error: Option<String>,
    control: Arc<TransferControl>,
    state_tx: watch::Sender<DownloadState>,
    speed: f64,
    created_at: i64,
    started_at: Option<i64>,
    completed_at: Option<i64>,
    primary: bool,
}

impl TaskEntry {
    fn progress(&self) -> DownloadProgress {
        let eta = match (self.total, self.speed) {
            (Some(total), speed) if speed > 0.0 && total > self.downloaded => Some(
                Duration::from_secs_f64((total - self.downloaded) as f64 / speed),
            ),
            _ => None,
        };
        DownloadProgress {
            id: self.task.id.clone(),
            host: self.validated.host.clone(),
            destination: self.task.destination.clone(),
            state: self.state,
            downloaded_bytes: self.downloaded,
            total_bytes: self.total,
            speed_bytes_per_sec: self.speed,
            eta,
            attempts: self.attempts,
            priority: self.task.priority,
            error: self.error.clone(),
        }
    }

    fn persist_state(&self) -> PersistState {
        PersistState {
            state: self.state,
            downloaded_bytes: self.downloaded,
            attempts: self.attempts,
            created_at: self.created_at,
            started_at: self.started_at,
            completed_at: self.completed_at,
            last_error: self.error.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum TransferKey {
    Sha256(String),
    Sha1(String),
    Url(String),
}

fn transfer_key(validated: &ValidatedTask) -> TransferKey {
    if let Some(hash) = &validated.sha256 {
        return TransferKey::Sha256(hash.hex.clone());
    }
    if let Some(hash) = &validated.sha1 {
        return TransferKey::Sha1(hash.hex.clone());
    }
    TransferKey::Url(validated.url.as_str().to_owned())
}

#[derive(Debug)]
struct Group {
    primary: TaskId,
    waiters: Vec<TaskId>,
}

struct Finished {
    host: String,
    destination: PathBuf,
    session_id: Option<String>,
    bytes: u64,
    duration_ms: u64,
}

impl DownloadManager {
    /// Open a manager with the production HTTP client and run startup recovery.
    pub async fn open(
        config: DownloadManagerConfig,
        database: Database,
    ) -> Result<Self, DownloadError> {
        let transport = Arc::new(
            HttpTransport::new(HttpConfig {
                max_body_bytes: config.max_body_bytes,
                ..HttpConfig::default()
            })
            .map_err(|error| match error {
                TransportError::InvalidProxy { reason } => DownloadError::InvalidProxy { reason },
                other => DownloadError::Client(other.to_string()),
            })?,
        );
        Self::open_with(config, database, transport, None).await
    }

    /// Open a manager with an injected transport (tests) and optional CAS.
    pub async fn open_with(
        config: DownloadManagerConfig,
        database: Database,
        transport: Arc<dyn Transport>,
        cas: Option<CasStore>,
    ) -> Result<Self, DownloadError> {
        let scheduler = Scheduler::new(SchedulerConfig {
            global_limit: config.global_concurrency,
            per_host_limit: config.per_host_concurrency,
        });
        let rate = RateGate::new(config.requests_per_second);
        let (events, _) = broadcast::channel(config.event_buffer.max(1));
        let manager = Self {
            inner: Arc::new(ManagerInner {
                db: database,
                config,
                transport,
                cas,
                scheduler,
                rate,
                events,
                tasks: Mutex::new(HashMap::new()),
                groups: Mutex::new(HashMap::new()),
                enqueue_lock: Mutex::new(()),
                started: AtomicBool::new(false),
                shutdown: AtomicBool::new(false),
            }),
        };
        let report = manager.recover().await?;
        if report != RecoveryReport::default() {
            tracing::info!(
                requeued = report.requeued,
                completed = report.completed,
                dropped = report.dropped,
                truncated = report.truncated,
                "download queue recovered"
            );
        }
        Ok(manager)
    }

    /// Start dispatching queued work. Idempotent.
    pub fn start(&self) -> Result<(), DownloadError> {
        if self.inner.started.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let weak: Weak<ManagerInner> = Arc::downgrade(&self.inner);
        self.inner.scheduler.start(move |id| {
            let weak = Weak::clone(&weak);
            Box::pin(async move {
                if let Some(inner) = weak.upgrade() {
                    inner.run_task(id).await;
                }
            })
        });
        Ok(())
    }

    /// Replace the live limits.
    ///
    /// The change is picked up by the dispatcher on its next pass and queued work
    /// starts or waits accordingly. In-flight transfers are not cancelled and keep
    /// their slot; a lowered global limit simply stops new starts until the active
    /// count drops below it.
    pub fn set_limits(&self, limits: DownloadLimits) -> Result<(), DownloadError> {
        limits.validate()?;
        self.inner.scheduler.update_config(SchedulerConfig {
            global_limit: limits.global,
            per_host_limit: limits.per_host,
        });
        self.inner
            .rate
            .set_rate(limits.requests_per_second.and_then(NonZeroU32::new));
        self.inner.scheduler.wake();
        tracing::info!(
            global = limits.global,
            per_host = limits.per_host,
            requests_per_second = ?limits.requests_per_second,
            "download limits updated"
        );
        Ok(())
    }

    /// Apply the live subset of a full manager config.
    ///
    /// Only `global_concurrency`, `per_host_concurrency` and `requests_per_second`
    /// can change after `open`; transport, retry policy, CAS and event buffering are
    /// fixed for the manager's lifetime.
    pub fn update_config(&self, config: DownloadManagerConfig) -> Result<(), DownloadError> {
        self.set_limits(DownloadLimits {
            global: config.global_concurrency,
            per_host: config.per_host_concurrency,
            requests_per_second: config.requests_per_second.map(NonZeroU32::get),
        })
    }

    /// Current live limits.
    pub fn limits(&self) -> DownloadLimits {
        let scheduler = self.inner.scheduler.config();
        DownloadLimits {
            global: scheduler.global_limit,
            per_host: scheduler.per_host_limit,
            requests_per_second: self.inner.rate.rate().map(NonZeroU32::get),
        }
    }

    /// Network settings snapshot for the API/UI layer.
    pub fn network_settings(&self) -> NetworkSettings {
        let limits = self.limits();
        NetworkSettings {
            global_concurrency: limits.global,
            per_host_concurrency: limits.per_host,
            requests_per_second: limits.requests_per_second,
            proxy: self.inner.transport.proxy_endpoint(),
            max_body_bytes: self.inner.config.max_body_bytes,
        }
    }

    /// Stop accepting work and abort the dispatcher. Running transfers are not killed.
    pub fn shutdown(&self) {
        self.inner.shutdown.store(true, Ordering::SeqCst);
        self.inner.scheduler.shutdown();
        self.inner.started.store(false, Ordering::SeqCst);
    }

    /// Create a persisted session for an owner (an installation, a pack update, ...).
    pub async fn create_session(
        &self,
        owner_type: &str,
        owner_id: &str,
    ) -> Result<String, DownloadError> {
        persist::create_session(&self.inner.db, owner_type, owner_id).await
    }

    /// Enqueue one task. Returns its id, or the id of an existing identical task.
    pub async fn enqueue(&self, task: DownloadTask) -> Result<TaskId, DownloadError> {
        self.inner.enqueue(task).await
    }

    /// Enqueue several tasks in order. Stops at the first failure; tasks already
    /// accepted stay queued.
    pub async fn enqueue_many(
        &self,
        tasks: impl IntoIterator<Item = DownloadTask>,
    ) -> Result<Vec<TaskId>, DownloadError> {
        let mut ids = Vec::new();
        for task in tasks {
            ids.push(self.inner.enqueue(task).await?);
        }
        Ok(ids)
    }

    /// Enqueue tasks under a persisted session.
    pub async fn enqueue_in_session(
        &self,
        session_id: &str,
        tasks: impl IntoIterator<Item = DownloadTask>,
    ) -> Result<Vec<TaskId>, DownloadError> {
        let mut ids = Vec::new();
        for task in tasks {
            ids.push(self.inner.enqueue_in_session(task, session_id).await?);
        }
        persist::finalize_session(&self.inner.db, session_id).await?;
        Ok(ids)
    }

    /// Pause a queued or active task.
    pub async fn pause(&self, id: &str) -> Result<(), DownloadError> {
        self.inner.pause(id, false).await
    }

    /// Resume a paused task.
    pub async fn resume(&self, id: &str) -> Result<(), DownloadError> {
        self.inner.requeue(id).await
    }

    /// Cancel a task and remove its partial file.
    pub async fn cancel(&self, id: &str) -> Result<(), DownloadError> {
        self.inner.pause(id, true).await
    }

    /// Put a failed or cancelled task back in the queue.
    pub async fn retry(&self, id: &str) -> Result<(), DownloadError> {
        self.inner.requeue(id).await
    }

    /// Remove a non-active task from memory, DB and disk.
    pub async fn remove(&self, id: &str) -> Result<(), DownloadError> {
        self.inner.remove(id).await
    }

    /// Snapshot of one task.
    pub async fn snapshot(&self, id: &str) -> Option<DownloadProgress> {
        self.inner
            .tasks
            .lock()
            .await
            .get(id)
            .map(TaskEntry::progress)
    }

    /// Snapshot of every task known to this process, oldest first.
    pub async fn list(&self) -> Vec<DownloadProgress> {
        let tasks = self.inner.tasks.lock().await;
        let mut entries: Vec<_> = tasks.values().collect();
        entries.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| left.task.id.cmp(&right.task.id))
        });
        entries.iter().map(|entry| entry.progress()).collect()
    }

    /// Aggregate counters for a status bar.
    pub async fn stats(&self) -> DownloadStats {
        let tasks = self.inner.tasks.lock().await;
        let mut stats = DownloadStats::default();
        for entry in tasks.values() {
            match entry.state {
                DownloadState::Queued => stats.queued += 1,
                DownloadState::Active | DownloadState::Verifying => stats.active += 1,
                DownloadState::Paused => stats.paused += 1,
                DownloadState::Completed => stats.completed += 1,
                DownloadState::Failed => stats.failed += 1,
                DownloadState::Cancelled => stats.cancelled += 1,
            }
            stats.speed_bytes_per_sec += entry.speed;
            stats.downloaded_bytes = stats.downloaded_bytes.saturating_add(entry.downloaded);
            if let Some(total) = entry.total {
                stats.total_bytes = stats.total_bytes.saturating_add(total);
            }
        }
        stats
    }

    /// Subscribe to lifecycle events.
    pub fn subscribe(&self) -> broadcast::Receiver<DownloadEvent> {
        self.inner.events.subscribe()
    }

    /// Wait until a task reaches a terminal state.
    pub async fn wait(&self, id: &str) -> Result<DownloadState, DownloadError> {
        let mut receiver = {
            let tasks = self.inner.tasks.lock().await;
            tasks
                .get(id)
                .ok_or_else(|| DownloadError::TaskNotFound { id: id.to_owned() })?
                .state_tx
                .subscribe()
        };
        loop {
            let state = *receiver.borrow_and_update();
            if state.is_terminal() {
                return Ok(state);
            }
            receiver
                .changed()
                .await
                .map_err(|_| DownloadError::TaskNotFound { id: id.to_owned() })?;
        }
    }

    /// Delete finished rows (and in-memory entries) older than `older_than`.
    pub async fn clear_finished(&self, older_than: Duration) -> Result<usize, DownloadError> {
        let cutoff = now_unix().saturating_sub(older_than.as_secs() as i64);
        let removed = self
            .inner
            .db
            .download_tasks()
            .clear_finished(cutoff)
            .await?;
        let mut tasks = self.inner.tasks.lock().await;
        tasks.retain(|_, entry| {
            !(entry.state.is_terminal() && entry.completed_at.is_some_and(|when| when < cutoff))
        });
        Ok(removed)
    }

    /// Re-scan the database and rebuild the queue. Called by [`DownloadManager::open`].
    ///
    /// A single manager owns a database: every `running` row is treated as left
    /// over by a previous process. Running two managers on one database is not
    /// supported.
    pub async fn recover(&self) -> Result<RecoveryReport, DownloadError> {
        self.inner.recover().await
    }
}

impl ManagerInner {
    async fn enqueue(&self, task: DownloadTask) -> Result<TaskId, DownloadError> {
        self.enqueue_inner(task, None).await
    }

    async fn enqueue_in_session(
        &self,
        mut task: DownloadTask,
        session_id: &str,
    ) -> Result<TaskId, DownloadError> {
        task.session_id = Some(session_id.to_owned());
        self.enqueue_inner(task, Some(session_id)).await
    }

    async fn enqueue_inner(
        &self,
        task: DownloadTask,
        session_id: Option<&str>,
    ) -> Result<TaskId, DownloadError> {
        if self.shutdown.load(Ordering::SeqCst) {
            return Err(DownloadError::Shutdown);
        }
        let _guard = self.enqueue_lock.lock().await;
        let validated = task.validate()?;
        self.preflight(&task).await?;
        let key = transfer_key(&validated);

        {
            let tasks = self.tasks.lock().await;
            let mut pending = 0;
            for entry in tasks.values() {
                if entry.task.id == task.id {
                    return Ok(entry.task.id.clone());
                }
                if entry.task.destination == task.destination {
                    if entry.key == key {
                        return Ok(entry.task.id.clone());
                    }
                    return Err(DownloadError::DestinationConflict {
                        destination: task.destination.display().to_string(),
                    });
                }
                if !entry.state.is_terminal() {
                    pending += 1;
                }
            }
            if pending >= self.config.max_pending {
                return Err(DownloadError::QueueFull {
                    limit: self.config.max_pending,
                });
            }
        }

        let mut groups = self.groups.lock().await;
        let primary = !groups.contains_key(&key);
        if primary {
            groups.insert(
                key.clone(),
                Group {
                    primary: task.id.clone(),
                    waiters: Vec::new(),
                },
            );
        }
        drop(groups);

        let now = now_unix();
        let (state_tx, _) = watch::channel(DownloadState::Queued);
        let entry = TaskEntry {
            task: task.clone(),
            validated: validated.clone(),
            key: key.clone(),
            state: DownloadState::Queued,
            downloaded: 0,
            total: task.expected_size,
            attempts: 0,
            error: None,
            control: Arc::new(TransferControl::new()),
            state_tx,
            speed: 0.0,
            created_at: now,
            started_at: None,
            completed_at: None,
            primary,
        };

        if let Err(error) = persist::save(&self.db, &task, &entry.persist_state()).await {
            if primary {
                self.groups.lock().await.remove(&key);
            }
            return Err(error);
        }

        self.tasks.lock().await.insert(task.id.clone(), entry);
        if primary {
            self.scheduler
                .enqueue(task.id.clone(), validated.host.clone(), task.priority);
        } else if let Some(group) = self.groups.lock().await.get_mut(&key) {
            group.waiters.push(task.id.clone());
        }

        let _ = self.events.send(DownloadEvent::Queued {
            id: task.id.clone(),
            host: validated.host.clone(),
            priority: task.priority,
        });
        if let Some(session_id) = session_id {
            let _ = persist::finalize_session(&self.db, session_id).await;
        }
        Ok(task.id)
    }

    async fn preflight(&self, task: &DownloadTask) -> Result<(), DownloadError> {
        let Some(expected) = task.expected_size else {
            return Ok(());
        };
        let reserve = self.config.reserve_bytes;
        let needed = expected.saturating_add(reserve);
        let destination = task.destination.clone();
        let available = tokio::task::spawn_blocking(move || {
            nearest_existing(&destination).and_then(|path| fs4::available_space(path).ok())
        })
        .await
        .map_err(|error| DownloadError::Join(error.to_string()))?;

        if let Some(available) = available
            && available < needed
        {
            return Err(DownloadError::DiskFull {
                path: task.destination.display().to_string(),
                needed,
                available,
            });
        }
        Ok(())
    }

    async fn run_task(self: &Arc<Self>, id: TaskId) {
        let prepared = {
            let mut tasks = self.tasks.lock().await;
            let Some(entry) = tasks.get_mut(&id) else {
                return;
            };
            if entry.state != DownloadState::Queued {
                return;
            }
            entry.state = DownloadState::Active;
            entry.attempts = entry.attempts.saturating_add(1);
            entry.error = None;
            entry.control = Arc::new(TransferControl::new());
            entry.started_at.get_or_insert_with(now_unix);
            let _ = entry.state_tx.send_replace(DownloadState::Active);
            (
                entry.task.clone(),
                entry.validated.clone(),
                entry.key.clone(),
                entry.primary,
                Arc::clone(&entry.control),
                entry.total,
            )
        };
        let (task, validated, key, primary, control, total) = prepared;

        if let Err(error) = self.persist_entry(&id).await {
            tracing::warn!(id = %id, %error, "could not persist the running state");
        }
        let _ = self.events.send(DownloadEvent::Started {
            id: id.clone(),
            host: validated.host.clone(),
            destination: task.destination.clone(),
            total_bytes: total,
        });

        // already on disk with the right digest: no network at all
        match self.existing_matches(&validated).await {
            Ok(true) => {
                let bytes = file_size(&validated.destination).await.unwrap_or(0);
                self.complete_with_waiters(&id, &key, primary, &validated, bytes)
                    .await;
                return;
            }
            Ok(false) => {}
            Err(error) => tracing::debug!(id = %id, %error, "destination pre-check failed"),
        }

        // already in the CAS: link it in
        if let Some(bytes) = self.try_cas(&validated).await {
            self.complete_with_waiters(&id, &key, primary, &validated, bytes)
                .await;
            return;
        }

        if let Err(error) = self.preflight(&task).await {
            self.fail_with_waiters(&id, &key, primary, &error).await;
            return;
        }

        let part = match transfer::part_path(&task.destination) {
            Ok(part) => part,
            Err(error) => {
                self.fail_with_waiters(&id, &key, primary, &error).await;
                return;
            }
        };

        let (tx, mut rx) = mpsc::channel::<u64>(8);
        let progress: transfer::ProgressFn = {
            let tx = tx.clone();
            Arc::new(move |bytes| {
                // never block the transfer on a slow observer
                let _ = tx.try_send(bytes);
            })
        };
        let progress_task = {
            let inner = Arc::clone(self);
            let id = id.clone();
            let host = validated.host.clone();
            tokio::spawn(async move {
                inner.consume_progress(id, host, total, &mut rx).await;
            })
        };

        let outcome = {
            let request = TransferRequest {
                task: &validated,
                headers: &task.headers,
                transport: self.transport.as_ref(),
                rate: &self.rate,
                retry: self.config.retry,
                max_body_bytes: self.config.max_body_bytes,
                control: control.as_ref(),
                progress: &progress,
            };
            transfer::execute(request, &part).await
        };
        drop(tx);
        drop(progress);
        let _ = progress_task.await;

        match outcome {
            Ok(TransferOutcome::Verified { bytes, .. }) => {
                // a cancel that raced the last chunk wins over completion
                if control.state() == transfer::ControlState::Cancel {
                    transfer::cleanup_part(&part).await;
                    self.cancel_with_waiters(&id, &key, primary).await;
                    return;
                }
                if control.state() == transfer::ControlState::Pause {
                    self.pause_with_waiters(&id, &key, primary, bytes).await;
                    return;
                }

                self.set_verifying(&id, bytes).await;
                let _ = self.events.send(DownloadEvent::Verifying {
                    id: id.clone(),
                    host: validated.host.clone(),
                });
                if control.state() == transfer::ControlState::Cancel {
                    transfer::cleanup_part(&part).await;
                    self.cancel_with_waiters(&id, &key, primary).await;
                    return;
                }
                if control.state() == transfer::ControlState::Pause {
                    self.pause_with_waiters(&id, &key, primary, bytes).await;
                    return;
                }
                if let Err(error) = transfer::commit(
                    &validated,
                    &part,
                    self.cas.as_ref(),
                    self.config.link_policy,
                )
                .await
                {
                    self.fail_with_waiters(&id, &key, primary, &error).await;
                    return;
                }
                self.complete_with_waiters(&id, &key, primary, &validated, bytes)
                    .await;
            }
            Ok(TransferOutcome::Paused { bytes }) => {
                self.pause_with_waiters(&id, &key, primary, bytes).await;
            }
            Ok(TransferOutcome::Cancelled) => {
                transfer::cleanup_part(&part).await;
                self.cancel_with_waiters(&id, &key, primary).await;
            }
            Err(error) => {
                self.fail_with_waiters(&id, &key, primary, &error).await;
            }
        }
    }

    async fn consume_progress(
        &self,
        id: TaskId,
        host: String,
        total: Option<u64>,
        rx: &mut mpsc::Receiver<u64>,
    ) {
        let mut estimator = SpeedEstimator::with_default_window();
        let interval = self.config.progress_interval;
        let mut last_report = Instant::now()
            .checked_sub(interval)
            .unwrap_or_else(Instant::now);

        while let Some(bytes) = rx.recv().await {
            estimator.record(bytes);
            let speed = estimator.speed_bytes_per_sec();
            let eta = estimator.eta(total.unwrap_or(0));
            {
                let mut tasks = self.tasks.lock().await;
                if let Some(entry) = tasks.get_mut(&id) {
                    entry.downloaded = bytes;
                    entry.speed = speed;
                }
            }
            if last_report.elapsed() >= interval {
                last_report = Instant::now();
                if let Err(error) = persist::save_offset(&self.db, &id, bytes).await {
                    tracing::warn!(id = %id, %error, "could not persist the resume offset");
                }
                let _ = self.events.send(DownloadEvent::Progress {
                    id: id.clone(),
                    host: host.clone(),
                    downloaded_bytes: bytes,
                    total_bytes: total,
                    speed_bytes_per_sec: speed,
                    eta_seconds: eta.map(|eta| eta.as_secs()),
                });
            }
        }
    }

    async fn set_verifying(&self, id: &str, bytes: u64) {
        let mut tasks = self.tasks.lock().await;
        if let Some(entry) = tasks.get_mut(id)
            && entry.state == DownloadState::Active
        {
            entry.state = DownloadState::Verifying;
            entry.downloaded = bytes;
            let _ = entry.state_tx.send_replace(DownloadState::Verifying);
        }
    }

    async fn complete_with_waiters(
        self: &Arc<Self>,
        id: &str,
        key: &TransferKey,
        primary: bool,
        validated: &ValidatedTask,
        bytes: u64,
    ) {
        let waiters = if primary {
            self.take_group(key).await
        } else {
            Vec::new()
        };
        let completed = self.finish_completed(id, bytes).await;
        if completed {
            for waiter in waiters {
                self.materialize_waiter(&waiter, &validated.destination, validated.sha256.as_ref())
                    .await;
            }
        }
    }

    async fn fail_with_waiters(
        self: &Arc<Self>,
        id: &str,
        key: &TransferKey,
        primary: bool,
        error: &DownloadError,
    ) {
        let category = error.category();
        let message = error.to_string();
        let retryable = error.is_retryable();
        let waiters = if primary {
            self.take_group(key).await
        } else {
            Vec::new()
        };
        let failed = self.finish_failed(id, category, &message, retryable).await;
        if failed {
            for waiter in waiters {
                self.finish_failed(&waiter, category, &message, retryable)
                    .await;
            }
        }
    }

    async fn pause_with_waiters(
        self: &Arc<Self>,
        id: &str,
        key: &TransferKey,
        primary: bool,
        bytes: u64,
    ) {
        let waiters = if primary {
            self.take_group(key).await
        } else {
            Vec::new()
        };
        let paused = self.finish_paused(id, bytes).await;
        if paused {
            for waiter in waiters {
                self.finish_paused(&waiter, 0).await;
            }
        }
    }

    async fn cancel_with_waiters(self: &Arc<Self>, id: &str, key: &TransferKey, primary: bool) {
        let waiters = if primary {
            self.take_group(key).await
        } else {
            Vec::new()
        };
        let cancelled = self.finish_cancelled(id).await;
        if cancelled {
            for waiter in waiters {
                self.finish_cancelled(&waiter).await;
            }
        }
    }

    async fn materialize_waiter(
        &self,
        id: &str,
        source: &Path,
        sha256: Option<&launcher_utils::ContentHash>,
    ) {
        let (validated, destination, state) = {
            let tasks = self.tasks.lock().await;
            let Some(entry) = tasks.get(id) else {
                return;
            };
            if entry.state != DownloadState::Queued {
                return;
            }
            (
                entry.validated.clone(),
                entry.task.destination.clone(),
                entry.state,
            )
        };
        if state != DownloadState::Queued {
            return;
        }

        if destination != source {
            let copied = if let Some(hash) = sha256
                && let Some(cas) = self.cas.as_ref()
            {
                match cas
                    .link_into(hash, &destination, self.config.link_policy)
                    .await
                {
                    Ok(_) => Ok(()),
                    Err(_) => copy_file(source, &destination).await,
                }
            } else {
                copy_file(source, &destination).await
            };
            if let Err(error) = copied {
                self.finish_failed(id, ErrorCategory::Storage, &error.to_string(), false)
                    .await;
                return;
            }
        }

        match transfer::verify_path(&destination, &validated, validated.expected_size).await {
            Ok(true) => {
                let bytes = file_size(&destination).await.unwrap_or(0);
                self.finish_completed(id, bytes).await;
            }
            Ok(false) => {
                self.finish_failed(
                    id,
                    ErrorCategory::Integrity,
                    "deduplicated copy failed verification",
                    false,
                )
                .await;
            }
            Err(error) => {
                let category = error.category();
                self.finish_failed(id, category, &error.to_string(), error.is_retryable())
                    .await;
            }
        }
    }

    async fn take_group(&self, key: &TransferKey) -> Vec<TaskId> {
        self.groups
            .lock()
            .await
            .remove(key)
            .map(|group| group.waiters)
            .unwrap_or_default()
    }

    async fn existing_matches(&self, validated: &ValidatedTask) -> Result<bool, DownloadError> {
        if validated.sha1.is_none() && validated.sha256.is_none() {
            return Ok(false);
        }
        transfer::verify_path(&validated.destination, validated, validated.expected_size).await
    }

    async fn try_cas(&self, validated: &ValidatedTask) -> Option<u64> {
        let hash = validated.sha256.as_ref()?;
        let cas = self.cas.as_ref()?;
        match cas.contains(hash).await {
            Ok(true) => {}
            Ok(false) => return None,
            Err(error) => {
                tracing::debug!(%error, "CAS availability check failed");
                return None;
            }
        }
        if let Err(error) = cas
            .link_into(hash, &validated.destination, self.config.link_policy)
            .await
        {
            tracing::debug!(%error, "CAS link failed, downloading instead");
            return None;
        }
        file_size(&validated.destination).await
    }

    async fn persist_entry(&self, id: &str) -> Result<(), DownloadError> {
        let (task, state) = {
            let tasks = self.tasks.lock().await;
            let Some(entry) = tasks.get(id) else {
                return Ok(());
            };
            (entry.task.clone(), entry.persist_state())
        };
        persist::save(&self.db, &task, &state).await
    }

    async fn set_final(
        &self,
        id: &str,
        state: DownloadState,
        downloaded: Option<u64>,
        error: Option<String>,
    ) -> Option<Finished> {
        let (info, state_tx) = {
            let mut tasks = self.tasks.lock().await;
            let entry = tasks.get_mut(id)?;
            if entry.state.is_terminal() {
                return None;
            }
            entry.state = state;
            if let Some(bytes) = downloaded {
                entry.downloaded = bytes;
            }
            entry.error = error;
            entry.speed = 0.0;
            if state.is_terminal() {
                entry.completed_at = Some(now_unix());
            }
            let duration_ms = entry
                .started_at
                .map(|started| now_unix().saturating_sub(started) as u64 * 1_000)
                .unwrap_or(0);
            (
                Finished {
                    host: entry.validated.host.clone(),
                    destination: entry.task.destination.clone(),
                    session_id: entry.task.session_id.clone(),
                    bytes: entry.downloaded,
                    duration_ms,
                },
                entry.state_tx.clone(),
            )
        };

        if let Err(error) = self.persist_entry(id).await {
            tracing::warn!(id = %id, %error, "could not persist the final state");
        }
        if let Some(session_id) = &info.session_id
            && let Err(error) = persist::finalize_session(&self.db, session_id).await
        {
            tracing::warn!(id = %id, %error, "could not refresh the download session");
        }
        // wake `wait()` only after the row is durable
        let _ = state_tx.send_replace(state);
        Some(info)
    }

    async fn finish_completed(&self, id: &str, bytes: u64) -> bool {
        let Some(info) = self
            .set_final(id, DownloadState::Completed, Some(bytes), None)
            .await
        else {
            return false;
        };
        let _ = self.events.send(DownloadEvent::Completed {
            id: id.to_owned(),
            host: info.host,
            destination: info.destination,
            bytes: info.bytes,
            duration_ms: info.duration_ms,
        });
        true
    }

    async fn finish_failed(
        &self,
        id: &str,
        category: ErrorCategory,
        message: &str,
        retryable: bool,
    ) -> bool {
        let Some(info) = self
            .set_final(id, DownloadState::Failed, None, Some(message.to_owned()))
            .await
        else {
            return false;
        };
        let _ = self.events.send(DownloadEvent::Failed {
            id: id.to_owned(),
            host: info.host,
            category,
            message: message.to_owned(),
            retryable,
        });
        true
    }

    async fn finish_cancelled(&self, id: &str) -> bool {
        let Some(info) = self
            .set_final(id, DownloadState::Cancelled, None, None)
            .await
        else {
            return false;
        };
        let _ = self.events.send(DownloadEvent::Cancelled {
            id: id.to_owned(),
            host: info.host,
        });
        true
    }

    async fn finish_paused(&self, id: &str, bytes: u64) -> bool {
        let Some(info) = self
            .set_final(id, DownloadState::Paused, Some(bytes), None)
            .await
        else {
            return false;
        };
        let _ = self.events.send(DownloadEvent::Paused {
            id: id.to_owned(),
            host: info.host,
            downloaded_bytes: info.bytes,
        });
        true
    }

    async fn pause(&self, id: &str, cancel: bool) -> Result<(), DownloadError> {
        let _guard = self.enqueue_lock.lock().await;
        let (state, control, key, primary, destination) = {
            let tasks = self.tasks.lock().await;
            let entry = tasks
                .get(id)
                .ok_or_else(|| DownloadError::TaskNotFound { id: id.to_owned() })?;
            (
                entry.state,
                Arc::clone(&entry.control),
                entry.key.clone(),
                entry.primary,
                entry.task.destination.clone(),
            )
        };

        match state {
            DownloadState::Queued => {
                self.scheduler.remove(id);
                let waiters = if primary {
                    self.take_group(&key).await
                } else {
                    Vec::new()
                };
                if cancel {
                    if let Ok(part) = transfer::part_path(&destination) {
                        transfer::cleanup_part(&part).await;
                    }
                    self.finish_cancelled(id).await;
                    for waiter in waiters {
                        self.finish_cancelled(&waiter).await;
                    }
                } else {
                    self.finish_paused(id, 0).await;
                    for waiter in waiters {
                        self.finish_paused(&waiter, 0).await;
                    }
                }
                Ok(())
            }
            DownloadState::Active | DownloadState::Verifying => {
                if cancel {
                    control.cancel();
                } else {
                    control.pause();
                }
                Ok(())
            }
            DownloadState::Paused if cancel => {
                if let Ok(part) = transfer::part_path(&destination) {
                    transfer::cleanup_part(&part).await;
                }
                self.finish_cancelled(id).await;
                Ok(())
            }
            other => Err(DownloadError::InvalidState {
                id: id.to_owned(),
                state: other.as_str(),
            }),
        }
    }

    async fn requeue(&self, id: &str) -> Result<(), DownloadError> {
        let _guard = self.enqueue_lock.lock().await;
        let (task, validated, key) = {
            let mut tasks = self.tasks.lock().await;
            let entry = tasks
                .get_mut(id)
                .ok_or_else(|| DownloadError::TaskNotFound { id: id.to_owned() })?;
            if !matches!(
                entry.state,
                DownloadState::Paused | DownloadState::Failed | DownloadState::Cancelled
            ) {
                return Err(DownloadError::InvalidState {
                    id: id.to_owned(),
                    state: entry.state.as_str(),
                });
            }
            entry.state = DownloadState::Queued;
            entry.attempts = 0;
            entry.error = None;
            entry.control = Arc::new(TransferControl::new());
            entry.completed_at = None;
            let _ = entry.state_tx.send_replace(DownloadState::Queued);
            (
                entry.task.clone(),
                entry.validated.clone(),
                entry.key.clone(),
            )
        };

        self.persist_entry(id).await?;

        let primary = {
            let mut groups = self.groups.lock().await;
            match groups.get_mut(&key) {
                Some(group) if group.primary == id => true,
                Some(group) => {
                    if !group.waiters.iter().any(|waiter| waiter == id) {
                        group.waiters.push(id.to_owned());
                    }
                    false
                }
                None => {
                    groups.insert(
                        key.clone(),
                        Group {
                            primary: id.to_owned(),
                            waiters: Vec::new(),
                        },
                    );
                    true
                }
            }
        };
        {
            let mut tasks = self.tasks.lock().await;
            if let Some(entry) = tasks.get_mut(id) {
                entry.primary = primary;
            }
        }
        if primary {
            self.scheduler
                .enqueue(id.to_owned(), validated.host.clone(), task.priority);
        }
        let _ = self.events.send(DownloadEvent::Queued {
            id: id.to_owned(),
            host: validated.host,
            priority: task.priority,
        });
        Ok(())
    }

    async fn remove(&self, id: &str) -> Result<(), DownloadError> {
        let _guard = self.enqueue_lock.lock().await;
        let (destination, key, primary, state) = {
            let tasks = self.tasks.lock().await;
            let entry = tasks
                .get(id)
                .ok_or_else(|| DownloadError::TaskNotFound { id: id.to_owned() })?;
            (
                entry.task.destination.clone(),
                entry.key.clone(),
                entry.primary,
                entry.state,
            )
        };
        if state.is_active() {
            return Err(DownloadError::InvalidState {
                id: id.to_owned(),
                state: state.as_str(),
            });
        }

        self.scheduler.remove(id);
        let waiters = if primary {
            self.take_group(&key).await
        } else {
            Vec::new()
        };
        for waiter in waiters {
            self.finish_cancelled(&waiter).await;
        }

        self.tasks.lock().await.remove(id);
        self.db.download_tasks().delete(id).await?;
        if let Ok(part) = transfer::part_path(&destination) {
            transfer::cleanup_part(&part).await;
        }
        Ok(())
    }

    async fn recover(&self) -> Result<RecoveryReport, DownloadError> {
        let _guard = self.enqueue_lock.lock().await;
        // every `running` row belongs to a previous process: this manager is the
        // only writer for this database, and rows already in memory are skipped
        let stale_before = now_unix().saturating_add(1);
        let records = persist::load_resumable(&self.db, stale_before).await?;
        let mut report = RecoveryReport::default();

        for record in records {
            match self.recover_one(&record, &mut report).await {
                Ok(()) => {}
                Err(error) => {
                    tracing::warn!(id = %record.id, %error, "could not recover a download row");
                    if error.category() != ErrorCategory::InvalidInput {
                        continue;
                    }
                    report.dropped += 1;
                    if let Ok(part) = transfer::part_path(Path::new(&record.destination)) {
                        transfer::cleanup_part(&part).await;
                    }
                    let _ = self.db.download_tasks().delete(&record.id).await;
                }
            }
        }
        Ok(report)
    }

    async fn recover_one(
        &self,
        record: &DownloadTaskRecord,
        report: &mut RecoveryReport,
    ) -> Result<(), DownloadError> {
        if self.tasks.lock().await.contains_key(&record.id) {
            return Ok(());
        }
        let task = persist::task_from_record(record)?;
        let validated = task.validate()?;
        let key = transfer_key(&validated);
        let part = transfer::part_path(&validated.destination)?;

        if self.existing_matches(&validated).await? {
            let bytes = file_size(&validated.destination).await.unwrap_or(0);
            self.insert_recovered(&task, &validated, key, DownloadState::Completed, bytes)
                .await?;
            transfer::cleanup_part(&part).await;
            report.completed += 1;
            return Ok(());
        }

        let mut offset = transfer::part_len(&part).await?;
        if let Some(expected) = task.expected_size
            && offset > expected
        {
            transfer::cleanup_part(&part).await;
            offset = 0;
            report.truncated += 1;
        }

        if offset > 0 && task.expected_size == Some(offset) {
            if transfer::verify_path(&part, &validated, Some(offset)).await? {
                transfer::commit(
                    &validated,
                    &part,
                    self.cas.as_ref(),
                    self.config.link_policy,
                )
                .await?;
                self.insert_recovered(&task, &validated, key, DownloadState::Completed, offset)
                    .await?;
                report.completed += 1;
                return Ok(());
            }
            transfer::cleanup_part(&part).await;
            offset = 0;
            report.truncated += 1;
        }

        let paused = persist::state_from_db(record.state) == DownloadState::Paused;
        let primary = if paused {
            false
        } else {
            let mut groups = self.groups.lock().await;
            if let Some(group) = groups.get_mut(&key) {
                group.waiters.push(task.id.clone());
                false
            } else {
                groups.insert(
                    key.clone(),
                    Group {
                        primary: task.id.clone(),
                        waiters: Vec::new(),
                    },
                );
                true
            }
        };

        let attempts = u32::try_from(record.attempts).unwrap_or(0);
        let state = if paused {
            DownloadState::Paused
        } else {
            DownloadState::Queued
        };
        let (state_tx, _) = watch::channel(state);
        let entry = TaskEntry {
            task: task.clone(),
            validated: validated.clone(),
            key: key.clone(),
            state,
            downloaded: offset,
            total: task.expected_size,
            attempts,
            error: None,
            control: Arc::new(TransferControl::new()),
            state_tx,
            speed: 0.0,
            created_at: record.created_at,
            started_at: record.started_at,
            completed_at: None,
            primary,
        };
        persist::save(&self.db, &task, &entry.persist_state()).await?;
        self.tasks.lock().await.insert(task.id.clone(), entry);
        if primary {
            self.scheduler
                .enqueue(task.id.clone(), validated.host.clone(), task.priority);
        }
        let _ = self.events.send(DownloadEvent::Queued {
            id: task.id,
            host: validated.host,
            priority: task.priority,
        });
        report.requeued += 1;
        Ok(())
    }

    async fn insert_recovered(
        &self,
        task: &DownloadTask,
        validated: &ValidatedTask,
        key: TransferKey,
        state: DownloadState,
        bytes: u64,
    ) -> Result<(), DownloadError> {
        let now = now_unix();
        let (state_tx, _) = watch::channel(state);
        let entry = TaskEntry {
            task: task.clone(),
            validated: validated.clone(),
            key,
            state,
            downloaded: bytes,
            total: task.expected_size.or(Some(bytes)),
            attempts: 0,
            error: None,
            control: Arc::new(TransferControl::new()),
            state_tx,
            speed: 0.0,
            created_at: now,
            started_at: None,
            completed_at: Some(now),
            primary: false,
        };
        persist::save(&self.db, task, &entry.persist_state()).await?;
        if let Some(session_id) = &task.session_id {
            let _ = persist::finalize_session(&self.db, session_id).await;
        }
        self.tasks.lock().await.insert(task.id.clone(), entry);
        Ok(())
    }
}

fn nearest_existing(path: &Path) -> Option<PathBuf> {
    let mut current = Some(path);
    while let Some(candidate) = current {
        if candidate.as_os_str().is_empty() {
            return None;
        }
        if candidate.exists() {
            return Some(candidate.to_path_buf());
        }
        current = candidate.parent();
    }
    None
}

async fn file_size(path: &Path) -> Option<u64> {
    tokio::fs::metadata(path)
        .await
        .ok()
        .filter(|metadata| metadata.is_file())
        .map(|metadata| metadata.len())
}

async fn copy_file(source: &Path, destination: &Path) -> Result<(), DownloadError> {
    let source = source.to_path_buf();
    let target = destination.to_path_buf();
    tokio::task::spawn_blocking(move || launcher_utils::copy_atomic(&source, &target))
        .await
        .map_err(|error| DownloadError::Join(error.to_string()))?
        .map(|_| ())
        .map_err(DownloadError::from)
}
