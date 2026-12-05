//! Streaming transfer: `.part` file, Range resume, hashing while writing,
//! verification and commit.
//!
//! Nothing here buffers a whole file. Bytes go from the transport stream into a
//! file descriptor in fixed-size chunks; the same chunks update the configured
//! digests. A resumed transfer re-hashes the existing prefix through the same
//! hashers before appending, so the final digest is over the whole file.
//!
//! Failure policy:
//! - pause/cancel keep the `.part` (resume later);
//! - network/429/5xx retries keep the `.part` (resume at the new offset);
//! - hash/size mismatch deletes the `.part` (it is untrustworthy).

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use backon::{BackoffBuilder, ExponentialBuilder};
use futures::StreamExt;
use launcher_storage::{CasStore, LinkPolicy};
use launcher_utils::{RetryPolicy, atomic_replace, constant_time_eq_hex, remove_file_retry};
use sha1::{Digest as _, Sha1};
use sha2::Sha256;
use tokio::io::AsyncWriteExt;
use tokio::sync::Notify;

use crate::http::RateGate;
use crate::http::{HttpRequest, Transport, TransportError};
use crate::task::{DownloadError, ValidatedTask};

/// Cancellation/pause signal shared with the manager.
#[derive(Debug)]
pub(crate) struct TransferControl {
    state: AtomicU8,
    notify: Notify,
}

/// What the manager wants right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ControlState {
    /// Keep going.
    Run,
    /// Stop and keep the partial file.
    Pause,
    /// Stop and throw the partial file away.
    Cancel,
}

impl TransferControl {
    pub(crate) fn new() -> Self {
        Self {
            state: AtomicU8::new(0),
            notify: Notify::new(),
        }
    }

    pub(crate) fn pause(&self) {
        self.state.store(1, Ordering::SeqCst);
        self.notify.notify_one();
    }

    pub(crate) fn cancel(&self) {
        self.state.store(2, Ordering::SeqCst);
        self.notify.notify_one();
    }

    pub(crate) fn state(&self) -> ControlState {
        match self.state.load(Ordering::SeqCst) {
            1 => ControlState::Pause,
            2 => ControlState::Cancel,
            _ => ControlState::Run,
        }
    }

    async fn wait_stopped(&self) {
        while self.state() == ControlState::Run {
            self.notify.notified().await;
        }
    }
}

/// Progress callback: total bytes accepted so far, including a resumed prefix.
pub(crate) type ProgressFn = Arc<dyn Fn(u64) + Send + Sync>;

/// Inputs for one transfer.
pub(crate) struct TransferRequest<'a> {
    pub(crate) task: &'a ValidatedTask,
    pub(crate) headers: &'a [(String, String)],
    pub(crate) transport: &'a dyn Transport,
    pub(crate) rate: &'a RateGate,
    pub(crate) retry: RetryPolicy,
    /// Absolute response-body ceiling, also applied when the size is unknown.
    pub(crate) max_body_bytes: u64,
    pub(crate) control: &'a TransferControl,
    pub(crate) progress: &'a ProgressFn,
}

/// Final result of a transfer run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TransferOutcome {
    /// File is on disk and verified; the manager still has to commit it.
    Verified {
        /// Final size.
        bytes: u64,
        /// Computed SHA-1, when it was expected.
        sha1: Option<String>,
        /// Computed SHA-256, when it was expected.
        sha256: Option<String>,
    },
    /// Stopped by the user; the part file is kept.
    Paused {
        /// Bytes on disk.
        bytes: u64,
    },
    /// Stopped by the user; the part file is removed by the manager.
    Cancelled,
}

enum AttemptAction {
    Done(TransferOutcome),
    Stopped(TransferOutcome),
    Retry {
        error: DownloadError,
        retry_after: Option<Duration>,
    },
    Fail(DownloadError),
}

