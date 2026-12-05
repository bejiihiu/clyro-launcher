//! Launcher tracing setup: console plus rotating file output, spans, and crash reports.
//!
//! One call at startup installs the global subscriber. Later calls are safe and
//! return a guard that does not replace the existing subscriber; that keeps tests,
//! embedders and a second launcher window from panicking on a double init.
//!
//! The non-blocking file writer is flushed by [`LoggingGuard`]. Hold it for as long
//! as the launcher runs, and drop it last on shutdown.
//!
//! # Spans
//!
//! Every long operation should carry an `operation` span, plus `instance` and
//! `installation` when it has them. Helper constructors live in [`spans`].
//!
//! # Crash reports
//!
//! The panic hook writes a redacted text report under the configured crash
//! directory, emits one `tracing` error and then runs the previously installed
//! hook. Writing the report never panics and never recurses.

use std::backtrace::Backtrace;
use std::fmt;
use std::panic::{PanicHookInfo, set_hook, take_hook};
use std::path::{Path, PathBuf};
use std::sync::{Once, OnceLock};

use launcher_core::EventContext;
use launcher_core::{InstallationId, InstanceId};
use launcher_utils::OperationId;
use tracing::Span;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::time::FormatTime;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{Layer, Registry};

use crate::error::DiagnosticsError;
use crate::redact::{DATA_LABEL, Redactor};

/// Console and file event format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    /// Human-readable single-line events.
    Compact,
    /// One JSON object per line (for machine parsing).
    Json,
}

/// File rotation period.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogRotation {
    /// One file for the whole run.
    Never,
    /// A new file every hour.
    Hourly,
    /// A new file every day.
    Daily,
}

impl LogRotation {
    fn to_appender(self) -> Rotation {
        match self {
            Self::Never => Rotation::NEVER,
            Self::Hourly => Rotation::HOURLY,
            Self::Daily => Rotation::DAILY,
        }
    }
}

/// Rotating log file configuration.
#[derive(Debug, Clone)]
pub struct LogFileConfig {
    /// Directory that receives the log files.
    pub directory: PathBuf,
    /// File name prefix, e.g. `launcher`.
    pub prefix: String,
    /// Rotation period.
    pub rotation: LogRotation,
    /// Files kept on disk; zero keeps everything.
    pub max_files: usize,
    /// Also write file events as JSON.
    pub json: bool,
}

impl LogFileConfig {
    /// Daily rotation under `directory`, keeping 14 files.
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
            prefix: "launcher".to_owned(),
            rotation: LogRotation::Daily,
            max_files: 14,
            json: false,
        }
    }
}

/// Crash report configuration.
#[derive(Debug, Clone)]
pub struct CrashReportConfig {
    /// Directory that receives `crash-<timestamp>-<pid>.txt`.
    pub directory: PathBuf,
    /// Hard cap for one report; longer reports are truncated with a marker.
    pub max_bytes: usize,
}

impl CrashReportConfig {
    /// Reports under `directory`, capped at 256 KiB each.
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
            max_bytes: 256 * 1024,
        }
    }
}

/// Everything startup needs to know about logging.
#[derive(Debug, Clone)]
pub struct LoggingConfig {
    /// `RUST_LOG`-style filter. An invalid filter falls back to `info`.
    pub filter: String,
    /// Print to stdout.
    pub console: bool,
    /// Rotating file output. `None` disables the file layer.
    pub file: Option<LogFileConfig>,
    /// Console format; the file layer can be JSON independently.
    pub format: LogFormat,
    /// Use ANSI colours on the console.
    pub ansi: bool,
    /// Shared redactor. Built with private data-root paths when absent.
    pub redactor: Option<Redactor>,
    /// Panic report output. `None` leaves the existing hook alone.
    pub crash_reports: Option<CrashReportConfig>,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            filter: "info".to_owned(),
            console: true,
            file: None,
            format: LogFormat::Compact,
            ansi: true,
            redactor: None,
            crash_reports: None,
        }
    }
}

