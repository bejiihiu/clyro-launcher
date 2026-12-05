//! Game process supervision.
//!
//! One [`ProcessManager`] owns every running game of this launcher session.
//! Each launch gets a [`ProcessId`] (ours) and an OS pid, its own log file, a
//! bounded ring buffer of captured lines and, usually, a per-launch native
//! directory.
//!
//! Spawning never goes through a shell: the plan's `args` are passed as
//! separate `OsString` values. The inherited environment is cleared and only
//! the plan's curated variables are applied, so launcher secrets cannot leak
//! into the game's environment. Captured stdout/stderr lines are scrubbed with
//! the plan's [`AuthRedactionMap`] before they reach the ring buffer, an event
//! or the log file.
//!
//! Stop is two-stage: a graceful signal first, then a forced kill after the
//! configured grace period. On Windows the graceful path is `taskkill` without
//! `/F`; the JVM frequently ignores it, which is why the forced fallback is
//! part of normal operation rather than an error path. Both paths use
//! `taskkill /T` so the JVM and every helper it spawned go away together.
//! (A Windows Job Object with `KILL_ON_JOB_CLOSE` would be cleaner, but creating
//! one needs raw `HANDLE` FFI, and this crate is `#![forbid(unsafe_code)]`.)
//! On Unix the child is spawned as its own process-group leader and the signal
//! targets the group, so `java`'s children die with it.

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;

use launcher_core::InstanceId;
use launcher_utils::now_unix;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::{Notify, broadcast, mpsc};
use uuid::Uuid;

use crate::args::MAX_CAPTURED_LINE_CHARS;
use crate::auth::AuthRedactionMap;
use crate::error::LaunchError;
use crate::plan::LaunchPlan;

/// Windows `CREATE_NO_WINDOW`, keeps helper processes from flashing a console.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Read chunk size for captured output.
const READ_CHUNK: usize = 8 * 1024;

/// How long a forced kill is waited on before giving up.
const FORCE_KILL_WAIT: Duration = Duration::from_secs(5);

/// Stable id of one launch inside this process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ProcessId(Uuid);

impl ProcessId {
    /// Allocate a fresh id.
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }

    /// Raw UUID.
    pub const fn as_uuid(self) -> Uuid {
        self.0
    }
}

impl Default for ProcessId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for ProcessId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

/// Which pipe a captured line came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LogStream {
    /// Child stdout.
    Stdout,
    /// Child stderr.
    Stderr,
}

impl LogStream {
    /// Stable text form used in the log file.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }
}

impl std::fmt::Display for LogStream {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One redacted, captured line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    /// Source pipe.
    pub stream: LogStream,
    /// Redacted text without the trailing newline.
    pub text: String,
    /// Unix seconds when the line was captured.
    pub at: i64,
}

/// Lifecycle state of one launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessState {
    /// The child is alive (or the exit has not been observed yet).
    Running,
    /// The child exited.
    Exited {
        /// OS exit code, when the platform reported one.
        exit_code: Option<i32>,
        /// True when the exit code was zero.
        success: bool,
    },
}

impl ProcessState {
    /// True once the exit has been observed.
    pub fn is_exited(&self) -> bool {
        matches!(self, Self::Exited { .. })
    }
}

/// A public snapshot of one process record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessRecord {
    /// Launcher-side id.
    pub process_id: ProcessId,
    /// OS process id.
    pub os_pid: u32,
    /// Instance that owns the process.
    pub instance: InstanceId,
    /// Unix seconds when the child was spawned.
    pub started_at: i64,
    /// Per-launch log file.
    pub log_file: PathBuf,
    /// Current lifecycle state.
    pub state: ProcessState,
}

/// Event emitted by the manager.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchEvent {
    /// The child was spawned and registered.
    ProcessStarted {
        /// Launcher-side id.
        process_id: ProcessId,
        /// OS process id.
        os_pid: u32,
        /// Instance that owns the process.
        instance: InstanceId,
    },
    /// One redacted output line.
    Output {
        /// Launcher-side id.
        process_id: ProcessId,
        /// Source pipe.
        stream: LogStream,
        /// Redacted text.
        line: String,
    },
    /// The child exited and its pipes were drained.
    ProcessExited {
        /// Launcher-side id.
        process_id: ProcessId,
        /// OS process id.
        os_pid: u32,
        /// Exit code, when reported.
        exit_code: Option<i32>,
        /// True for a zero exit code.
        success: bool,
    },
    /// The per-launch native directory was removed after the exit.
    NativesCleaned {
        /// Launcher-side id.
        process_id: ProcessId,
        /// Directory that was removed.
        path: PathBuf,
        /// False when the removal failed and a later drop may retry.
        removed: bool,
    },
}