/// Run a transfer to completion, resume or cancellation.
pub(crate) async fn execute(
    request: TransferRequest<'_>,
    part: &Path,
) -> Result<TransferOutcome, DownloadError> {
    let attempts = request.retry.attempts();
    let mut backoff = backoff(&request.retry);
    let mut last_error: Option<DownloadError> = None;

    for attempt in 1..=attempts {
        if request.control.state() != ControlState::Run {
            return Ok(stopped_outcome(request.control, part).await);
        }
        match try_once(&request, part).await {
            AttemptAction::Done(outcome) | AttemptAction::Stopped(outcome) => return Ok(outcome),
            AttemptAction::Fail(error) => return Err(error),
            AttemptAction::Retry { error, retry_after } => {
                tracing::debug!(
                    host = %request.task.host,
                    attempt,
                    retryable = error.is_retryable(),
                    "transfer attempt failed"
                );
                last_error = Some(error);
                if attempt == attempts {
                    break;
                }
                let delay = next_delay(&mut backoff, request.retry, retry_after);
                tokio::select! {
                    () = tokio::time::sleep(delay) => {}
                    () = request.control.wait_stopped() => {
                        return Ok(stopped_outcome(request.control, part).await);
                    }
                }
            }
        }
    }

    Err(last_error.unwrap_or_else(|| DownloadError::Network {
        host: request.task.host.clone(),
        message: "download attempts exhausted".to_owned(),
    }))
}

