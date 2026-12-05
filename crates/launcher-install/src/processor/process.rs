//! The process seam and the production OS implementation.
//!
//! [`ProcessRunner`] is the only thing that actually starts a JVM. Tests inject a
//! scripted runner; production uses [`SystemProcessRunner`], which builds a
//! `tokio::process::Command` from an argument vector. There is no shell anywhere:
//! no `cmd /c`, no `sh -c`, no string concatenation.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::events::CancelToken;

use super::error::ProcessorError;

/// Windows `CREATE_NO_WINDOW`, keeps the JVM and the kill helper from flashing a console.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// One bounded, redacted stream capture.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcessText {
    /// Lossy UTF-8 text, already redacted.
    pub text: String,
    /// True when bytes were dropped because the capture cap was reached.
    pub truncated: bool,
}

impl ProcessText {
    /// Build from raw bytes with a cap.
    fn from_bytes(bytes: Vec<u8>, truncated: bool) -> Self {
        let text = redact_text(&String::from_utf8_lossy(&bytes));
        Self { text, truncated }
    }
}

/// Everything one process needs. Arguments are typed, never a command line.
#[derive(Debug, Clone)]
pub struct ProcessRequest {
    /// Position in the installer's processor array.
    pub processor: usize,
    /// Java executable.
    pub program: PathBuf,
    /// JVM options, `-cp`, classpath, main class and processor arguments, in order.
    pub args: Vec<OsString>,
    /// Working directory (already validated to be under staging).
    pub working_dir: PathBuf,
    /// Full environment; the production runner clears the inherited one.
    pub env: BTreeMap<OsString, OsString>,
    /// Wall-clock limit.
    pub timeout: Duration,
    /// Maximum bytes kept from each stream.
    pub max_output_bytes: usize,
    /// Cancellation shared with the installation engine.
    pub cancel: CancelToken,
}

/// Result of one process run.
#[derive(Debug, Clone)]
pub struct ProcessOutcome {
    /// Exit code, when the platform reports one.
    pub exit_code: Option<i32>,
    /// The runtime limit expired and the process was killed.
    pub timed_out: bool,
    /// Cancellation was requested and the process was killed.
    pub cancelled: bool,
    /// How long the process lived.
    pub duration: Duration,
    /// Captured stdout.
    pub stdout: ProcessText,
    /// Captured stderr.
    pub stderr: ProcessText,
}

/// Spawns and waits for a process.
///
/// Implementations must kill the process on timeout or cancellation and must
/// keep reading both pipes while bounding memory. They must not add a shell.
#[async_trait]
pub trait ProcessRunner: Send + Sync {
    /// Run one request to completion.
    async fn run(&self, request: ProcessRequest) -> Result<ProcessOutcome, ProcessorError>;
}

/// Production runner backed by `tokio::process`.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemProcessRunner;

#[async_trait]
impl ProcessRunner for SystemProcessRunner {
    async fn run(&self, request: ProcessRequest) -> Result<ProcessOutcome, ProcessorError> {
        let started = Instant::now();
        let mut command = Command::new(&request.program);
        command
            .args(&request.args)
            .env_clear()
            .envs(request.env.clone())
            .current_dir(&request.working_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW);
        // own process group so `kill -KILL -<pid>` reaches the installer's children
        #[cfg(unix)]
        command.process_group(0);

        let mut child = command.spawn().map_err(|error| ProcessorError::Spawn {
            processor: request.processor,
            message: error.to_string(),
        })?;

        let stdout = child.stdout.take().ok_or_else(|| ProcessorError::Spawn {
            processor: request.processor,
            message: "stdout pipe was not created".to_owned(),
        })?;
        let stderr = child.stderr.take().ok_or_else(|| ProcessorError::Spawn {
            processor: request.processor,
            message: "stderr pipe was not created".to_owned(),
        })?;

        let limit = request.max_output_bytes;
        let stdout_task = tokio::spawn(read_bounded(stdout, limit));
        let stderr_task = tokio::spawn(read_bounded(stderr, limit));

        enum Wait {
            Exited(std::io::Result<std::process::ExitStatus>),
            TimedOut,
            Cancelled,
        }

        let wait = tokio::select! {
            status = child.wait() => Wait::Exited(status),
            () = tokio::time::sleep(request.timeout) => Wait::TimedOut,
            () = request.cancel.cancelled() => Wait::Cancelled,
        };

        let (exit_code, timed_out, cancelled) = match wait {
            Wait::Exited(Ok(status)) => (status.code(), false, false),
            Wait::Exited(Err(error)) => {
                return Err(ProcessorError::Spawn {
                    processor: request.processor,
                    message: error.to_string(),
                });
            }
            Wait::TimedOut => {
                kill_tree(&mut child).await;
                let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
                (None, true, false)
            }
            Wait::Cancelled => {
                kill_tree(&mut child).await;
                let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
                (None, false, true)
            }
        };

        let (stdout, stdout_truncated) = finish_capture(stdout_task).await;
        let (stderr, stderr_truncated) = finish_capture(stderr_task).await;

        Ok(ProcessOutcome {
            exit_code,
            timed_out,
            cancelled,
            duration: started.elapsed(),
            stdout: ProcessText::from_bytes(stdout, stdout_truncated),
            stderr: ProcessText::from_bytes(stderr, stderr_truncated),
        })
    }
}