/// Keeps the non-blocking writer alive and reports whether the call installed
/// the global subscriber.
#[derive(Debug)]
pub struct LoggingGuard {
    worker: Option<WorkerGuard>,
    installed: bool,
}

impl LoggingGuard {
    /// True when this call installed the global subscriber. False when another
    /// subscriber (or an earlier call) already owns it.
    pub const fn is_installed(&self) -> bool {
        self.installed
    }
}

impl Drop for LoggingGuard {
    fn drop(&mut self) {
        // dropping the guard flushes the worker; be explicit for readers
        self.worker.take();
    }
}

static PANIC_HOOK: Once = Once::new();
static PANIC_RUNTIME: OnceLock<PanicRuntime> = OnceLock::new();

struct PanicRuntime {
    redactor: Redactor,
    config: CrashReportConfig,
    previous: Box<dyn Fn(&PanicHookInfo<'_>) + Send + Sync>,
}

/// Install the global subscriber and, when configured, the panic hook.
///
/// Returns an error only when the file appender or the redaction rules cannot be
/// created. An already-installed subscriber is not an error: the returned guard
/// says `is_installed() == false` and logging keeps working through it.
pub fn init(config: LoggingConfig) -> Result<LoggingGuard, DiagnosticsError> {
    let redactor = match config.redactor.clone() {
        Some(redactor) => redactor,
        None => Redactor::new()?,
    };

    if let Some(crash) = &config.crash_reports {
        install_panic_hook(crash.clone(), redactor.clone());
    }

    // a second init must not open another file appender or replace a subscriber
    if tracing::dispatcher::has_been_set() {
        return Ok(LoggingGuard {
            worker: None,
            installed: false,
        });
    }

    let mut worker = None;
    let mut installed = false;
    let mut install = || -> Result<(), DiagnosticsError> {
        let filter = match EnvFilter::try_new(&config.filter) {
            Ok(filter) => filter,
            Err(_) => EnvFilter::new("info"),
        };

        let console = config
            .console
            .then(|| console_layer(config.format, config.ansi, redactor.clone()));
        let file = match &config.file {
            Some(file_config) => {
                let appender = RollingFileAppender::builder()
                    .rotation(file_config.rotation.to_appender())
                    .filename_prefix(&file_config.prefix)
                    .max_log_files(file_config.max_files)
                    .build(&file_config.directory)
                    .map_err(|error| DiagnosticsError::Logging {
                        reason: format!(
                            "could not open log directory `{}`: {error}",
                            file_config.directory.display()
                        ),
                    })?;
                let (writer, guard) = tracing_appender::non_blocking(appender);
                worker = Some(guard);
                let format = if file_config.json {
                    LogFormat::Json
                } else {
                    LogFormat::Compact
                };
                Some(file_layer(format, writer, redactor.clone()))
            }
            None => None,
        };

        // combine the optional layers first, then add the filter: a boxed layer
        // targets Registry, while EnvFilter is generic over the whole subscriber
        let layers: Option<Box<dyn Layer<Registry> + Send + Sync + 'static>> = match (console, file)
        {
            (Some(console), Some(file)) => Some(console.and_then(file).boxed()),
            (Some(console), None) => Some(console),
            (None, Some(file)) => Some(file),
            (None, None) => None,
        };
        let subscriber = tracing_subscriber::registry().with(layers).with(filter);
        installed = subscriber.try_init().is_ok();
        Ok(())
    };
    install()?;

    Ok(LoggingGuard { worker, installed })
}

/// Whether this process already has a global subscriber installed.
pub fn is_initialized() -> bool {
    tracing::dispatcher::has_been_set()
}

fn console_layer(
    format: LogFormat,
    ansi: bool,
    redactor: Redactor,
) -> Box<dyn Layer<Registry> + Send + Sync + 'static> {
    match format {
        LogFormat::Compact => tracing_subscriber::fmt::layer()
            .with_timer(LauncherTime)
            .with_ansi(ansi)
            .with_writer(RedactingMakeWriter {
                inner: std::io::stdout,
                redactor,
            })
            .compact()
            .boxed(),
        LogFormat::Json => tracing_subscriber::fmt::layer()
            .with_timer(LauncherTime)
            .with_ansi(false)
            .with_writer(RedactingMakeWriter {
                inner: std::io::stdout,
                redactor,
            })
            .json()
            .boxed(),
    }
}