/// Consumer side of process events.
pub trait LaunchEventSink: Send + Sync {
    /// Publish one event. Implementations must not block the caller.
    fn publish(&self, event: LaunchEvent);
}

/// Broadcast-channel sink used by the API layer.
#[derive(Debug, Clone)]
pub struct BroadcastLaunchEvents {
    sender: broadcast::Sender<LaunchEvent>,
}

impl BroadcastLaunchEvents {
    /// Create a sink with room for `capacity` events per subscriber.
    pub fn new(capacity: usize) -> Self {
        let (sender, _receiver) = broadcast::channel(capacity.max(1));
        Self { sender }
    }

    /// Subscribe a consumer.
    pub fn subscribe(&self) -> broadcast::Receiver<LaunchEvent> {
        self.sender.subscribe()
    }
}

impl LaunchEventSink for BroadcastLaunchEvents {
    fn publish(&self, event: LaunchEvent) {
        // no subscribers is normal during shutdown
        let _ = self.sender.send(event);
    }
}

/// Sink for callers that only care about the registry and output snapshots.
#[derive(Debug, Default, Clone, Copy)]
pub struct NullLaunchEvents;

impl LaunchEventSink for NullLaunchEvents {
    fn publish(&self, _event: LaunchEvent) {}
}

/// Result of a stop/kill request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopOutcome {
    /// The process had already exited.
    AlreadyExited,
    /// The graceful signal was enough.
    Graceful,
    /// The process had to be force-killed.
    Killed,
}

/// Manager tuning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessManagerConfig {
    /// Maximum lines kept per process in memory.
    pub output_lines: usize,
    /// Time between the graceful signal and the forced kill.
    pub grace: Duration,
}

impl Default for ProcessManagerConfig {
    fn default() -> Self {
        Self {
            output_lines: crate::plan::DEFAULT_OUTPUT_LINES,
            grace: Duration::from_secs(10),
        }
    }
}

impl ProcessManagerConfig {
    fn validate(&self) -> Result<(), LaunchError> {
        if self.output_lines == 0 || self.output_lines > 1_000_000 {
            return Err(LaunchError::invalid_field(
                "process.outputLines",
                "must be between 1 and 1,000,000",
            ));
        }
        if self.grace.is_zero() {
            return Err(LaunchError::invalid_field(
                "process.grace",
                "must be greater than zero",
            ));
        }
        Ok(())
    }
}

struct Entry {
    record: Mutex<ProcessRecord>,
    output: Mutex<VecDeque<LogLine>>,
    exited: Notify,
}

impl Entry {
    fn state(&self) -> ProcessState {
        lock(&self.record).state.clone()
    }
}

struct Inner {
    events: Arc<dyn LaunchEventSink>,
    config: ProcessManagerConfig,
    registry: RwLock<BTreeMap<ProcessId, Arc<Entry>>>,
}

/// Owns every game process launched by this session.
#[derive(Clone)]
pub struct ProcessManager {
    inner: Arc<Inner>,
}

impl ProcessManager {
    /// Manager with the default configuration.
    pub fn new(events: Arc<dyn LaunchEventSink>) -> Self {
        Self {
            inner: Arc::new(Inner {
                events,
                config: ProcessManagerConfig::default(),
                registry: RwLock::new(BTreeMap::new()),
            }),
        }
    }

    /// Manager with explicit tuning.
    pub fn with_config(
        events: Arc<dyn LaunchEventSink>,
        config: ProcessManagerConfig,
    ) -> Result<Self, LaunchError> {
        config.validate()?;
        Ok(Self {
            inner: Arc::new(Inner {
                events,
                config,
                registry: RwLock::new(BTreeMap::new()),
            }),
        })
    }

    /// Spawn one planned launch.
    pub async fn spawn(&self, plan: &LaunchPlan) -> Result<ProcessId, LaunchError> {
        plan.validate()?;

        if let Some(parent) = plan.log_file.parent() {
            std::fs::create_dir_all(parent).map_err(|error| LaunchError::io(parent, error))?;
        }

        let process_id = ProcessId::new();
        let mut std_file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&plan.log_file)
            .map_err(|error| LaunchError::io(&plan.log_file, error))?;
        write_header(&mut std_file, plan, process_id)?;
        let file = tokio::fs::File::from_std(std_file);

