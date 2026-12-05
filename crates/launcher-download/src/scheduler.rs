//! Priority dispatch with global and per-host concurrency.
//!
//! One dispatcher task owns the queue. It picks the highest-priority task whose
//! host still has a free slot, so a saturated host never parks a global slot
//! while another host could run. A strict priority order means background
//! prefetches only start when nothing critical/normal is waiting.
//!
//! Workers are plain tokio tasks: the dispatcher spawns one per picked task and
//! the task calls [`Scheduler::finish`] when its future completes.

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::task::DownloadPriority;

/// Concurrency limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedulerConfig {
    /// Transfers running at once across every host. Clamped to at least one.
    pub global_limit: usize,
    /// Transfers running at once for one host. Clamped to at least one.
    pub per_host_limit: usize,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            global_limit: 4,
            per_host_limit: 2,
        }
    }
}

impl SchedulerConfig {
    fn global(&self) -> usize {
        self.global_limit.max(1)
    }

    fn per_host(&self) -> usize {
        self.per_host_limit.max(1)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct QueueEntry {
    id: String,
    host: String,
    priority: DownloadPriority,
    seq: u64,
}

impl PartialOrd for QueueEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for QueueEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.priority
            .rank()
            .cmp(&other.priority.rank())
            .then_with(|| self.seq.cmp(&other.seq))
            .then_with(|| self.id.cmp(&other.id))
    }
}

#[derive(Debug, Default)]
struct Dispatch {
    queue: BTreeSet<QueueEntry>,
    hosts: HashMap<String, usize>,
    active: usize,
    seq: u64,
    shutdown: bool,
}

impl Dispatch {
    fn take_eligible(&mut self, per_host: usize) -> Option<QueueEntry> {
        let pick = self
            .queue
            .iter()
            .find(|entry| self.hosts.get(&entry.host).copied().unwrap_or(0) < per_host)
            .cloned()?;
        self.queue.remove(&pick);
        *self.hosts.entry(pick.host.clone()).or_insert(0) += 1;
        self.active += 1;
        Some(pick)
    }

    fn finish(&mut self, host: &str) {
        self.active = self.active.saturating_sub(1);
        if let Some(count) = self.hosts.get_mut(host) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.hosts.remove(host);
            }
        }
    }

    fn remove(&mut self, id: &str) -> bool {
        let entry = self.queue.iter().find(|entry| entry.id == id).cloned();
        match entry {
            Some(entry) => self.queue.remove(&entry),
            None => false,
        }
    }
}