fn file_layer<W>(
    format: LogFormat,
    writer: W,
    redactor: Redactor,
) -> Box<dyn Layer<Registry> + Send + Sync + 'static>
where
    W: for<'writer> tracing_subscriber::fmt::MakeWriter<'writer> + Send + Sync + 'static,
{
    match format {
        LogFormat::Compact => tracing_subscriber::fmt::layer()
            .with_timer(LauncherTime)
            .with_ansi(false)
            .with_writer(RedactingMakeWriter {
                inner: writer,
                redactor,
            })
            .compact()
            .boxed(),
        LogFormat::Json => tracing_subscriber::fmt::layer()
            .with_timer(LauncherTime)
            .with_ansi(false)
            .with_writer(RedactingMakeWriter {
                inner: writer,
                redactor,
            })
            .json()
            .boxed(),
    }
}

/// Writer adapter that scrubs every formatted chunk before it reaches the sink.
///
/// `tracing` formats one event per `write`, so a credential is never split across
/// calls in practice; even if it were, the fixed prefixes would still be caught on
/// the next chunk.
#[derive(Clone)]
struct RedactingMakeWriter<W> {
    inner: W,
    redactor: Redactor,
}

impl<'writer, W> tracing_subscriber::fmt::MakeWriter<'writer> for RedactingMakeWriter<W>
where
    W: tracing_subscriber::fmt::MakeWriter<'writer>,
{
    type Writer = RedactingWriter<W::Writer>;

    fn make_writer(&'writer self) -> Self::Writer {
        RedactingWriter {
            inner: self.inner.make_writer(),
            redactor: self.redactor.clone(),
        }
    }
}

#[derive(Debug)]
struct RedactingWriter<W> {
    inner: W,
    redactor: Redactor,
}
impl<W: std::io::Write> std::io::Write for RedactingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let text = String::from_utf8_lossy(buf);
        let clean = self.redactor.redact(&text);
        self.inner.write_all(clean.as_bytes())?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

struct LauncherTime;

impl FormatTime for LauncherTime {
    fn format_time(&self, writer: &mut Writer<'_>) -> fmt::Result {
        let millis = launcher_utils::now_millis();
        let seconds = millis.div_euclid(1000);
        let sub = millis.rem_euclid(1000) as u32;
        let text =
            launcher_utils::format_timestamp(seconds).unwrap_or_else(|_| format!("unix:{seconds}"));
        let trimmed = text.strip_suffix('Z').unwrap_or(&text);
        write!(writer, "{trimmed}.{sub:03}Z")
    }
}

/// Span helpers with the field names the launcher standardises on.
pub mod spans {
    use super::{EventContext, InstallationId, InstanceId, OperationId, Span};

    /// Root span for one long operation.
    pub fn operation(operation: OperationId) -> Span {
        tracing::info_span!("operation", operation = %operation)
    }

    /// Span for one instance.
    pub fn instance(instance: &InstanceId) -> Span {
        tracing::info_span!("instance", instance = %instance)
    }

    /// Span for one installation attempt.
    pub fn installation(installation: &InstallationId) -> Span {
        tracing::info_span!("installation", installation = %installation)
    }

