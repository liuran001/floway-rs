//! The buckets that monitoring puts hours into. Port of the second half of
//! `gateway/contracts/src/metrics-time.ts`.

use std::sync::LazyLock;

use floway_json::date::{days_from_civil, iso_string};
use jiff::Timestamp;
use jiff::tz::{Offset, TimeZone, TimeZoneDatabase};

use crate::metrics::{
    METRICS_HOUR_BUCKET_SIZES, METRICS_HOUR_MS, MetricsHourError, is_metrics_bucket_granularity, parse_metrics_hour,
};

const METRICS_DAY_MS: i64 = 24 * METRICS_HOUR_MS;

/// Wider than the years that an hour can name, so more days make no difference.
const MAX_DAYS: i64 = 10_000_000;

/// `MetricsBucketGranularity`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BucketGranularity {
    Hours(i64),
    Day,
    Week,
    /// Counted from the start of the query.
    Days(i64),
    Month,
    Year,
    All,
}

impl BucketGranularity {
    pub fn parse(text: &str) -> Option<Self> {
        if !is_metrics_bucket_granularity(text) {
            return None;
        }
        let hours = METRICS_HOUR_BUCKET_SIZES.iter().find(|(name, _)| *name == text);
        Some(match text {
            "day" => Self::Day,
            "week" => Self::Week,
            "month" => Self::Month,
            "year" => Self::Year,
            "all" => Self::All,
            _ => match hours {
                Some((_, hours)) => Self::Hours(*hours),
                None => Self::Days(
                    text.trim_end_matches('d')
                        .parse()
                        .map_or(MAX_DAYS, |days: i64| days.min(MAX_DAYS)),
                ),
            },
        })
    }

    /// `metricsBucketHours`, for the ones that always have as many.
    pub fn hours(self) -> Option<i64> {
        match self {
            Self::Hours(hours) => Some(hours),
            Self::Day => Some(24),
            Self::Week => Some(7 * 24),
            Self::Days(days) => Some(days * 24),
            Self::Month | Self::Year | Self::All => None,
        }
    }
}

/// `metricsBucketStart`.
pub fn metrics_bucket_start(hour_ms: i64, origin_ms: i64, width_hours: i64) -> i64 {
    let width = width_hours * METRICS_HOUR_MS;
    origin_ms + (hour_ms - origin_ms).div_euclid(width) * width
}

/// `metricsHourKey` of a time at a full hour.
pub fn metrics_hour_key(ms: i64) -> String {
    date_text(ms, 13)
}

fn date_text(ms: i64, length: usize) -> String {
    let mut text = iso_string(ms);
    text.truncate(length);
    text
}

/// Where the days of a bucket begin.
#[derive(Debug, Clone)]
pub enum MetricsZone {
    /// `getTimezoneOffset()` of the browser.
    OffsetMinutes(f64),
    Named(TimeZone),
}

/// `±hh`, `±hhmm` and `±hh:mm`.
///
/// <https://tc39.es/ecma262/#prod-UTCOffset>
fn fixed_offset(name: &str) -> Option<TimeZone> {
    let (sign, digits) = match name.split_at_checked(1)? {
        ("+", digits) => (1, digits),
        ("-", digits) => (-1, digits),
        _ => return None,
    };
    let (hours, minutes) = match digits.len() {
        2 => (digits, "00"),
        4 => digits.split_at_checked(2)?,
        5 => digits.split_once(':')?,
        _ => return None,
    };
    let two = |text: &str, limit: i32| {
        let is_digits = text.len() == 2 && text.bytes().all(|byte| byte.is_ascii_digit());
        is_digits
            .then(|| text.parse::<i32>().ok())
            .flatten()
            .filter(|value| *value < limit)
    };
    let seconds = sign * (two(hours, 24)? * 3600 + two(minutes, 60)? * 60);
    Offset::from_seconds(seconds).ok().map(TimeZone::fixed)
}

impl MetricsZone {
    /// A time zone as `Intl.DateTimeFormat` knows it.
    pub fn named(name: &str) -> Option<Self> {
        static ZONES: LazyLock<TimeZoneDatabase> = LazyLock::new(TimeZoneDatabase::bundled);
        fixed_offset(name).or_else(|| ZONES.get(name).ok()).map(Self::Named)
    }