        let (tx, rx) = mpsc::unbounded_channel::<LogLine>();
        let writer = tokio::spawn(write_log(file, rx));

        let mut command = Command::new(&plan.java);
        command.args(&plan.args);
        command.current_dir(&plan.cwd);
        command.env_clear();
        for (key, value) in &plan.env {
            command.env(key, value);
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW);
        // a new process group makes `kill -TERM/-KILL -<pid>` hit the whole tree
        #[cfg(unix)]
        command.process_group(0);

        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(source) => {
                drop(tx);
                let _ = writer.await;
                return Err(LaunchError::Spawn {
                    program: plan.java.clone(),
                    source,
                });
            }
        };
        let Some(os_pid) = child.id() else {
            // a child without an id cannot be tracked, so do not leave it running
            let _ = child.start_kill();
            drop(tx);
            let _ = writer.await;
            return Err(LaunchError::Internal {
                reason: "spawned child has no OS process id".to_owned(),
            });
        };

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let entry = Arc::new(Entry {
            record: Mutex::new(ProcessRecord {
                process_id,
                os_pid,
                instance: plan.instance.clone(),
                started_at: now_unix(),
                log_file: plan.log_file.clone(),
                state: ProcessState::Running,
            }),
            output: Mutex::new(VecDeque::with_capacity(
                self.inner.config.output_lines.min(1024),
            )),
            exited: Notify::new(),
        });

        write(&self.inner.registry).insert(process_id, Arc::clone(&entry));
        self.inner.events.publish(LaunchEvent::ProcessStarted {
            process_id,
            os_pid,
            instance: plan.instance.clone(),
        });

        let stdout_task = stdout.map(|stream| {
            spawn_reader(
                stream,
                LogStream::Stdout,
                process_id,
                plan.auth_redaction_map.clone(),
                Arc::clone(&entry),
                tx.clone(),
                Arc::clone(&self.inner),
            )
        });
        let stderr_task = stderr.map(|stream| {
            spawn_reader(
                stream,
                LogStream::Stderr,
                process_id,
                plan.auth_redaction_map.clone(),
                Arc::clone(&entry),
                tx.clone(),
                Arc::clone(&self.inner),
            )
        });
        drop(tx);

        let natives = plan.natives.clone();
        let events = Arc::clone(&self.inner.events);
        let instance = plan.instance.clone();
        tokio::spawn(async move {
            let (exit_code, success, wait_error) = match child.wait().await {
                Ok(status) => (status.code(), status.success(), None),
                Err(error) => (None, false, Some(error.to_string())),
            };

            if let Some(task) = stdout_task {
                let _ = task.await;
            }
            if let Some(task) = stderr_task {
                let _ = task.await;
            }
            let _ = writer.await;

            {
                let mut record = lock(&entry.record);
                record.state = ProcessState::Exited { exit_code, success };
            }
            entry.exited.notify_waiters();
            events.publish(LaunchEvent::ProcessExited {
                process_id,
                os_pid,
                exit_code,
                success,
            });

            if let Some(error) = wait_error {
                tracing::error!(
                    process_id = %process_id,
                    instance = %instance,
                    %error,
                    "waiting for the game process failed"
                );
            }

            if let Some(natives) = natives {
                let path = natives.path().to_path_buf();
                let removed = natives.cleanup().is_ok();
                if !removed {
                    tracing::warn!(
                        process_id = %process_id,
                        path = %path.display(),
                        "native directory cleanup failed; dropping the guard will retry"
                    );
                }
                events.publish(LaunchEvent::NativesCleaned {
                    process_id,
                    path,
                    removed,
                });
                // the guard is dropped here; its own cleanup is idempotent
            }
        });

        Ok(process_id)
    }

    /// Snapshot of one record.
    pub fn record(&self, id: ProcessId) -> Option<ProcessRecord> {
        read(&self.inner.registry)
            .get(&id)
            .map(|entry| lock(&entry.record).clone())
    }

    /// Captured output for one process, oldest first.
    pub fn output(&self, id: ProcessId) -> Option<Vec<LogLine>> {
        read(&self.inner.registry)
            .get(&id)
            .map(|entry| lock(&entry.output).iter().cloned().collect())
    }

    /// Every known record, ordered by id.
    pub fn records(&self) -> Vec<ProcessRecord> {
        read(&self.inner.registry)
            .values()
            .map(|entry| lock(&entry.record).clone())
            .collect()
    }

    /// Records whose child has not exited yet.
    pub fn running(&self) -> Vec<ProcessRecord> {
        self.records()
            .into_iter()
            .filter(|record| !record.state.is_exited())
            .collect()
    }

    /// Wait until the process exits, then return its final state.
    pub async fn wait(&self, id: ProcessId) -> Result<ProcessState, LaunchError> {
        let entry = self.entry(id)?;
        loop {
            let state = entry.state();
            if state.is_exited() {
                return Ok(state);
            }

            let notified = entry.exited.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let state = entry.state();
            if state.is_exited() {
                return Ok(state);
            }
            notified.await;
        }
    }

    /// Ask the process to stop, then force-kill it after the grace period.
    pub async fn stop(&self, id: ProcessId) -> Result<StopOutcome, LaunchError> {
        let entry = self.entry(id)?;
        if entry.state().is_exited() {
            return Ok(StopOutcome::AlreadyExited);
        }
        let pid = lock(&entry.record).os_pid;

        if let Err(error) = signal(pid, false).await {
            if entry.state().is_exited() {
                return Ok(StopOutcome::AlreadyExited);
            }
            // console children often reject WM_CLOSE; the forced path below
            // is the real fallback, so a failed polite signal is not fatal
            tracing::debug!(pid, %error, "graceful process signal failed");
        }

        match tokio::time::timeout(self.inner.config.grace, self.wait(id)).await {
            Ok(Ok(_)) => Ok(StopOutcome::Graceful),
            Ok(Err(error)) => Err(error),
            Err(_) => {
                signal(pid, true).await?;
                let _ = tokio::time::timeout(FORCE_KILL_WAIT, self.wait(id)).await;
                Ok(StopOutcome::Killed)
            }
        }
    }

    /// Force-kill immediately and wait briefly for the exit to be observed.
    pub async fn kill(&self, id: ProcessId) -> Result<StopOutcome, LaunchError> {
        let entry = self.entry(id)?;
        if entry.state().is_exited() {
            return Ok(StopOutcome::AlreadyExited);
        }
        let pid = lock(&entry.record).os_pid;
        signal(pid, true).await?;
        let _ = tokio::time::timeout(FORCE_KILL_WAIT, self.wait(id)).await;
        Ok(StopOutcome::Killed)
    }

    /// Stop every known process, one after another.
    pub async fn shutdown(&self) {
        let ids: Vec<ProcessId> = read(&self.inner.registry).keys().copied().collect();
        for id in ids {
            if let Err(error) = self.stop(id).await {
                tracing::warn!(process_id = %id, %error, "could not stop a game process");
            }
        }
    }

    fn entry(&self, id: ProcessId) -> Result<Arc<Entry>, LaunchError> {
        read(&self.inner.registry)
            .get(&id)
            .cloned()
            .ok_or_else(|| LaunchError::ProcessNotFound { id: id.to_string() })
    }
}