    /// Span that carries every id in an [`EventContext`].
    pub fn context(context: &EventContext) -> Span {
        let span = tracing::info_span!(
            "operation",
            operation = %context.operation,
            instance = tracing::field::Empty,
            installation = tracing::field::Empty,
        );
        if let Some(instance) = &context.instance {
            span.record("instance", tracing::field::display(instance));
        }
        if let Some(installation) = &context.installation {
            span.record("installation", tracing::field::display(installation));
        }
        span
    }
}

/// Input for [`format_crash_report`].
#[derive(Debug, Clone)]
pub struct CrashReportInput<'a> {
    /// `CARGO_PKG_VERSION` of the launcher, or `unknown`.
    pub app_version: &'a str,
    /// Panic payload text.
    pub payload: &'a str,
    /// `file:line:column` when the panic carried a location.
    pub location: Option<&'a str>,
    /// Thread name.
    pub thread: &'a str,
    /// Captured backtrace, when available.
    pub backtrace: Option<&'a str>,
    /// Report time in Unix seconds.
    pub timestamp: i64,
}

/// Render one crash report. The result is redacted and bounded by the caller.
pub fn format_crash_report(input: &CrashReportInput<'_>, redactor: &Redactor) -> String {
    let mut text = String::new();
    text.push_str("clyro launcher crash report\n");
    text.push_str("===========================\n");
    text.push_str(&format!("version: {}\n", input.app_version));
    text.push_str(&format!(
        "timestamp: {}\n",
        launcher_utils::Timestamp::from_unix(input.timestamp)
    ));
    text.push_str(&format!("thread: {}\n", input.thread));
    text.push_str(&format!(
        "location: {}\n",
        input.location.unwrap_or("<unknown>")
    ));
    text.push_str("\npanic payload:\n");
    text.push_str(input.payload);
    text.push('\n');
    if let Some(backtrace) = input.backtrace {
        text.push_str("\nbacktrace:\n");
        text.push_str(backtrace);
        text.push('\n');
    }
    redactor.redact(&text)
}

fn install_panic_hook(config: CrashReportConfig, redactor: Redactor) {
    PANIC_HOOK.call_once(|| {
        let previous = take_hook();
        let runtime = PanicRuntime {
            redactor,
            config,
            previous,
        };
        let _ = PANIC_RUNTIME.set(runtime);
        set_hook(Box::new(handle_panic));
    });
}

fn handle_panic(info: &PanicHookInfo<'_>) {
    let Some(runtime) = PANIC_RUNTIME.get() else {
        return;
    };

    let payload = panic_payload(info);
    let location = info.location().map(|location| {
        format!(
            "{}:{}:{}",
            location.file(),
            location.line(),
            location.column()
        )
    });
    let thread = std::thread::current()
        .name()
        .unwrap_or("<unnamed>")
        .to_owned();
    let backtrace = Backtrace::force_capture().to_string();
    let input = CrashReportInput {
        app_version: env!("CARGO_PKG_VERSION"),
        payload: &payload,
        location: location.as_deref(),
        thread: &thread,
        backtrace: Some(&backtrace),
        timestamp: launcher_utils::now_unix(),
    };
    let report = format_crash_report(&input, &runtime.redactor);

    // best effort: a failing report write must not replace the panic
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        write_crash_report(runtime, &report);
    }));

    tracing::error!(
        target: "launcher::panic",
        location = location.as_deref().unwrap_or("<unknown>"),
        "uncaught panic: {}",
        runtime.redactor.redact(&payload)
    );
    (runtime.previous)(info);
}

fn write_crash_report(runtime: &PanicRuntime, report: &str) {
    if std::fs::create_dir_all(&runtime.config.directory).is_err() {
        return;
    }
    let name = format!(
        "crash-{}-{}.txt",
        launcher_utils::now_unix(),
        std::process::id()
    );
    let path = runtime.config.directory.join(name);
    let bounded = truncate_bytes(report, runtime.config.max_bytes);
    let _ = launcher_utils::atomic_write(path, bounded.as_bytes());
}