    /// The local time as if it was one of UTC, in milliseconds.
    fn local(&self, utc_ms: i64) -> i64 {
        match self {
            Self::OffsetMinutes(minutes) => (utc_ms as f64 - minutes * 60_000.0) as i64,
            Self::Named(zone) => {
                let at = Timestamp::from_millisecond(utc_ms).expect("the years 0 to 9999");
                utc_ms + i64::from(zone.to_offset(at).seconds()) * 1000
            }
        }
    }
}

/// `createMetricsBucket`.
#[derive(Debug, Clone)]
pub struct MetricsBucket {
    granularity: BucketGranularity,
    zone: MetricsZone,
    /// The local day of the start of the query.
    origin: i64,
}

impl MetricsBucket {
    pub fn new(granularity: BucketGranularity, zone: MetricsZone, start: &str) -> Result<Self, MetricsHourError> {
        let origin = zone.local(parse_metrics_hour(start)?).div_euclid(METRICS_DAY_MS);
        Ok(Self {
            granularity,
            zone,
            origin,
        })
    }

    /// The bucket that an hour (`YYYY-MM-DDTHH`, UTC) belongs to.
    pub fn of(&self, hour: &str) -> Result<String, MetricsHourError> {
        if self.granularity == BucketGranularity::All {
            return Ok("all".to_owned());
        }
        let local = self.zone.local(parse_metrics_hour(hour)?);
        let day = local.div_euclid(METRICS_DAY_MS);
        let date = |day: i64| date_text(day * METRICS_DAY_MS, 10);
        Ok(match self.granularity {
            BucketGranularity::All => unreachable!("has one bucket"),
            BucketGranularity::Hours(hours) => {
                let hour = local.rem_euclid(METRICS_DAY_MS) / METRICS_HOUR_MS;
                format!("{}T{:02}", date(day), hour - hour % hours)
            }
            BucketGranularity::Day => date(day),
            BucketGranularity::Week => {
                let monday = days_from_civil(1970, 1, 5);
                date(day - (day - monday).rem_euclid(7))
            }
            BucketGranularity::Days(size) => date(self.origin + (day - self.origin).div_euclid(size) * size),
            BucketGranularity::Month => date_text(local, 7),
            BucketGranularity::Year => date_text(local, 4),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bucket(granularity: &str, zone: &str, hour: &str) -> String {
        let zone = zone
            .parse()
            .map_or_else(|_| MetricsZone::named(zone).unwrap(), MetricsZone::OffsetMinutes);
        let granularity = BucketGranularity::parse(granularity).unwrap();
        MetricsBucket::new(granularity, zone, "2026-03-07T04")
            .unwrap()
            .of(hour)
            .unwrap()
    }

    #[test]
    fn hours_belong_to_local_buckets() {
        for (granularity, zone, hour, expected) in [
            ("hour", "Europe/Berlin", "2026-03-29T01", "2026-03-29T03"),
            ("hour", "asia/kathmandu", "2026-03-29T01", "2026-03-29T06"),
            ("hour", "-330", "2026-03-29T01", "2026-03-29T06"),
            ("4h", "America/New_York", "2026-03-08T07", "2026-03-08T00"),
            ("day", "+05:30", "2026-03-08T19", "2026-03-09"),
            ("week", "UTC", "2026-03-08T19", "2026-03-02"),
            ("week", "UTC", "2026-03-09T00", "2026-03-09"),
            ("3d", "America/New_York", "2026-03-10T04", "2026-03-09"),
            ("9007199254740991d", "UTC", "2026-03-10T04", "2026-03-07"),
            ("month", "60", "2026-03-01T00", "2026-02"),
            ("year", "-60", "2025-12-31T23", "2026"),
            ("all", "0", "2025-12-31T23", "all"),
        ] {
            assert_eq!(bucket(granularity, zone, hour), expected, "{granularity} {zone} {hour}");
        }
    }

    #[test]
    fn zones_have_the_names_that_browsers_send() {
        for name in ["Asia/Calcutta", "utc", "Etc/GMT+3", "+0100", "-23:59", "EST5EDT"] {
            assert!(MetricsZone::named(name).is_some(), "{name}");
        }
        for name in ["", "Mars/Olympus", "+24", "+1", "+01:0", "+01:60", "01:00", "é1:00"] {
            assert!(MetricsZone::named(name).is_none(), "{name}");
        }
    }
}