fn spawn_reader<R>(
    stream: R,
    kind: LogStream,
    process_id: ProcessId,
    redaction: AuthRedactionMap,
    entry: Arc<Entry>,
    tx: mpsc::UnboundedSender<LogLine>,
    inner: Arc<Inner>,
) -> tokio::task::JoinHandle<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let capacity = inner.config.output_lines;
        read_stream(
            stream,
            kind,
            process_id,
            redaction,
            entry,
            tx,
            inner.events.clone(),
            capacity,
        )
        .await;
    })
}

async fn read_stream<R>(
    mut stream: R,
    kind: LogStream,
    process_id: ProcessId,
    redaction: AuthRedactionMap,
    entry: Arc<Entry>,
    tx: mpsc::UnboundedSender<LogLine>,
    events: Arc<dyn LaunchEventSink>,
    capacity: usize,
) where
    R: AsyncRead + Unpin,
{
    let mut pending: Vec<u8> = Vec::new();
    let mut chunk = [0u8; READ_CHUNK];
    loop {
        let read = match stream.read(&mut chunk).await {
            Ok(read) => read,
            Err(error) => {
                tracing::warn!(
                    process_id = %process_id,
                    stream = kind.as_str(),
                    %error,
                    "reading game output failed"
                );
                break;
            }
        };
        if read == 0 {
            break;
        }
        pending.extend_from_slice(&chunk[..read]);

        while let Some(index) = pending.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = pending.drain(..=index).collect();
            publish_line(
                &line,
                kind,
                process_id,
                &redaction,
                &entry,
                &tx,
                events.as_ref(),
                capacity,
            );
        }
        if pending.len() > MAX_CAPTURED_LINE_CHARS * 4 {
            // a line without a newline is bounded: flush what we have with a
            // marker instead of growing memory with a hostile output stream
            let line = std::mem::take(&mut pending);
            publish_line(
                &line,
                kind,
                process_id,
                &redaction,
                &entry,
                &tx,
                events.as_ref(),
                capacity,
            );
            let marker = LogLine {
                stream: kind,
                text: "[line truncated: no newline]".to_owned(),
                at: now_unix(),
            };
            push_line(&entry, &marker, capacity);
            let _ = tx.send(marker.clone());
            events.publish(LaunchEvent::Output {
                process_id,
                stream: kind,
                line: marker.text,
            });
        }
    }

    if !pending.is_empty() {
        publish_line(
            &pending,
            kind,
            process_id,
            &redaction,
            &entry,
            &tx,
            events.as_ref(),
            capacity,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn publish_line(
    bytes: &[u8],
    kind: LogStream,
    process_id: ProcessId,
    redaction: &AuthRedactionMap,
    entry: &Arc<Entry>,
    tx: &mpsc::UnboundedSender<LogLine>,
    events: &dyn LaunchEventSink,
    capacity: usize,
) {
    let raw = String::from_utf8_lossy(bytes);
    let without_newline = raw.trim_end_matches(['\r', '\n']);
    let redacted = redaction.redact(without_newline);
    let text = truncate_line(redacted);
    let line = LogLine {
        stream: kind,
        text,
        at: now_unix(),
    };
    push_line(entry, &line, capacity);
    let _ = tx.send(line.clone());
    events.publish(LaunchEvent::Output {
        process_id,
        stream: kind,
        line: line.text,
    });
}

fn push_line(entry: &Arc<Entry>, line: &LogLine, capacity: usize) {
    let mut output = lock(&entry.output);
    output.push_back(line.clone());
    while output.len() > capacity {
        output.pop_front();
    }
}

fn truncate_line(text: String) -> String {
    if text.chars().count() <= MAX_CAPTURED_LINE_CHARS {
        return text;
    }
    let mut truncated: String = text.chars().take(MAX_CAPTURED_LINE_CHARS).collect();
    truncated.push_str("…[truncated]");
    truncated
}

async fn write_log(mut file: tokio::fs::File, mut rx: mpsc::UnboundedReceiver<LogLine>) {
    while let Some(line) = rx.recv().await {
        let text = format!("[{}] {}\n", line.stream, line.text);
        if let Err(error) = file.write_all(text.as_bytes()).await {
            tracing::warn!(%error, "writing the launch log failed");
            break;
        }
    }
    if let Err(error) = file.flush().await {
        tracing::warn!(%error, "flushing the launch log failed");
    }
}

fn write_header(
    file: &mut std::fs::File,
    plan: &LaunchPlan,
    process_id: ProcessId,
) -> Result<(), LaunchError> {
    use std::io::Write;

    let redact = |value: &str| plan.auth_redaction_map.redact(value);
    let header = format!(
        "# clyro-launcher launch log\n# process: {process_id}\n# instance: {}\n# version: {}\n# java: {}\n# cwd: {}\n# natives: {}\n",
        plan.instance,
        redact(&plan.version_name),
        redact(&plan.java.to_string_lossy()),
        redact(&plan.cwd.to_string_lossy()),
        redact(&plan.natives_dir.to_string_lossy()),
    );
    file.write_all(header.as_bytes())
        .map_err(|error| LaunchError::io(&plan.log_file, error))?;

    for argument in &plan.args {
        let value = redact(&argument.to_string_lossy());
        if let Err(error) = writeln!(file, "# argv: {value}") {
            return Err(LaunchError::io(&plan.log_file, error));
        }
    }
    file.write_all(b"# --- output ---\n")
        .map_err(|error| LaunchError::io(&plan.log_file, error))?;
    Ok(())
}

/// Send a graceful (`false`) or forced (`true`) signal to one OS process.
async fn signal(pid: u32, force: bool) -> Result<(), LaunchError> {
    if pid == 0 || pid == std::process::id() {
        return Err(LaunchError::ProcessSignal {
            pid,
            reason: "refusing to signal pid 0 or the launcher itself".to_owned(),
        });
    }
    signal_platform(pid, force).await
}

/// Absolute path to the system `taskkill.exe`.
///
/// Never fall back to a bare `taskkill` name: a PATH entry (the current
/// directory is searched first on Windows) must not be able to hijack a process
/// kill.
#[cfg(windows)]
pub(crate) fn resolved_taskkill() -> Result<PathBuf, LaunchError> {
    let root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let path = root.join("System32").join("taskkill.exe");
    if path.is_file() {
        Ok(path)
    } else {
        Err(LaunchError::Internal {
            reason: format!("system taskkill is missing at {}", path.display()),
        })
    }
}

#[cfg(windows)]
async fn signal_platform(pid: u32, force: bool) -> Result<(), LaunchError> {
    let taskkill = resolved_taskkill()?;
    let mut command = Command::new(taskkill);
    command.arg("/PID").arg(pid.to_string()).arg("/T");
    if force {
        command.arg("/F");
    }
    command
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let output = command
        .output()
        .await
        .map_err(|error| LaunchError::ProcessSignal {
            pid,
            reason: error.to_string(),
        })?;
    if output.status.success() {
        return Ok(());
    }
    Err(LaunchError::ProcessSignal {
        pid,
        reason: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
    })
}

#[cfg(unix)]
async fn signal_platform(pid: u32, force: bool) -> Result<(), LaunchError> {
    let flag = if force { "-KILL" } else { "-TERM" };
    // negative pid = the process group the child leads (see `process_group(0)`)
    let group = format!("-{pid}");
    let mut last = String::from("kill is not available");
    for program in ["kill", "/bin/kill", "/usr/bin/kill"] {
        let mut command = Command::new(program);
        command
            .arg(flag)
            .arg(&group)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        match command.output().await {
            Ok(output) if output.status.success() => return Ok(()),
            Ok(output) => {
                last = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(LaunchError::ProcessSignal {
                    pid,
                    reason: error.to_string(),
                });
            }
        }
    }
    Err(LaunchError::ProcessSignal { pid, reason: last })
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn read<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn write<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    use crate::classpath::{Classpath, ClasspathOs};
    use crate::natives::NativeGuard;
    use launcher_storage::NativeWorkspace;
    use secrecy::SecretString;

    struct CollectingSink {
        events: Mutex<Vec<LaunchEvent>>,
    }

    impl CollectingSink {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                events: Mutex::new(Vec::new()),
            })
        }

        fn events(&self) -> Vec<LaunchEvent> {
            lock(&self.events).clone()
        }
    }

    impl LaunchEventSink for CollectingSink {
        fn publish(&self, event: LaunchEvent) {
            lock(&self.events).push(event);
        }
    }

    fn instance() -> InstanceId {
        InstanceId::parse("survival").expect("instance")
    }

    #[cfg(windows)]
    fn shell() -> PathBuf {
        let raw = std::env::var_os("COMSPEC")
            .unwrap_or_else(|| OsString::from("C:\\Windows\\System32\\cmd.exe"));
        std::path::absolute(PathBuf::from(raw)).expect("absolute cmd")
    }

    #[cfg(unix)]
    fn shell() -> PathBuf {
        PathBuf::from("/bin/sh")
    }

    #[cfg(windows)]
    fn echo_args(text: &str) -> Vec<OsString> {
        vec![
            OsString::from("/c"),
            OsString::from("echo"),
            OsString::from(text),
        ]
    }

    #[cfg(unix)]
    fn echo_args(text: &str) -> Vec<OsString> {
        vec![OsString::from("-c"), OsString::from(format!("echo {text}"))]
    }

    fn plan(
        args: Vec<OsString>,
        natives: Option<NativeGuard>,
        redaction: AuthRedactionMap,
    ) -> (tempfile::TempDir, LaunchPlan) {
        let dir = tempfile::tempdir().expect("tempdir");
        let natives_dir = match &natives {
            Some(guard) => guard.path().to_path_buf(),
            None => dir.path().to_path_buf(),
        };
        let plan = LaunchPlan {
            instance: instance(),
            version_name: "1.21.1".to_owned(),
            main_class: String::new(),
            java: shell(),
            args,
            jvm_args: Vec::new(),
            game_args: Vec::new(),
            classpath: Classpath::from_paths(Vec::new(), ClasspathOs::current().separator())
                .expect("empty classpath"),
            cwd: dir.path().to_path_buf(),
            env: crate::plan::isolated_environment(&BTreeMap::new()),
            natives_dir,
            natives,
            log_file: dir.path().join("launch.log"),
            auth_redaction_map: redaction,
            assets_dir: dir.path().to_path_buf(),
            assets_index: None,
        };
        (dir, plan)
    }

    fn manager() -> (Arc<CollectingSink>, ProcessManager) {
        let sink = CollectingSink::new();
        let manager = ProcessManager::with_config(
            sink.clone(),
            ProcessManagerConfig {
                output_lines: 32,
                grace: Duration::from_millis(500),
            },
        )
        .expect("manager");
        (sink, manager)
    }

    #[tokio::test]
    async fn echo_process_captures_output_and_exit_code() {
        let (_dir, plan) = plan(echo_args("hello world"), None, AuthRedactionMap::default());
        let (sink, manager) = manager();
        let id = manager.spawn(&plan).await.expect("spawn");

        let state = manager.wait(id).await.expect("wait");
        assert_eq!(
            state,
            ProcessState::Exited {
                exit_code: Some(0),
                success: true
            }
        );

        let output = manager.output(id).expect("output");
        assert!(
            output
                .iter()
                .any(|line| line.stream == LogStream::Stdout && line.text.contains("hello world"))
        );
        let record = manager.record(id).expect("record");
        assert!(record.state.is_exited());

        let events = sink.events();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, LaunchEvent::ProcessStarted { .. }))
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, LaunchEvent::Output { .. }))
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, LaunchEvent::ProcessExited { success: true, .. }))
        );
    }

    #[tokio::test]
    async fn nonzero_exit_is_reported() {
        #[cfg(windows)]
        let args = vec![
            OsString::from("/c"),
            OsString::from("exit"),
            OsString::from("7"),
        ];
        #[cfg(unix)]
        let args = vec![OsString::from("-c"), OsString::from("exit 7")];

        let (_dir, plan) = plan(args, None, AuthRedactionMap::default());
        let (_sink, manager) = manager();
        let id = manager.spawn(&plan).await.expect("spawn");
        let state = manager.wait(id).await.expect("wait");
        assert_eq!(
            state,
            ProcessState::Exited {
                exit_code: Some(7),
                success: false
            }
        );
    }

    #[tokio::test]
    async fn stop_and_kill_end_long_running_processes() {
        #[cfg(windows)]
        let long = vec![
            OsString::from("/c"),
            OsString::from("ping"),
            OsString::from("-n"),
            OsString::from("30"),
            OsString::from("127.0.0.1"),
        ];
        #[cfg(unix)]
        let long = vec![OsString::from("-c"), OsString::from("sleep 30")];

        let (_dir, plan) = plan(long.clone(), None, AuthRedactionMap::default());
        let (_sink, manager) = manager();
        let first = manager.spawn(&plan).await.expect("spawn first");
        let second = manager.spawn(&plan).await.expect("spawn second");
        assert_eq!(manager.running().len(), 2);

        let outcome = manager.stop(first).await.expect("stop");
        assert!(matches!(
            outcome,
            StopOutcome::Graceful | StopOutcome::Killed
        ));
        assert!(manager.record(first).expect("record").state.is_exited());

        let outcome = manager.kill(second).await.expect("kill");
        assert_eq!(outcome, StopOutcome::Killed);
        assert!(manager.record(second).expect("record").state.is_exited());
    }

    #[tokio::test]
    async fn two_concurrent_processes_have_separate_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first_natives = NativeGuard::from_workspace(
            NativeWorkspace::create(dir.path().join("natives"), &instance(), "first")
                .expect("first natives"),
        );
        let second_natives = NativeGuard::from_workspace(
            NativeWorkspace::create(dir.path().join("natives"), &instance(), "second")
                .expect("second natives"),
        );
        assert_ne!(first_natives.path(), second_natives.path());

        #[cfg(windows)]
        let long = vec![
            OsString::from("/c"),
            OsString::from("ping"),
            OsString::from("-n"),
            OsString::from("30"),
            OsString::from("127.0.0.1"),
        ];
        #[cfg(unix)]
        let long = vec![OsString::from("-c"), OsString::from("sleep 30")];

        let (_dir_one, plan_one) = plan(
            long.clone(),
            Some(first_natives.clone()),
            AuthRedactionMap::default(),
        );
        let (_dir_two, plan_two) = plan(
            long,
            Some(second_natives.clone()),
            AuthRedactionMap::default(),
        );
        let (_sink, manager) = manager();
        let _first = manager.spawn(&plan_one).await.expect("first");
        let _second = manager.spawn(&plan_two).await.expect("second");

        let running = manager.running();
        assert_eq!(running.len(), 2);
        let records = manager.records();
        assert_ne!(records[0].os_pid, records[1].os_pid);
        assert_ne!(records[0].log_file, records[1].log_file);

        manager.shutdown().await;
        assert!(manager.running().is_empty());
    }

    #[tokio::test]
    async fn native_directory_is_removed_on_exit_even_while_plan_lives() {
        let dir = tempfile::tempdir().expect("tempdir");
        let guard = NativeGuard::from_workspace(
            NativeWorkspace::create(dir.path().join("natives"), &instance(), "launch")
                .expect("natives"),
        );
        let path = guard.path().to_path_buf();
        let (_dir, plan) = plan(echo_args("bye"), Some(guard), AuthRedactionMap::default());
        let (_sink, manager) = manager();
        let id = manager.spawn(&plan).await.expect("spawn");
        manager.wait(id).await.expect("wait");

        assert!(!path.exists(), "native directory should be gone");
        let events = _sink.events();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, LaunchEvent::NativesCleaned { removed: true, .. }))
        );
    }

    #[tokio::test]
    async fn tokens_are_redacted_in_output_events_and_log_file() {
        let token = "secret-token-12345";
        let redaction = AuthRedactionMap::new([SecretString::from(token)]);
        let (_dir, plan) = plan(echo_args(&format!("visible {token} tail")), None, redaction);
        let (sink, manager) = manager();
        let id = manager.spawn(&plan).await.expect("spawn");
        manager.wait(id).await.expect("wait");

        let output = manager.output(id).expect("output");
        assert!(output.iter().all(|line| !line.text.contains(token)));
        assert!(output.iter().any(|line| line.text.contains("***")));

        let events = sink.events();
        for event in &events {
            if let LaunchEvent::Output { line, .. } = event {
                assert!(!line.contains(token), "event leaked the token");
            }
        }

        let log = std::fs::read_to_string(&plan.log_file).expect("log");
        assert!(!log.contains(token), "log leaked the token");
        assert!(log.contains("***"));
    }

    #[tokio::test]
    async fn arguments_with_spaces_stay_one_argument() {
        #[cfg(windows)]
        {
            let dir = tempfile::tempdir().expect("tempdir");
            let script = dir.path().join("echo-args.bat");
            std::fs::write(&script, "@echo off\r\necho [%~1] [%~2]\r\n").expect("script");
            let args = vec![
                OsString::from("/c"),
                script.into_os_string(),
                OsString::from("a b"),
            ];
            let (_dir, plan) = plan(args, None, AuthRedactionMap::default());
            let (_sink, manager) = manager();
            let id = manager.spawn(&plan).await.expect("spawn");
            manager.wait(id).await.expect("wait");
            let output = manager.output(id).expect("output");
            let text = output
                .iter()
                .map(|line| line.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(text.contains("[a b] []"), "output was: {text}");
        }

        #[cfg(unix)]
        {
            let args = vec![
                OsString::from("-c"),
                OsString::from("echo \"[$1] [$2]\""),
                OsString::from("sh"),
                OsString::from("a b"),
            ];
            let (_dir, plan) = plan(args, None, AuthRedactionMap::default());
            let (_sink, manager) = manager();
            let id = manager.spawn(&plan).await.expect("spawn");
            manager.wait(id).await.expect("wait");
            let output = manager.output(id).expect("output");
            let text = output
                .iter()
                .map(|line| line.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(text.contains("[a b] []"), "output was: {text}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn taskkill_is_resolved_to_an_absolute_system_path() {
        let path = resolved_taskkill().expect("system taskkill");
        assert!(path.is_absolute(), "{}", path.display());
        assert_eq!(
            path.file_name().and_then(|name| name.to_str()),
            Some("taskkill.exe")
        );
        assert!(path.is_file(), "{}", path.display());
    }

    #[tokio::test]
    async fn missing_process_is_typed() {
        let (_sink, manager) = manager();
        let error = manager.wait(ProcessId::new()).await.expect_err("missing");
        assert!(matches!(error, LaunchError::ProcessNotFound { .. }));
    }
}
