//! Time helpers: unix timestamps, RFC 3339 formatting and human durations.
//!
//! The workspace standardises on the `time` crate and `OffsetDateTime`; there
//! is no chrono anywhere. Storage stores seconds since the epoch as `i64`, and
//! this module is the only place that converts.

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::error::{Result, UtilsError};

/// Current time as seconds since the Unix epoch.
pub fn now_unix() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}

/// Current time as milliseconds since the Unix epoch.
pub fn now_millis() -> i64 {
    (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}

/// Format a unix timestamp as RFC 3339 in UTC.
pub fn format_timestamp(unix_seconds: i64) -> Result<String> {
    let datetime = OffsetDateTime::from_unix_timestamp(unix_seconds)
        .map_err(|error| UtilsError::OutOfRange(format!("invalid unix timestamp: {error}")))?;
    datetime
        .format(&Rfc3339)
        .map_err(|error| UtilsError::OutOfRange(format!("timestamp formatting failed: {error}")))
}

/// Parse an RFC 3339 timestamp into unix seconds.
pub fn parse_timestamp(value: &str) -> Result<i64> {
    OffsetDateTime::parse(value.trim(), &Rfc3339)
        .map(|datetime| datetime.unix_timestamp())
        .map_err(|error| UtilsError::OutOfRange(format!("invalid timestamp: {error}")))
}

/// Compact, human-readable duration (`850ms`, `12s`, `3m 4s`, `2h 5m`, `1d 6h`).
///
/// The output is deterministic and never depends on locale.
pub fn format_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if seconds == 0 {
        let millis = duration.as_millis();
        if millis > 0 {
            return format!("{millis}ms");
        }
        return "0s".to_owned();
    }

    if seconds < 60 {
        if duration.subsec_millis() > 0 {
            return format!("{:.1}s", duration.as_secs_f64());
        }
        return format!("{seconds}s");
    }

    let days = seconds / 86_400;
    let hours = (seconds % 86_400) / 3_600;
    let minutes = (seconds % 3_600) / 60;
    let remaining = seconds % 60;

    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else {
        format!("{minutes}m {remaining}s")
    }
}

/// Seconds since the Unix epoch, with display/serde conveniences.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Timestamp(i64);

impl Timestamp {
    /// Current time.
    pub fn now() -> Self {
        Self(now_unix())
    }

    /// Wrap an existing unix timestamp.
    pub const fn from_unix(seconds: i64) -> Self {
        Self(seconds)
    }

    /// Seconds since the epoch.
    pub const fn as_unix(self) -> i64 {
        self.0
    }

    /// Convert to `OffsetDateTime`.
    pub fn to_offset_date_time(self) -> Result<OffsetDateTime> {
        OffsetDateTime::from_unix_timestamp(self.0)
            .map_err(|error| UtilsError::OutOfRange(format!("invalid unix timestamp: {error}")))
    }

    /// RFC 3339 representation.
    pub fn to_rfc3339(self) -> Result<String> {
        format_timestamp(self.0)
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match format_timestamp(self.0) {
            Ok(text) => f.write_str(&text),
            // display must never panic; an unrepresentable value shows raw
            Err(_) => write!(f, "{}", self.0),
        }
    }
}

impl FromStr for Timestamp {
    type Err = UtilsError;

    fn from_str(value: &str) -> Result<Self> {
        let value = value.trim();
        if let Ok(seconds) = value.parse::<i64>() {
            return Ok(Self(seconds));
        }
        parse_timestamp(value).map(Self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_known_timestamp() {
        assert_eq!(format_timestamp(0).unwrap(), "1970-01-01T00:00:00Z");
        assert_eq!(parse_timestamp("1970-01-01T00:00:00Z").unwrap(), 0);
        assert_eq!(
            format_timestamp(1_700_000_000).unwrap(),
            "2023-11-14T22:13:20Z"
        );
    }

    #[test]
    fn rejects_out_of_range_timestamp() {
        assert!(format_timestamp(i64::MAX).is_err());
    }

    #[test]
    fn duration_formatting() {
        assert_eq!(format_duration(Duration::from_millis(0)), "0s");
        assert_eq!(format_duration(Duration::from_millis(850)), "850ms");
        assert_eq!(format_duration(Duration::from_secs(12)), "12s");
        assert_eq!(format_duration(Duration::from_millis(1500)), "1.5s");
        assert_eq!(format_duration(Duration::from_secs(64)), "1m 4s");
        assert_eq!(format_duration(Duration::from_secs(3_600)), "1h 0m");
        assert_eq!(format_duration(Duration::from_secs(90_061)), "1d 1h");
    }

    #[test]
    fn timestamp_newtype_round_trip() {
        let stamp = Timestamp::from_unix(1_700_000_000);
        assert_eq!(stamp.to_string(), "2023-11-14T22:13:20Z");
        assert_eq!("1700000000".parse::<Timestamp>().unwrap(), stamp);
        assert_eq!("2023-11-14T22:13:20Z".parse::<Timestamp>().unwrap(), stamp);
        assert_eq!(serde_json::to_string(&stamp).unwrap(), "1700000000");
    }

    #[test]
    fn clocks_are_in_the_right_ballpark() {
        let seconds = now_unix();
        let millis = now_millis();
        assert!(seconds > 1_600_000_000);
        assert!(millis / 1000 >= seconds - 2);
        assert!(millis / 1000 <= seconds + 2);
    }
}
