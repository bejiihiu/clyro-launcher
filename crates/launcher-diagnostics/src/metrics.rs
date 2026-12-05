//! In-process metrics registry with snapshot and Prometheus-style text rendering.
//!
//! There is no metrics server and no background exporter: the UI reads a snapshot,
//! and the support bundle can embed the text form. Every metric is a keyed atomic
//! update behind a short mutex, so recording from the download, install and repair
//! paths costs nanoseconds and cannot fail.
//!
//! # Cardinality
//!
//! Keys are `(name, sorted labels)`. Adding a new series beyond
//! [`DEFAULT_MAX_SERIES`] drops the sample and bumps
//! `launcher_metrics_dropped_series_total` instead of growing memory without bound.
//! Never put a task id, artifact hash or user name in a label.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

/// Default number of distinct series the registry keeps.
pub const DEFAULT_MAX_SERIES: usize = 2048;

/// Default histogram buckets, in seconds or item counts depending on the metric.
pub const DEFAULT_BUCKETS: [f64; 10] = [0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 10.0];

/// Stable metric names used by the launcher.
pub mod names {
    /// Total bytes downloaded and verified.
    pub const DOWNLOAD_BYTES_TOTAL: &str = "launcher_download_bytes_total";
    /// Current aggregate transfer speed in bytes per second.
    pub const DOWNLOAD_SPEED: &str = "launcher_download_speed_bytes_per_second";
    /// Aggregate progress of the most recent download, in `0.0..=1.0`.
    pub const DOWNLOAD_PROGRESS_RATIO: &str = "launcher_download_progress_ratio";
    /// Transfers started, labelled by `state`.
    pub const DOWNLOAD_TASKS_TOTAL: &str = "launcher_download_tasks_total";
    /// Transfers currently active.
    pub const DOWNLOADS_ACTIVE: &str = "launcher_downloads_active";
    /// Install duration in seconds.
    pub const INSTALL_DURATION_SECONDS: &str = "launcher_install_duration_seconds";
    /// Install attempts, labelled by `result`.
    pub const INSTALL_TOTAL: &str = "launcher_installations_total";
    /// Cache lookups that found the object.
    pub const CACHE_HITS_TOTAL: &str = "launcher_cache_hits_total";
    /// Cache lookups that missed.
    pub const CACHE_MISSES_TOTAL: &str = "launcher_cache_misses_total";
    /// Bytes currently stored, labelled by `category`.
    pub const STORAGE_BYTES: &str = "launcher_storage_bytes";
    /// Bytes saved by deduplication.
    pub const DEDUPE_SAVED_BYTES_TOTAL: &str = "launcher_dedupe_saved_bytes_total";
    /// Integrity failures, labelled by `code`.
    pub const INTEGRITY_FAILURES_TOTAL: &str = "launcher_integrity_failures_total";
    /// Repair items, labelled by `status`.
    pub const REPAIR_ITEMS_TOTAL: &str = "launcher_repair_items_total";
    /// Bytes fetched by repair runs.
    pub const REPAIR_BYTES_TOTAL: &str = "launcher_repair_bytes_total";
    /// Domain repair runs that reached a terminal state.
    pub const REPAIRS_COMPLETED_TOTAL: &str = "launcher_repairs_completed_total";
    /// Instance state transitions, labelled by target state.
    pub const INSTANCE_STATE_CHANGES_TOTAL: &str = "launcher_instance_state_changes_total";
    /// Samples dropped after the cardinality cap.
    pub const DROPPED_SERIES_TOTAL: &str = "launcher_metrics_dropped_series_total";
}

/// Sorted label set. `BTreeMap` keeps rendering deterministic.
pub type Labels = BTreeMap<String, String>;

/// A keyed metric identity.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct MetricKey {
    /// Metric name.
    pub name: String,
    /// Sorted labels.
    pub labels: Labels,
}