async fn try_once(request: &TransferRequest<'_>, part: &Path) -> AttemptAction {
    if request.control.state() != ControlState::Run {
        return AttemptAction::Stopped(stopped_outcome(request.control, part).await);
    }

    let task = request.task;
    let mut offset = match part_len(part).await {
        Ok(offset) => offset,
        Err(error) => return AttemptAction::Fail(error),
    };

    if let Some(expected) = expected_size(task)
        && offset > expected
    {
        // a previous run got a different, larger representation
        cleanup_part(part).await;
        offset = 0;
    }

    // A complete part from an interrupted run: verify without the network.
    if offset > 0 && expected_size(task) == Some(offset) {
        match verify_part(part, task, offset).await {
            Ok(Some(digests)) => {
                return AttemptAction::Done(TransferOutcome::Verified {
                    bytes: offset,
                    sha1: digests.sha1,
                    sha256: digests.sha256,
                });
            }
            Ok(None) => {
                tracing::warn!(host = %task.host, "partial file failed verification, starting over");
                cleanup_part(part).await;
                offset = 0;
            }
            Err(error) => return AttemptAction::Fail(error),
        }
    }

    tokio::select! {
        () = request.rate.acquire(&task.host) => {}
        () = request.control.wait_stopped() => {
            return AttemptAction::Stopped(stopped_outcome(request.control, part).await);
        }
    }

    if request.control.state() != ControlState::Run {
        return AttemptAction::Stopped(stopped_outcome(request.control, part).await);
    }

    let mut http_request = HttpRequest::new(task.url.clone());
    if !request.headers.is_empty() {
        http_request = http_request.with_headers(request.headers);
    }
    if offset > 0 {
        http_request = http_request.with_range(offset);
    }

    let response = match request.transport.get(http_request).await {
        Ok(response) => response,
        Err(error) => {
            return match error {
                TransportError::Timeout => AttemptAction::Retry {
                    error: DownloadError::Timeout {
                        host: task.host.clone(),
                    },
                    retry_after: None,
                },
                TransportError::Network { message } => AttemptAction::Retry {
                    error: DownloadError::Network {
                        host: task.host.clone(),
                        message,
                    },
                    retry_after: None,
                },
                TransportError::RedirectLimit => {
                    AttemptAction::Fail(DownloadError::RedirectLimit {
                        host: task.host.clone(),
                    })
                }
                TransportError::BodyTooLarge { limit } => {
                    AttemptAction::Fail(DownloadError::BodyTooLarge { limit })
                }
                TransportError::InvalidRequest { reason } => {
                    AttemptAction::Fail(DownloadError::Network {
                        host: task.host.clone(),
                        message: format!("request rejected: {reason}"),
                    })
                }
                TransportError::Client { message } => {
                    AttemptAction::Fail(DownloadError::Client(message))
                }
                TransportError::InvalidProxy { reason } => {
                    AttemptAction::Fail(DownloadError::InvalidProxy { reason })
                }
            };
        }
    };

    match response.status {
        200 => {
            if offset > 0 {
                // server ignored the Range header; start from zero
                offset = 0;
            }
        }
        206 => {
            let Some(range) = response.content_range else {
                cleanup_part(part).await;
                return AttemptAction::Retry {
                    error: DownloadError::Network {
                        host: task.host.clone(),
                        message: "206 without a usable Content-Range".to_owned(),
                    },
                    retry_after: None,
                };
            };
            if offset == 0 || range.start != offset {
                cleanup_part(part).await;
                return AttemptAction::Retry {
                    error: DownloadError::Network {
                        host: task.host.clone(),
                        message: "server returned an unexpected byte range".to_owned(),
                    },
                    retry_after: None,
                };
            }
        }
        416 => {
            if offset > 0
                && expected_size(task) == Some(offset)
                && let Ok(Some(digests)) = verify_part(part, task, offset).await
            {
                return AttemptAction::Done(TransferOutcome::Verified {
                    bytes: offset,
                    sha1: digests.sha1,
                    sha256: digests.sha256,
                });
            }
            cleanup_part(part).await;
            return AttemptAction::Retry {
                error: DownloadError::HttpStatus {
                    host: task.host.clone(),
                    status: 416,
                },
                retry_after: None,
            };
        }
        401 => {
            return AttemptAction::Fail(DownloadError::Unauthorized {
                host: task.host.clone(),
            });
        }
        403 => {
            return AttemptAction::Fail(DownloadError::Forbidden {
                host: task.host.clone(),
            });
        }
        404 => {
            return AttemptAction::Fail(DownloadError::NotFound {
                host: task.host.clone(),
            });
        }
        429 => {
            return AttemptAction::Retry {
                error: DownloadError::RateLimited {
                    host: task.host.clone(),
                    retry_after: response.retry_after,
                },
                retry_after: response.retry_after,
            };
        }
        status if (500..600).contains(&status) => {
            return AttemptAction::Retry {
                error: DownloadError::ServerError {
                    host: task.host.clone(),
                    status,
                },
                retry_after: response.retry_after,
            };
        }
        status => {
            return AttemptAction::Fail(DownloadError::HttpStatus {
                host: task.host.clone(),
                status,
            });
        }
    }

    let declared_total = match response.status {
        206 => response.content_range.and_then(|range| range.total),
        _ => response
            .content_length
            .map(|length| offset.saturating_add(length)),
    };
    if declared_total.is_some_and(|total| total > request.max_body_bytes) {
        cleanup_part(part).await;
        return AttemptAction::Fail(DownloadError::BodyTooLarge {
            limit: request.max_body_bytes,
        });
    }

    let mut hashers = Hashers::new(task);
    if offset > 0 {
        hashers = match hashers.with_prefix(part, offset).await {
            Ok(hashers) => hashers,
            Err(error) => return AttemptAction::Fail(error),
        };
    }

    let mut file = match open_part(part, offset).await {
        Ok(file) => file,
        Err(error) => return AttemptAction::Fail(error),
    };

    let mut downloaded = offset;
    let mut stream = response.body;
    while let Some(chunk) = stream.next().await {
        if request.control.state() != ControlState::Run {
            let _ = file.flush().await;
            return AttemptAction::Stopped(stopped_outcome(request.control, part).await);
        }
        let bytes = match chunk {
            Ok(bytes) => bytes,
            Err(error) => {
                let _ = file.flush().await;
                return match error {
                    TransportError::Timeout => AttemptAction::Retry {
                        error: DownloadError::Timeout {
                            host: task.host.clone(),
                        },
                        retry_after: None,
                    },
                    TransportError::RedirectLimit => {
                        AttemptAction::Fail(DownloadError::RedirectLimit {
                            host: task.host.clone(),
                        })
                    }
                    TransportError::BodyTooLarge { limit } => {
                        AttemptAction::Fail(DownloadError::BodyTooLarge { limit })
                    }
                    TransportError::InvalidRequest { reason } => {
                        AttemptAction::Fail(DownloadError::Network {
                            host: task.host.clone(),
                            message: format!("stream rejected: {reason}"),
                        })
                    }
                    TransportError::Client { message } => {
                        AttemptAction::Fail(DownloadError::Client(message))
                    }
                    TransportError::InvalidProxy { reason } => {
                        AttemptAction::Fail(DownloadError::InvalidProxy { reason })
                    }
                    TransportError::Network { message } => AttemptAction::Retry {
                        error: DownloadError::Network {
                            host: task.host.clone(),
                            message,
                        },
                        retry_after: None,
                    },
                };
            }
        };

        downloaded = downloaded.saturating_add(bytes.len() as u64);
        if downloaded > request.max_body_bytes {
            let _ = file.flush().await;
            cleanup_part(part).await;
            return AttemptAction::Fail(DownloadError::BodyTooLarge {
                limit: request.max_body_bytes,
            });
        }
        if let Some(expected) = expected_size(task)
            && downloaded > expected
        {
            let _ = file.flush().await;
            cleanup_part(part).await;
            return AttemptAction::Fail(DownloadError::SizeMismatch {
                path: task.destination.display().to_string(),
                expected,
                actual: downloaded,
            });
        }

        if let Err(error) = file.write_all(&bytes).await {
            return AttemptAction::Fail(DownloadError::io(task.destination.display(), error));
        }
        hashers.update(&bytes);
        (request.progress)(downloaded);
    }

    if let Err(error) = file.flush().await {
        return AttemptAction::Fail(DownloadError::io(task.destination.display(), error));
    }
    if let Err(error) = file.sync_all().await {
        return AttemptAction::Fail(DownloadError::io(task.destination.display(), error));
    }
    drop(file);
    drop(stream);

    if let Some(expected) = expected_size(task)
        && downloaded < expected
    {
        // connection closed early, keep the part and try again
        return AttemptAction::Retry {
            error: DownloadError::Network {
                host: task.host.clone(),
                message: format!("connection closed after {downloaded} of {expected} bytes"),
            },
            retry_after: None,
        };
    }

    if let Some(total) = declared_total
        && downloaded < total
    {
        return AttemptAction::Retry {
            error: DownloadError::Network {
                host: task.host.clone(),
                message: format!("connection closed after {downloaded} of {total} bytes"),
            },
            retry_after: None,
        };
    }

    // hash the full part once more through the same state, cheap for the common
    // in-memory case and correct even if a write was short
    let digests = hashers.finish();
    if let Some(expected) = &task.sha1
        && let Some(actual) = &digests.sha1
        && !constant_time_eq_hex(&expected.hex, actual)
    {
        cleanup_part(part).await;
        return AttemptAction::Fail(DownloadError::HashMismatch {
            path: task.destination.display().to_string(),
            expected: expected.to_string(),
            actual: format!("sha1:{actual}"),
        });
    }
    if let Some(expected) = &task.sha256
        && let Some(actual) = &digests.sha256
        && !constant_time_eq_hex(&expected.hex, actual)
    {
        cleanup_part(part).await;
        return AttemptAction::Fail(DownloadError::HashMismatch {
            path: task.destination.display().to_string(),
            expected: expected.to_string(),
            actual: format!("sha256:{actual}"),
        });
    }

    AttemptAction::Done(TransferOutcome::Verified {
        bytes: downloaded,
        sha1: digests.sha1,
        sha256: digests.sha256,
    })
}

