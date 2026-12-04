//! Retry policy and async retry helper.
//!
//! The policy is a plain value so it can live in config and be shared; the
//! driver is `backon`, which already gets jitter and exponential growth right.
//! Sleeping uses `tokio::time::sleep`, so a cancelled task stops waiting
//! immediately instead of blocking a thread.
//!
//! What counts as retryable is deliberately not baked in: callers pass a
//! classifier because a 404 should never be retried while a connection reset
//! should. [`is_transient_io_error`] is the common default.

use std::future::Future;
use std::io;
use std::time::Duration;

use backon::{ExponentialBuilder, Retryable};

/// Retry budget and backoff shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Total attempts, including the first one. Clamped to at least 1.
    pub max_attempts: u32,
    /// Delay before the second attempt.
    pub base_delay: Duration,
    /// Upper bound for a single delay.
    pub max_delay: Duration,
    /// Randomize each delay within `(0, current]` to avoid thundering herds.
    pub jitter: bool,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 5,
            base_delay: Duration::from_millis(200),
            max_delay: Duration::from_secs(30),
            jitter: true,
        }
    }
}

impl RetryPolicy {
    /// Policy with a custom attempt count and the default delays.
    pub const fn with_max_attempts(max_attempts: u32) -> Self {
        Self {
            max_attempts,
            base_delay: Duration::from_millis(200),
            max_delay: Duration::from_secs(30),
            jitter: true,
        }
    }

    /// Replace the base delay.
    #[must_use]
    pub const fn with_base_delay(mut self, base_delay: Duration) -> Self {
        self.base_delay = base_delay;
        self
    }

    /// Replace the per-attempt ceiling.
    #[must_use]
    pub const fn with_max_delay(mut self, max_delay: Duration) -> Self {
        self.max_delay = max_delay;
        self
    }

    /// Turn jitter on or off.
    #[must_use]
    pub const fn with_jitter(mut self, jitter: bool) -> Self {
        self.jitter = jitter;
        self
    }

    /// Effective attempt count after clamping zero away.
    pub const fn attempts(&self) -> u32 {
        if self.max_attempts == 0 {
            1
        } else {
            self.max_attempts
        }
    }

    fn backoff(&self) -> ExponentialBuilder {
        let base = self.base_delay.min(self.max_delay);
        let builder = ExponentialBuilder::new()
            .with_factor(2.0)
            .with_min_delay(base)
            .with_max_delay(self.max_delay)
            .with_max_times((self.attempts() - 1) as usize);
        if self.jitter {
            builder.with_jitter()
        } else {
            builder
        }
    }
}

/// Retry `operation` while `should_retry` returns true for the error.
///
/// `operation` is called with no arguments, so it should capture whatever it
/// needs (usually a cloned client or context). The classifier sees a reference
/// to the last error.
pub async fn retry_async<T, E, F, Fut, C>(
    policy: &RetryPolicy,
    should_retry: C,
    operation: F,
) -> std::result::Result<T, E>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = std::result::Result<T, E>>,
    C: FnMut(&E) -> bool,
{
    operation
        .retry(policy.backoff())
        .when(should_retry)
        .notify(|_error: &E, delay: Duration| {
            // never log the error itself: it can carry URLs with credentials
            tracing::debug!(
                delay_ms = delay.as_millis(),
                "operation failed, retrying after backoff"
            );
        })
        .sleep(tokio::time::sleep)
        .await
}

/// Default classifier for filesystem/network I/O.
///
/// These are the errors where another attempt has a real chance of working.
/// `NotFound`, `PermissionDenied` and protocol errors stay non-retryable.
pub fn is_transient_io_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::TimedOut
            | io::ErrorKind::Interrupted
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::AddrNotAvailable
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkUnreachable
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    fn test_policy(max_attempts: u32) -> RetryPolicy {
        RetryPolicy {
            max_attempts,
            base_delay: Duration::from_millis(10),
            max_delay: Duration::from_millis(100),
            jitter: false,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn retries_transient_failures_and_reports_attempt_count() {
        let attempts = Arc::new(AtomicU32::new(0));
        let counter = attempts.clone();
        let policy = test_policy(4);

        let result = retry_async(
            &policy,
            |error: &&str| *error == "transient",
            move || {
                let counter = counter.clone();
                async move {
                    let attempt = counter.fetch_add(1, Ordering::SeqCst) + 1;
                    if attempt < 3 {
                        Err("transient")
                    } else {
                        Ok(attempt)
                    }
                }
            },
        )
        .await;

        assert_eq!(result, Ok(3));
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn stops_immediately_on_non_retryable_error() {
        let attempts = Arc::new(AtomicU32::new(0));
        let counter = attempts.clone();
        let policy = test_policy(5);

        let result = retry_async(
            &policy,
            |error: &&str| *error == "transient",
            move || {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Err::<(), _>("permanent")
                }
            },
        )
        .await;

        assert_eq!(result, Err("permanent"));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn exhausts_the_attempt_budget() {
        let attempts = Arc::new(AtomicU32::new(0));
        let counter = attempts.clone();
        let policy = test_policy(2);

        let result = retry_async(
            &policy,
            |_: &&str| true,
            move || {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Err::<(), _>("always")
                }
            },
        )
        .await;

        assert_eq!(result, Err("always"));
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn zero_attempts_is_clamped_to_one() {
        let policy = RetryPolicy {
            max_attempts: 0,
            ..RetryPolicy::default()
        };
        assert_eq!(policy.attempts(), 1);
    }

    #[test]
    fn transient_io_classification() {
        assert!(is_transient_io_error(&io::Error::from(
            io::ErrorKind::TimedOut
        )));
        assert!(is_transient_io_error(&io::Error::from(
            io::ErrorKind::ConnectionReset
        )));
        assert!(!is_transient_io_error(&io::Error::from(
            io::ErrorKind::NotFound
        )));
        assert!(!is_transient_io_error(&io::Error::from(
            io::ErrorKind::PermissionDenied
        )));
    }
}
