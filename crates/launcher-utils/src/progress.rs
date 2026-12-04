//! Byte progress plus a sliding-window speed/ETA estimator.
//!
//! `Progress` is the serializable part that can be persisted or sent to the UI.
//! `SpeedEstimator` is in-memory only because it holds `Instant`s; it looks at
//! the last few seconds instead of the whole transfer, so a slow start or a
//! stall shows up quickly instead of being averaged away.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Bytes completed out of a known total.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    /// Bytes completed so far.
    pub done: u64,
    /// Total bytes expected. Zero means "unknown".
    pub total: u64,
}

impl Progress {
    /// Build a progress snapshot.
    pub const fn new(done: u64, total: u64) -> Self {
        Self { done, total }
    }

    /// Completion in the range `0.0..=1.0`, or `0.0` when the total is unknown.
    pub fn fraction(&self) -> f64 {
        if self.total == 0 {
            return 0.0;
        }
        (self.done as f64 / self.total as f64).clamp(0.0, 1.0)
    }

    /// Completion in percent.
    pub fn percent(&self) -> f64 {
        self.fraction() * 100.0
    }

    /// Bytes still missing.
    pub fn remaining(&self) -> u64 {
        self.total.saturating_sub(self.done)
    }

    /// Whether the total is known and fully done.
    pub fn is_complete(&self) -> bool {
        self.total > 0 && self.done >= self.total
    }
}

/// Number of samples kept no matter how old they are.
const MAX_SAMPLES: usize = 64;

/// Sliding-window transfer speed.
#[derive(Debug)]
pub struct SpeedEstimator {
    window: Duration,
    samples: VecDeque<(Instant, u64)>,
}

impl SpeedEstimator {
    /// Estimator averaging over `window` (clamped to at least one millisecond).
    pub fn new(window: Duration) -> Self {
        Self {
            window: window.max(Duration::from_millis(1)),
            samples: VecDeque::new(),
        }
    }

    /// Estimator with the launcher default of five seconds.
    pub fn with_default_window() -> Self {
        Self::new(Duration::from_secs(5))
    }

    /// Record a byte count at the current instant.
    pub fn record(&mut self, done: u64) {
        self.record_at(Instant::now(), done);
    }

    /// Record a byte count at a specific instant (tests use this).
    pub fn record_at(&mut self, at: Instant, done: u64) {
        self.samples.push_back((at, done));
        while self.samples.len() > 2 {
            let Some(&(oldest, _)) = self.samples.front() else {
                break;
            };
            if at.saturating_duration_since(oldest) > self.window {
                self.samples.pop_front();
            } else {
                break;
            }
        }
        while self.samples.len() > MAX_SAMPLES {
            self.samples.pop_front();
        }
    }

    /// Drop all samples, e.g. after a resume or a stall reset.
    pub fn reset(&mut self) {
        self.samples.clear();
    }

    /// Bytes per second over the window. Zero until there are two samples.
    pub fn speed_bytes_per_sec(&self) -> f64 {
        let Some((first_time, first_bytes)) = self.samples.front().copied() else {
            return 0.0;
        };
        let Some((last_time, last_bytes)) = self.samples.back().copied() else {
            return 0.0;
        };
        let elapsed = last_time.saturating_duration_since(first_time);
        if elapsed.is_zero() || last_bytes < first_bytes {
            return 0.0;
        }
        (last_bytes - first_bytes) as f64 / elapsed.as_secs_f64()
    }

    /// Estimated time to reach `total`, or `None` without a usable speed.
    pub fn eta(&self, total: u64) -> Option<Duration> {
        let speed = self.speed_bytes_per_sec();
        if !speed.is_finite() || speed <= 0.0 {
            return None;
        }
        let (_, done) = self.samples.back().copied()?;
        let remaining = total.saturating_sub(done) as f64;
        let seconds = remaining / speed;
        if !seconds.is_finite() || seconds < 0.0 || seconds > 1.0e12 {
            return None;
        }
        Some(Duration::from_secs_f64(seconds))
    }

    /// Number of retained samples.
    pub fn samples(&self) -> usize {
        self.samples.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_and_completion() {
        let progress = Progress::new(25, 200);
        assert_eq!(progress.fraction(), 0.125);
        assert_eq!(progress.percent(), 12.5);
        assert_eq!(progress.remaining(), 175);
        assert!(!progress.is_complete());
        assert!(Progress::new(200, 200).is_complete());
        assert!(Progress::new(300, 200).is_complete());
        assert_eq!(Progress::new(5, 0).percent(), 0.0);
        assert_eq!(Progress::new(5, 0).remaining(), 0);
    }

    #[test]
    fn progress_serde_round_trip() {
        let progress = Progress::new(1, 2);
        let json = serde_json::to_string(&progress).unwrap();
        assert_eq!(json, r#"{"done":1,"total":2}"#);
        assert_eq!(serde_json::from_str::<Progress>(&json).unwrap(), progress);
    }

    #[test]
    fn speed_uses_the_sliding_window() {
        let start = Instant::now();
        let mut estimator = SpeedEstimator::new(Duration::from_secs(5));
        assert_eq!(estimator.speed_bytes_per_sec(), 0.0);

        estimator.record_at(start, 0);
        estimator.record_at(start + Duration::from_secs(1), 100);
        estimator.record_at(start + Duration::from_secs(2), 200);
        assert!((estimator.speed_bytes_per_sec() - 100.0).abs() < 1.0);

        // a long gap pushes the old samples out, leaving the newest two
        estimator.record_at(start + Duration::from_secs(7), 300);
        assert_eq!(estimator.samples(), 2);
        assert!((estimator.speed_bytes_per_sec() - 20.0).abs() < 1.0);
    }

    #[test]
    fn eta_from_speed() {
        let start = Instant::now();
        let mut estimator = SpeedEstimator::with_default_window();
        estimator.record_at(start, 0);
        estimator.record_at(start + Duration::from_secs(1), 100);
        let eta = estimator.eta(1000).unwrap();
        assert!((eta.as_secs_f64() - 9.0).abs() < 0.01);
        assert_eq!(estimator.eta(0), Some(Duration::ZERO));
    }

    #[test]
    fn no_speed_means_no_eta() {
        let estimator = SpeedEstimator::with_default_window();
        assert!(estimator.eta(100).is_none());
    }

    #[test]
    fn reset_clears_samples() {
        let mut estimator = SpeedEstimator::with_default_window();
        estimator.record(10);
        estimator.reset();
        assert_eq!(estimator.samples(), 0);
        assert_eq!(estimator.speed_bytes_per_sec(), 0.0);
    }
}