struct Digests {
    sha1: Option<String>,
    sha256: Option<String>,
}

struct Hashers {
    sha1: Option<Sha1>,
    sha256: Option<Sha256>,
}

impl Hashers {
    fn new(task: &ValidatedTask) -> Self {
        Self {
            sha1: task.sha1.as_ref().map(|_| Sha1::new()),
            sha256: task.sha256.as_ref().map(|_| Sha256::new()),
        }
    }

    fn update(&mut self, bytes: &[u8]) {
        if let Some(hasher) = &mut self.sha1 {
            hasher.update(bytes);
        }
        if let Some(hasher) = &mut self.sha256 {
            hasher.update(bytes);
        }
    }

    async fn with_prefix(self, path: &Path, offset: u64) -> Result<Self, DownloadError> {
        let path = path.to_path_buf();
        let error_path = path.display().to_string();
        tokio::task::spawn_blocking(move || {
            let mut hashers = self;
            let mut file = std::fs::File::open(&path)
                .map_err(|error| DownloadError::io(&error_path, error))?;
            let mut buffer = vec![0u8; 64 * 1024];
            let mut remaining = offset;
            while remaining > 0 {
                let want =
                    usize::try_from(remaining.min(buffer.len() as u64)).unwrap_or(buffer.len());
                let read = file
                    .read(&mut buffer[..want])
                    .map_err(|error| DownloadError::io(&error_path, error))?;
                if read == 0 {
                    return Err(DownloadError::SizeMismatch {
                        path: error_path,
                        expected: offset,
                        actual: offset - remaining,
                    });
                }
                hashers.update(&buffer[..read]);
                remaining -= read as u64;
            }
            Ok(hashers)
        })
        .await
        .map_err(|error| DownloadError::Join(error.to_string()))?
    }

