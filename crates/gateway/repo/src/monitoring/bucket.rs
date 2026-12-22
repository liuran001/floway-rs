//! Port of `gateway/repo/src/monitoring/bucket-sql.ts`, without its SQL.

use floway_gateway_contracts::metrics::{METRICS_HOUR_MS, MetricsHourError, parse_metrics_hour};
use floway_gateway_contracts::metrics_time::{metrics_bucket_start, metrics_hour_key};
use floway_json::date::iso_string;
use serde::{Deserialize, Serialize};

/// How an overview slices time.
#[derive(Debug, Clone, PartialEq)]
pub enum OverviewBucket {
    All,
    /// A grid of `hours`-wide buckets from `origin` (`YYYY-MM-DDTHH`).
    Grid {
        origin: String,
        hours: i64,
    },
    Calendar {
        calendar: OverviewCalendar,
        timezone_offset_minutes: f64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OverviewCalendar {
    Month,
    Year,
}

/// A bucket's identity: its index on a grid, otherwise its key.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OverviewBucketId {
    Index(i64),
    Key(String),
}

impl OverviewBucket {
    /// `overviewBucketKey`: what the bucket of an hour is called.
    pub fn key(&self, hour: &str) -> Result<String, MetricsHourError> {
        let hour_ms = parse_metrics_hour(hour)?;
        Ok(match self {
            Self::All => "all".to_owned(),
            Self::Calendar {
                calendar,
                timezone_offset_minutes,
            } => {
                let mut text = iso_string((hour_ms as f64 - timezone_offset_minutes * 60_000.0) as i64);
                text.truncate(match calendar {
                    OverviewCalendar::Month => 7,
                    OverviewCalendar::Year => 4,
                });
                text
            }
            Self::Grid { origin, hours } => {
                metrics_hour_key(metrics_bucket_start(hour_ms, parse_metrics_hour(origin)?, *hours))
            }
        })
    }

    /// `overviewBucketId`.
    pub fn id(&self, hour: &str) -> Result<OverviewBucketId, MetricsHourError> {
        match self {
            Self::Grid { origin, hours } if *hours != 1 => {
                let since = parse_metrics_hour(hour)? - parse_metrics_hour(origin)?;
                Ok(OverviewBucketId::Index(since.div_euclid(hours * METRICS_HOUR_MS)))
            }
            _ => self.key(hour).map(OverviewBucketId::Key),
        }
    }
}