impl MetricKey {
    /// Build a key, sorting the caller's labels.
    pub fn new(name: impl Into<String>, labels: &[(&str, &str)]) -> Self {
        Self {
            name: name.into(),
            labels: labels
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
        }
    }
}

/// One scalar sample in a snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricSample {
    /// Metric name.
    pub name: String,
    /// Sorted labels.
    pub labels: Labels,
    /// Current value.
    pub value: f64,
}

/// One bucket of a histogram sample.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistogramBucket {
    /// Inclusive upper bound; `f64::INFINITY` is the overflow bucket.
    pub le: f64,
    /// Observations at or below `le`.
    pub count: u64,
}

/// One histogram sample in a snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistogramSample {
    /// Metric name.
    pub name: String,
    /// Sorted labels.
    pub labels: Labels,
    /// Cumulative buckets in ascending order.
    pub buckets: Vec<HistogramBucket>,
    /// Total observations.
    pub count: u64,
    /// Sum of observed values.
    pub sum: f64,
}

/// Immutable view of the registry at one instant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricsSnapshot {
    /// Snapshot time in Unix seconds.
    pub taken_at: i64,
    /// Counters sorted by key.
    pub counters: Vec<MetricSample>,
    /// Gauges sorted by key.
    pub gauges: Vec<MetricSample>,
    /// Histograms sorted by key.
    pub histograms: Vec<HistogramSample>,
}

impl MetricsSnapshot {
    /// Counter value for an exact key, when present.
    pub fn counter(&self, name: &str, labels: &[(&str, &str)]) -> Option<f64> {
        let wanted = MetricKey::new(name, labels);
        self.counters
            .iter()
            .find(|sample| sample.name == wanted.name && sample.labels == wanted.labels)
            .map(|sample| sample.value)
    }

    /// Gauge value for an exact key, when present.
    pub fn gauge(&self, name: &str, labels: &[(&str, &str)]) -> Option<f64> {
        let wanted = MetricKey::new(name, labels);
        self.gauges
            .iter()
            .find(|sample| sample.name == wanted.name && sample.labels == wanted.labels)
            .map(|sample| sample.value)
    }

    /// Histogram count for an exact key, when present.
    pub fn histogram_count(&self, name: &str, labels: &[(&str, &str)]) -> Option<u64> {
        let wanted = MetricKey::new(name, labels);
        self.histograms
            .iter()
            .find(|sample| sample.name == wanted.name && sample.labels == wanted.labels)
            .map(|sample| sample.count)
    }
}

#[derive(Debug)]
struct Histogram {
    buckets: Vec<f64>,
    counts: Vec<u64>,
    count: u64,
    sum: f64,
}

impl Histogram {
    fn new(buckets: Vec<f64>) -> Self {
        let mut buckets = buckets;
        buckets.sort_by(|left, right| left.total_cmp(right));
        buckets.dedup();
        let counts = vec![0; buckets.len()];
        Self {
            buckets,
            counts,
            count: 0,
            sum: 0.0,
        }
    }

    fn observe(&mut self, value: f64) {
        self.count = self.count.saturating_add(1);
        self.sum += value;
        for (index, bound) in self.buckets.iter().enumerate() {
            if value <= *bound {
                self.counts[index] = self.counts[index].saturating_add(1);
                break;
            }
        }
    }

    fn sample(&self, key: &MetricKey) -> HistogramSample {
        let mut cumulative = 0_u64;
        let mut buckets = Vec::with_capacity(self.buckets.len() + 1);
        for (bound, count) in self.buckets.iter().zip(&self.counts) {
            cumulative = cumulative.saturating_add(*count);
            buckets.push(HistogramBucket {
                le: *bound,
                count: cumulative,
            });
        }
        buckets.push(HistogramBucket {
            le: f64::INFINITY,
            count: self.count,
        });
        HistogramSample {
            name: key.name.clone(),
            labels: key.labels.clone(),
            buckets,
            count: self.count,
            sum: self.sum,
        }
    }
}