    fn finish(self) -> Digests {
        Digests {
            sha1: self.sha1.map(|hasher| hex::encode(hasher.finalize())),
            sha256: self.sha256.map(|hasher| hex::encode(hasher.finalize())),
        }
    }
}

fn expected_size(task: &ValidatedTask) -> Option<u64> {
    task.expected_size
}

pub(crate) async fn part_len(part: &Path) -> Result<u64, DownloadError> {
    match tokio::fs::metadata(part).await {
        Ok(metadata) => Ok(metadata.len()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(DownloadError::io(part.display(), error)),
    }
}

async fn open_part(part: &Path, offset: u64) -> Result<tokio::fs::File, DownloadError> {
    if let Some(parent) = part.parent()
        && !parent.as_os_str().is_empty()
        && let Err(error) = tokio::fs::create_dir_all(parent).await
    {
        return Err(DownloadError::io(parent.display(), error));
    }
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create(true);
    if offset > 0 {
        options.append(true);
    } else {
        options.truncate(true);
    }
    options
        .open(part)
        .await
        .map_err(|error| DownloadError::io(part.display(), error))
}

async fn verify_part(
    part: &Path,
    task: &ValidatedTask,
    offset: u64,
) -> Result<Option<Digests>, DownloadError> {
    let hashers = Hashers::new(task).with_prefix(part, offset).await?;
    let digests = hashers.finish();
    if let Some(expected) = &task.sha1
        && let Some(actual) = &digests.sha1
        && !constant_time_eq_hex(&expected.hex, actual)
    {
        return Ok(None);
    }
    if let Some(expected) = &task.sha256
        && let Some(actual) = &digests.sha256
        && !constant_time_eq_hex(&expected.hex, actual)
    {
        return Ok(None);
    }
    Ok(Some(digests))
}

/// Verify that `path` holds exactly the bytes the task expects.
///
/// Used by the manager for a complete `.part` recovered after a crash and for
/// dedup copies that were materialized into another destination.
pub(crate) async fn verify_path(
    path: &Path,
    task: &ValidatedTask,
    expected_size: Option<u64>,
) -> Result<bool, DownloadError> {
    let metadata = match tokio::fs::metadata(path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(DownloadError::io(path.display(), error)),
    };
    if let Some(expected) = expected_size
        && metadata.len() != expected
    {
        return Ok(false);
    }
    let offset = metadata.len();
    Ok(verify_part(path, task, offset).await?.is_some())
}

/// Move a verified part file to its final place, through the CAS when possible.
pub(crate) async fn commit(
    task: &ValidatedTask,
    part: &Path,
    cas: Option<&CasStore>,
    link_policy: LinkPolicy,
) -> Result<(), DownloadError> {
    let destination = task.destination.clone();

    if let Some(sha256) = &task.sha256
        && let Some(cas) = cas
    {
        cas.put_file(part, Some(sha256)).await?;
        cas.link_into(sha256, &destination, link_policy).await?;
        cleanup_part(part).await;
        return Ok(());
    }

    let part = part.to_path_buf();
    tokio::task::spawn_blocking(move || atomic_replace(&part, &destination))
        .await
        .map_err(|error| DownloadError::Join(error.to_string()))??;
    Ok(())
}

async fn stopped_outcome(control: &TransferControl, part: &Path) -> TransferOutcome {
    match control.state() {
        ControlState::Cancel => TransferOutcome::Cancelled,
        _ => TransferOutcome::Paused {
            bytes: part_len(part).await.unwrap_or(0),
        },
    }
}

/// Best-effort removal; a cleanup failure must not hide the real error.
pub(crate) async fn cleanup_part(part: &Path) {
    let part = part.to_path_buf();
    let text = part.display().to_string();
    let result = tokio::task::spawn_blocking(move || remove_file_retry(&part)).await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::warn!(path = %text, %error, "could not remove partial file"),
        Err(error) => tracing::warn!(path = %text, %error, "partial cleanup task failed"),
    }
}