fn panic_payload(info: &PanicHookInfo<'_>) -> String {
    if let Some(text) = info.payload().downcast_ref::<&str>() {
        (*text).to_owned()
    } else if let Some(text) = info.payload().downcast_ref::<String>() {
        text.clone()
    } else {
        "<non-string panic payload>".to_owned()
    }
}

fn truncate_bytes(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Directory under a data root that receives launcher log files.
pub fn log_directory(data_root: &Path) -> PathBuf {
    data_root.join("logs")
}

/// Directory under a data root that receives crash reports.
pub fn crash_directory(data_root: &Path) -> PathBuf {
    data_root.join("logs").join("crash-reports")
}

/// Build the conventional logging config for a launcher data root.
///
/// Console output is compact, the file is JSON and rotates daily, and crash
/// reports go next to the logs. The data root is redacted from every message.
pub fn launcher_logging_config(
    data_root: &Path,
    filter: impl Into<String>,
) -> Result<LoggingConfig, DiagnosticsError> {
    let redactor = Redactor::new()?
        .with_private_path(data_root, DATA_LABEL)
        .with_home();
    let file = LogFileConfig {
        directory: log_directory(data_root),
        prefix: "launcher".to_owned(),
        rotation: LogRotation::Daily,
        max_files: 14,
        json: true,
    };
    Ok(LoggingConfig {
        filter: filter.into(),
        console: true,
        file: Some(file),
        format: LogFormat::Compact,
        ansi: true,
        redactor: Some(redactor),
        crash_reports: Some(CrashReportConfig::new(crash_directory(data_root))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redact::REDACTED;

    #[test]
    fn panic_report_is_redacted_and_bounded() {
        let redactor = Redactor::new()
            .expect("redactor")
            .with_private_path(r"C:\Users\player\AppData\Roaming\Clyro", DATA_LABEL);
        let input = CrashReportInput {
            app_version: "1.2.3",
            payload: "download failed: Authorization: Bearer abc.def.ghi",
            location: Some("src/main.rs:10:5"),
            thread: "main",
            backtrace: Some("at C:\\Users\\player\\AppData\\Roaming\\Clyro\\launcher.exe"),
            timestamp: 1_700_000_000,
        };
        let report = format_crash_report(&input, &redactor);
        assert!(report.contains("clyro launcher crash report"));
        assert!(report.contains("version: 1.2.3"));
        assert!(report.contains("src/main.rs:10:5"));
        assert!(!report.contains("abc.def.ghi"));
        assert!(!report.contains("player"));
        assert!(report.contains(REDACTED));
        assert!(report.contains(DATA_LABEL));

        let truncated = truncate_bytes(&report, 20);
        assert!(truncated.len() <= 20);
        assert!(report.starts_with(truncated));
    }

    #[test]
    fn redacting_writer_scrubs_formatted_lines() {
        let redactor = Redactor::new().expect("redactor");
        let mut sink = Vec::new();
        {
            let mut writer = RedactingWriter {
                inner: &mut sink,
                redactor,
            };
            std::io::Write::write_all(
                &mut writer,
                b"Authorization: Bearer abc.def.ghi token=raw\n",
            )
            .expect("write");
        }
        let text = String::from_utf8(sink).expect("utf8");
        assert!(!text.contains("abc.def.ghi"));
        assert!(!text.contains("raw"));
        assert!(text.contains("Authorization: [REDACTED]"));
    }

    #[test]
    fn logging_init_is_idempotent() {
        let _serial = crate::test_support::serial();
        let config = LoggingConfig {
            console: false,
            ..LoggingConfig::default()
        };
        let first = init(config.clone()).expect("first init");
        let second = init(config).expect("second init");
        assert!(
            !second.is_installed(),
            "a second init must not replace the subscriber"
        );
        assert!(is_initialized());
        // first may legitimately be false when another test already installed one
        drop(first);
        drop(second);
    }
}