type Job = Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// Dispatcher and its live counters.
pub(crate) struct Scheduler {
    dispatch: Arc<Mutex<Dispatch>>,
    notify: Arc<Notify>,
    config: Arc<Mutex<SchedulerConfig>>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl Scheduler {
    pub(crate) fn new(config: SchedulerConfig) -> Self {
        Self {
            dispatch: Arc::new(Mutex::new(Dispatch::default())),
            notify: Arc::new(Notify::new()),
            config: Arc::new(Mutex::new(config)),
            handle: Mutex::new(None),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Dispatch> {
        self.dispatch.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn config(&self) -> SchedulerConfig {
        *self.config.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Replace the limits. Running transfers keep their slot; the dispatcher
    /// simply sees the new cap on its next pass.
    pub(crate) fn update_config(&self, config: SchedulerConfig) {
        *self.config.lock().unwrap_or_else(PoisonError::into_inner) = config;
    }

    /// Wake the dispatcher after a config change so a raised limit starts work
    /// immediately instead of on the next 200 ms safety tick.
    pub(crate) fn wake(&self) {
        self.notify.notify_waiters();
        self.notify.notify_one();
    }

    pub(crate) fn enqueue(
        &self,
        id: impl Into<String>,
        host: impl Into<String>,
        priority: DownloadPriority,
    ) {
        let mut dispatch = self.lock();
        let seq = dispatch.seq;
        dispatch.seq = dispatch.seq.wrapping_add(1);
        dispatch.queue.insert(QueueEntry {
            id: id.into(),
            host: host.into(),
            priority,
            seq,
        });
        drop(dispatch);
        self.notify.notify_one();
    }

    pub(crate) fn remove(&self, id: &str) {
        self.lock().remove(id);
    }

    /// Spawn the dispatcher. Calling this twice is a no-op.
    pub(crate) fn start<F, Fut>(&self, run: F)
    where
        F: Fn(String) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let mut handle = self.handle.lock().unwrap_or_else(PoisonError::into_inner);
        if handle.is_some() {
            return;
        }

        let job: Job = Arc::new(move |id| Box::pin(run(id)));
        let dispatch = Arc::clone(&self.dispatch);
        let notify = Arc::clone(&self.notify);
        let config = Arc::clone(&self.config);

        *handle = Some(tokio::spawn(async move {
            loop {
                let limits = *config.lock().unwrap_or_else(PoisonError::into_inner);
                let next = {
                    let mut state = dispatch.lock().unwrap_or_else(PoisonError::into_inner);
                    if state.shutdown {
                        break;
                    }
                    if state.active >= limits.global() {
                        None
                    } else {
                        state.take_eligible(limits.per_host())
                    }
                };

                match next {
                    Some(entry) => {
                        let state = Arc::clone(&dispatch);
                        let notify_done = Arc::clone(&notify);
                        let job = Arc::clone(&job);
                        let host = entry.host.clone();
                        let id = entry.id.clone();
                        tokio::spawn(async move {
                            job(id).await;
                            state
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .finish(&host);
                            notify_done.notify_one();
                        });
                    }
                    None => {
                        // the timeout is a belt-and-braces wakeup: notify_one can
                        // coalesce when several transfers finish together
                        tokio::select! {
                            () = notify.notified() => {}
                            () = tokio::time::sleep(Duration::from_millis(200)) => {}
                        }
                    }
                }
            }
        }));
    }

    /// Stop accepting work. Running transfers are left to finish on their own.
    pub(crate) fn shutdown(&self) {
        let mut dispatch = self.lock();
        dispatch.shutdown = true;
        dispatch.queue.clear();
        drop(dispatch);
        self.notify.notify_waiters();
        if let Some(handle) = self
            .handle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            handle.abort();
        }
    }
}

impl Drop for Scheduler {
    fn drop(&mut self) {
        let mut dispatch = self.lock();
        dispatch.shutdown = true;
        drop(dispatch);
        self.notify.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, host: &str, priority: DownloadPriority, seq: u64) -> QueueEntry {
        QueueEntry {
            id: id.to_owned(),
            host: host.to_owned(),
            priority,
            seq,
        }
    }

    #[test]
    fn priority_then_sequence_ordering() {
        let mut queue = BTreeSet::new();
        queue.insert(entry("background", "a", DownloadPriority::Background, 0));
        queue.insert(entry("normal-2", "a", DownloadPriority::Normal, 2));
        queue.insert(entry("critical", "a", DownloadPriority::Critical, 5));
        queue.insert(entry("normal-1", "a", DownloadPriority::Normal, 1));

        let order: Vec<_> = queue.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(order, ["critical", "normal-1", "normal-2", "background"]);
    }

    #[test]
    fn saturated_host_is_skipped_for_a_free_one() {
        let mut dispatch = Dispatch::default();
        dispatch
            .queue
            .insert(entry("a1", "a", DownloadPriority::Critical, 0));
        dispatch
            .queue
            .insert(entry("b1", "b", DownloadPriority::Normal, 1));
        dispatch
            .queue
            .insert(entry("a2", "a", DownloadPriority::Normal, 2));

        let first = dispatch.take_eligible(1).expect("first");
        assert_eq!(first.id, "a1");
        let second = dispatch.take_eligible(1).expect("second");
        assert_eq!(second.id, "b1");
        assert!(dispatch.take_eligible(1).is_none());
        dispatch.finish("a");
        assert_eq!(dispatch.take_eligible(1).expect("third").id, "a2");
    }

    #[test]
    fn removal_is_idempotent() {
        let mut dispatch = Dispatch::default();
        dispatch
            .queue
            .insert(entry("a", "h", DownloadPriority::Normal, 0));
        assert!(dispatch.remove("a"));
        assert!(!dispatch.remove("a"));
    }
}