#[derive(Debug)]
struct Inner {
    counters: Mutex<BTreeMap<MetricKey, u64>>,
    gauges: Mutex<BTreeMap<MetricKey, f64>>,
    histograms: Mutex<BTreeMap<MetricKey, Histogram>>,
    custom_buckets: Mutex<BTreeMap<String, Vec<f64>>>,
    max_series: usize,
    dropped: AtomicU64,
}

/// Cheap-to-clone handle to the shared registry.
#[derive(Debug, Clone)]
pub struct MetricsRegistry {
    inner: Arc<Inner>,
}

impl Default for MetricsRegistry {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_SERIES)
    }
}

impl MetricsRegistry {
    /// Create a registry that keeps at most `max_series` distinct keys.
    ///
    /// Zero falls back to [`DEFAULT_MAX_SERIES`] so the cap cannot disable metrics.
    pub fn new(max_series: usize) -> Self {
        Self {
            inner: Arc::new(Inner {
                counters: Mutex::new(BTreeMap::new()),
                gauges: Mutex::new(BTreeMap::new()),
                histograms: Mutex::new(BTreeMap::new()),
                custom_buckets: Mutex::new(BTreeMap::new()),
                max_series: if max_series == 0 {
                    DEFAULT_MAX_SERIES
                } else {
                    max_series
                },
                dropped: AtomicU64::new(0),
            }),
        }
    }

    /// Register custom buckets for a histogram name. Register before the first
    /// observation; an existing histogram keeps the buckets it was created with.
    pub fn register_histogram(&self, name: impl Into<String>, buckets: Vec<f64>) {
        let name = name.into();
        let mut buckets = buckets;
        buckets.retain(|bound| bound.is_finite() && *bound >= 0.0);
        buckets.sort_by(|left, right| left.total_cmp(right));
        buckets.dedup();
        if buckets.is_empty() {
            buckets = DEFAULT_BUCKETS.to_vec();
        }
        lock(&self.inner.custom_buckets).insert(name, buckets);
    }

    /// Add `value` to a counter with no labels.
    pub fn add(&self, name: &str, value: u64) {
        self.add_with(name, &[], value);
    }

    /// Increment a counter with no labels by one.
    pub fn inc(&self, name: &str) {
        self.add(name, 1);
    }