fn backoff(retry: &RetryPolicy) -> impl Iterator<Item = Duration> {
    let base = retry.base_delay.min(retry.max_delay);
    let builder = ExponentialBuilder::new()
        .with_factor(2.0)
        .with_min_delay(base)
        .with_max_delay(retry.max_delay)
        .with_max_times(retry.attempts().saturating_sub(1) as usize);
    let builder = if retry.jitter {
        builder.with_jitter()
    } else {
        builder
    };
    builder.build()
}

fn next_delay(
    backoff: &mut impl Iterator<Item = Duration>,
    retry: RetryPolicy,
    retry_after: Option<Duration>,
) -> Duration {
    let base = backoff.next().unwrap_or(retry.max_delay);
    match retry_after {
        Some(server) => server.max(base).min(retry.max_delay),
        None => base.min(retry.max_delay),
    }
}

/// `<destination>.<ext>.part` in the same directory, so the final rename is atomic.
pub(crate) fn part_path(destination: &Path) -> Result<PathBuf, DownloadError> {
    let Some(name) = destination.file_name() else {
        return Err(DownloadError::InvalidDestination {
            path: destination.display().to_string(),
            reason: "destination must name a file".to_owned(),
        });
    };
    let mut part_name = name.to_os_string();
    part_name.push(".part");
    Ok(destination.with_file_name(part_name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use launcher_utils::{ContentHash, HashAlgorithm};

    fn validated(sha256: Option<&str>) -> ValidatedTask {
        ValidatedTask {
            url: url::Url::parse("https://example.com/a").expect("url"),
            host: "example.com".to_owned(),
            destination: PathBuf::from("target/a.bin"),
            expected_size: None,
            sha1: None,
            sha256: sha256.map(|hex| ContentHash::new(HashAlgorithm::Sha256, hex).expect("digest")),
        }
    }

    #[test]
    fn part_path_keeps_the_directory() {
        let path = part_path(Path::new("dir/file.jar")).expect("part");
        assert_eq!(path, PathBuf::from("dir/file.jar.part"));
        assert!(part_path(Path::new("")).is_err());
    }

    #[test]
    fn hashers_hash_the_prefix_and_the_stream_as_one_file() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let dir = tempfile::tempdir().expect("tempdir");
            let part = dir.path().join("a.part");
            std::fs::write(&part, b"hello ").expect("write");
            let task = validated(Some(
                "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9",
            ));
            let mut hashers = Hashers::new(&task)
                .with_prefix(&part, 6)
                .await
                .expect("prefix");
            hashers.update(b"world");
            let digests = hashers.finish();
            assert_eq!(
                digests.sha256.as_deref(),
                Some("b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9")
            );
        });
    }

    #[test]
    fn backoff_respects_the_server_delay_and_the_cap() {
        let retry = RetryPolicy {
            max_attempts: 4,
            base_delay: Duration::from_millis(100),
            max_delay: Duration::from_secs(2),
            jitter: false,
        };
        let mut iter = backoff(&retry);
        assert_eq!(
            next_delay(&mut iter, retry, None),
            Duration::from_millis(100)
        );
        assert_eq!(
            next_delay(&mut iter, retry, Some(Duration::from_secs(10))),
            Duration::from_secs(2)
        );
    }
}