/// Kill the process and every child it spawned.
///
/// Windows uses `taskkill /T /F` from an absolute `%SystemRoot%\System32` path so
/// a PATH entry cannot hijack the kill. Unix sends SIGKILL to the child's process
/// group (the child was spawned with `process_group(0)`). A Job Object with
/// `KILL_ON_JOB_CLOSE` would be tighter, but it needs raw handle FFI and this
/// crate forbids `unsafe`.
async fn kill_tree(child: &mut tokio::process::Child) {
    let Some(pid) = child.id() else {
        let _ = child.start_kill();
        return;
    };
    if !kill_process_tree(pid).await {
        let _ = child.start_kill();
    }
}

#[cfg(windows)]
async fn kill_process_tree(pid: u32) -> bool {
    let root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let taskkill = root.join("System32").join("taskkill.exe");
    if !taskkill.is_file() {
        return false;
    }
    let mut command = Command::new(taskkill);
    command
        .arg("/PID")
        .arg(pid.to_string())
        .arg("/T")
        .arg("/F")
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
        .status()
        .await
        .map(|status| status.success())
        .unwrap_or(false)
}

#[cfg(unix)]
async fn kill_process_tree(pid: u32) -> bool {
    let group = format!("-{pid}");
    for program in ["kill", "/bin/kill", "/usr/bin/kill"] {
        let mut command = Command::new(program);
        command
            .arg("-KILL")
            .arg(&group)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        match command.status().await {
            Ok(status) if status.success() => return true,
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return false,
        }
    }
    false
}

async fn read_bounded<R>(mut reader: R, limit: usize) -> (Vec<u8>, bool)
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut captured = Vec::new();
    let mut buffer = [0u8; 8192];
    let mut truncated = false;
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                if captured.len() < limit {
                    let room = limit - captured.len();
                    let take = read.min(room);
                    captured.extend_from_slice(&buffer[..take]);
                    if take < read {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
        }
    }
    (captured, truncated)
}

async fn finish_capture(mut handle: tokio::task::JoinHandle<(Vec<u8>, bool)>) -> (Vec<u8>, bool) {
    tokio::select! {
        result = &mut handle => result.unwrap_or_else(|_| (Vec::new(), true)),
        () = tokio::time::sleep(Duration::from_secs(2)) => {
            handle.abort();
            (Vec::new(), true)
        }
    }
}

/// Remove obvious secrets from captured output before it reaches a report or log.
pub fn redact_text(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let (body, newline) = match line.strip_suffix('\n') {
            Some(body) => (body, "\n"),
            None => (line, ""),
        };
        result.push_str(&redact_line(body));
        result.push_str(newline);
    }
    result
}

fn redact_line(line: &str) -> String {
    if let Some(position) = line.find('=') {
        let key = line[..position].trim().trim_start_matches('-');
        if is_sensitive_key(key) {
            let prefix = line[..position].trim_end();
            return format!("{prefix}=[redacted]");
        }
    }

    let lower = line.to_ascii_lowercase();
    if let Some(position) = lower.find("bearer ") {
        let start = position + "bearer ".len();
        let end = line[start..]
            .find(char::is_whitespace)
            .map_or(line.len(), |offset| start + offset);
        return format!("{}Bearer [redacted]{}", &line[..position], &line[end..]);
    }

    line.to_owned()
}

fn is_sensitive_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    [
        "token",
        "secret",
        "password",
        "passwd",
        "api_key",
        "apikey",
        "authorization",
        "auth_token",
        "access_token",
        "refresh_token",
    ]
    .iter()
    .any(|needle| key.contains(needle))
}