    /// Add `value` to a labelled counter.
    pub fn add_with(&self, name: &str, labels: &[(&str, &str)], value: u64) {
        let key = MetricKey::new(name, labels);
        let mut counters = lock(&self.inner.counters);
        if !counters.contains_key(&key) && !self.has_room(counters.len(), 0, 0) {
            drop(counters);
            self.inner.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let entry = counters.entry(key).or_insert(0);
        *entry = entry.saturating_add(value);
    }

    /// Set a gauge with no labels.
    pub fn set_gauge(&self, name: &str, value: f64) {
        self.set_gauge_with(name, &[], value);
    }

    /// Set a labelled gauge.
    pub fn set_gauge_with(&self, name: &str, labels: &[(&str, &str)], value: f64) {
        let key = MetricKey::new(name, labels);
        let mut gauges = lock(&self.inner.gauges);
        if !gauges.contains_key(&key) && !self.has_room(0, gauges.len(), 0) {
            drop(gauges);
            self.inner.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        gauges.insert(key, value);
    }

    /// Add `delta` to an existing gauge (created at zero when absent).
    pub fn add_gauge(&self, name: &str, delta: f64) {
        let key = MetricKey::new(name, &[]);
        let mut gauges = lock(&self.inner.gauges);
        if !gauges.contains_key(&key) && !self.has_room(0, gauges.len(), 0) {
            drop(gauges);
            self.inner.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let entry = gauges.entry(key).or_insert(0.0);
        *entry += delta;
        if *entry < 0.0 {
            *entry = 0.0;
        }
    }

    /// Observe a value on a histogram with no labels.
    pub fn observe(&self, name: &str, value: f64) {
        self.observe_with(name, &[], value);
    }

    /// Observe a value on a labelled histogram.
    pub fn observe_with(&self, name: &str, labels: &[(&str, &str)], value: f64) {
        if !value.is_finite() {
            return;
        }
        let key = MetricKey::new(name, labels);
        let mut histograms = lock(&self.inner.histograms);
        if !histograms.contains_key(&key) && !self.has_room(0, 0, histograms.len()) {
            drop(histograms);
            self.inner.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if !histograms.contains_key(&key) {
            let buckets = lock(&self.inner.custom_buckets)
                .get(&key.name)
                .cloned()
                .unwrap_or_else(|| DEFAULT_BUCKETS.to_vec());
            histograms.insert(key.clone(), Histogram::new(buckets));
        }
        if let Some(histogram) = histograms.get_mut(&key) {
            histogram.observe(value);
        }
    }

    /// Current value of a counter, when the key exists.
    pub fn counter_value(&self, name: &str, labels: &[(&str, &str)]) -> Option<u64> {
        let key = MetricKey::new(name, labels);
        lock(&self.inner.counters).get(&key).copied()
    }

    /// Current value of a gauge, when the key exists.
    pub fn gauge_value(&self, name: &str, labels: &[(&str, &str)]) -> Option<f64> {
        let key = MetricKey::new(name, labels);
        lock(&self.inner.gauges).get(&key).copied()
    }

    /// Cache hit ratio in `0.0..=1.0`, or `None` before the first lookup.
    pub fn cache_hit_ratio(&self) -> Option<f64> {
        let hits = self
            .counter_value(names::CACHE_HITS_TOTAL, &[])
            .unwrap_or(0);
        let misses = self
            .counter_value(names::CACHE_MISSES_TOTAL, &[])
            .unwrap_or(0);
        let total = hits.saturating_add(misses);
        if total == 0 {
            None
        } else {
            Some(hits as f64 / total as f64)
        }
    }

    /// Record one cache lookup.
    pub fn record_cache_lookup(&self, hit: bool) {
        self.inc(if hit {
            names::CACHE_HITS_TOTAL
        } else {
            names::CACHE_MISSES_TOTAL
        });
    }

    /// Record a completed download.
    pub fn record_download_completed(&self, bytes: u64) {
        self.add(names::DOWNLOAD_BYTES_TOTAL, bytes);
        self.add_with(names::DOWNLOAD_TASKS_TOTAL, &[("state", "completed")], 1);
    }

    /// Record an integrity failure by its stable code.
    pub fn record_integrity_failure(&self, code: &str) {
        self.add_with(names::INTEGRITY_FAILURES_TOTAL, &[("code", code)], 1);
    }

    /// Record one repair item outcome.
    pub fn record_repair_item(&self, status: &str, bytes: u64) {
        self.add_with(names::REPAIR_ITEMS_TOTAL, &[("status", status)], 1);
        self.add(names::REPAIR_BYTES_TOTAL, bytes);
    }

    /// Replace the stored-bytes gauge for one category.
    pub fn set_storage_bytes(&self, category: &str, bytes: u64) {
        self.set_gauge_with(
            names::STORAGE_BYTES,
            &[("category", category)],
            bytes as f64,
        );
    }

    /// Record deduplication savings.
    pub fn record_dedupe_savings(&self, bytes: u64) {
        self.add(names::DEDUPE_SAVED_BYTES_TOTAL, bytes);
    }

    /// Freeze the current values.
    pub fn snapshot(&self) -> MetricsSnapshot {
        let counters = lock(&self.inner.counters)
            .iter()
            .map(|(key, value)| MetricSample {
                name: key.name.clone(),
                labels: key.labels.clone(),
                value: *value as f64,
            })
            .collect();
        let gauges = lock(&self.inner.gauges)
            .iter()
            .map(|(key, value)| MetricSample {
                name: key.name.clone(),
                labels: key.labels.clone(),
                value: *value,
            })
            .collect();
        let histograms = lock(&self.inner.histograms)
            .iter()
            .map(|(key, histogram)| histogram.sample(key))
            .collect();
        MetricsSnapshot {
            taken_at: launcher_utils::now_unix(),
            counters,
            gauges,
            histograms,
        }
    }

    /// Render the Prometheus text exposition format (no server, no timestamps).
    ///
    /// Names and labels are sanitized and labels are escaped, so a hostile label value
    /// cannot inject a second metric line.
    pub fn render_prometheus(&self) -> String {
        let snapshot = self.snapshot();
        let mut output = String::new();
        render_group(&mut output, "counter", &snapshot.counters);
        render_group(&mut output, "gauge", &snapshot.gauges);

        let mut current = String::new();
        for histogram in &snapshot.histograms {
            if histogram.name != current {
                output.push_str(&format!(
                    "# TYPE {} histogram\n",
                    sanitize_name(&histogram.name)
                ));
                current = histogram.name.clone();
            }
            for bucket in &histogram.buckets {
                let value = if bucket.le.is_infinite() {
                    "+Inf".to_owned()
                } else {
                    format_number(bucket.le)
                };
                let mut labels = histogram.labels.clone();
                labels.insert("le".to_owned(), value);
                output.push_str(&format!(
                    "{}_bucket{} {}\n",
                    sanitize_name(&histogram.name),
                    render_labels(&labels),
                    bucket.count
                ));
            }
            output.push_str(&format!(
                "{}_sum{} {}\n",
                sanitize_name(&histogram.name),
                render_labels(&histogram.labels),
                format_number(histogram.sum)
            ));
            output.push_str(&format!(
                "{}_count{} {}\n",
                sanitize_name(&histogram.name),
                render_labels(&histogram.labels),
                histogram.count
            ));
        }
        output
    }

    /// Number of distinct keys currently stored.
    pub fn series_count(&self) -> usize {
        lock(&self.inner.counters).len()
            + lock(&self.inner.gauges).len()
            + lock(&self.inner.histograms).len()
    }

    fn has_room(&self, counters: usize, gauges: usize, histograms: usize) -> bool {
        counters + gauges + histograms < self.inner.max_series
    }
}

fn render_group(output: &mut String, kind: &str, samples: &[MetricSample]) {
    let mut current = String::new();
    for sample in samples {
        if sample.name != current {
            output.push_str(&format!("# TYPE {} {kind}\n", sanitize_name(&sample.name)));
            current = sample.name.clone();
        }
        output.push_str(&format!(
            "{}{} {}\n",
            sanitize_name(&sample.name),
            render_labels(&sample.labels),
            format_number(sample.value)
        ));
    }
}

fn render_labels(labels: &Labels) -> String {
    if labels.is_empty() {
        return String::new();
    }
    let mut pairs = Vec::with_capacity(labels.len());
    for (key, value) in labels {
        pairs.push(format!(
            "{}=\"{}\"",
            sanitize_name(key),
            escape_label_value(value)
        ));
    }
    format!("{{{}}}", pairs.join(","))
}

fn escape_label_value(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '\\' => output.push_str("\\\\"),
            '"' => output.push_str("\\\""),
            '\n' => output.push_str("\\n"),
            _ => output.push(character),
        }
    }
    output
}

fn sanitize_name(name: &str) -> String {
    let mut output = String::with_capacity(name.len());
    for (index, character) in name.chars().enumerate() {
        let valid = character.is_ascii_alphanumeric() || character == '_' || character == ':';
        if valid && !(index == 0 && character.is_ascii_digit()) {
            output.push(character);
        } else {
            output.push('_');
        }
    }
    if output.is_empty() {
        "_".to_owned()
    } else {
        output
    }
}

fn format_number(value: f64) -> String {
    if value == f64::INFINITY {
        return "+Inf".to_owned();
    }
    if value == f64::NEG_INFINITY {
        return "-Inf".to_owned();
    }
    if value == value.trunc() && value.abs() < 1e15 {
        return format!("{}", value as i64);
    }
    format!("{value}")
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_aggregate_by_key() {
        let metrics = MetricsRegistry::default();
        metrics.add_with(names::DOWNLOAD_BYTES_TOTAL, &[("host", "a")], 10);
        metrics.add_with(names::DOWNLOAD_BYTES_TOTAL, &[("host", "a")], 5);
        metrics.add_with(names::DOWNLOAD_BYTES_TOTAL, &[("host", "b")], 7);
        assert_eq!(
            metrics.counter_value(names::DOWNLOAD_BYTES_TOTAL, &[("host", "a")]),
            Some(15)
        );
        assert_eq!(
            metrics.counter_value(names::DOWNLOAD_BYTES_TOTAL, &[("host", "b")]),
            Some(7)
        );
    }

    #[test]
    fn histogram_buckets_are_cumulative() {
        let metrics = MetricsRegistry::default();
        metrics.register_histogram(names::INSTALL_DURATION_SECONDS, vec![0.1, 1.0]);
        metrics.observe(names::INSTALL_DURATION_SECONDS, 0.05);
        metrics.observe(names::INSTALL_DURATION_SECONDS, 0.5);
        metrics.observe(names::INSTALL_DURATION_SECONDS, 5.0);

        let snapshot = metrics.snapshot();
        let sample = snapshot
            .histograms
            .iter()
            .find(|sample| sample.name == names::INSTALL_DURATION_SECONDS)
            .expect("histogram");
        assert_eq!(sample.count, 3);
        assert_eq!(sample.buckets[0].count, 1);
        assert_eq!(sample.buckets[1].count, 2);
        assert_eq!(sample.buckets[2].count, 3);
        assert_eq!(sample.buckets[2].le, f64::INFINITY);
    }

    #[test]
    fn cache_ratio_uses_both_counters() {
        let metrics = MetricsRegistry::default();
        assert_eq!(metrics.cache_hit_ratio(), None);
        metrics.record_cache_lookup(true);
        metrics.record_cache_lookup(true);
        metrics.record_cache_lookup(false);
        assert_eq!(metrics.cache_hit_ratio(), Some(2.0 / 3.0));
    }

    #[test]
    fn prometheus_text_is_deterministic_and_escaped() {
        let metrics = MetricsRegistry::default();
        metrics.add_with(names::DOWNLOAD_BYTES_TOTAL, &[("host", "a\"b\nc")], 12);
        metrics.set_gauge(names::STORAGE_BYTES, 42.0);
        metrics.observe(names::INSTALL_DURATION_SECONDS, 0.2);

        let text = metrics.render_prometheus();
        assert!(text.contains("# TYPE launcher_download_bytes_total counter"));
        assert!(text.contains("launcher_download_bytes_total{host=\"a\\\"b\\nc\"} 12"));
        assert!(text.contains("# TYPE launcher_storage_bytes gauge"));
        assert!(text.contains("# TYPE launcher_install_duration_seconds histogram"));
        assert!(text.contains("launcher_install_duration_seconds_count 1"));
        assert_eq!(text, metrics.render_prometheus());
    }

    #[test]
    fn cardinality_cap_drops_new_series() {
        let metrics = MetricsRegistry::new(2);
        metrics.inc("one");
        metrics.inc("two");
        metrics.inc("three");
        assert_eq!(metrics.series_count(), 2);
        assert_eq!(metrics.counter_value("three", &[]), None);
        assert_eq!(metrics.snapshot().counters.len(), 2);
    }
}
