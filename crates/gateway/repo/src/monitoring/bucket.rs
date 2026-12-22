//! Port of `gateway/repo/src/monitoring/bucket-sql.ts`.

use floway_gateway_contracts::metrics::{METRICS_HOUR_MS, MetricsHourError, parse_metrics_hour};
use floway_gateway_contracts::metrics_time::{metrics_bucket_start, metrics_hour_key};
use floway_json::date::iso_string;
use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, Value, ValueRef};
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

/// A bucket's identity in SQL: its index on a grid, otherwise its key.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OverviewBucketId {
    Index(i64),
    Key(String),
}

impl FromSql for OverviewBucketId {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        match value {
            ValueRef::Integer(index) => Ok(Self::Index(index)),
            ValueRef::Text(_) => String::column_result(value).map(Self::Key),
            _ => Err(FromSqlError::InvalidType),
        }
    }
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

    /// `overviewBucketSql`: the bucket id of the hour column `hour`.
    pub(super) fn sql(&self, hour: &str) -> String {
        match self {
            Self::All => "'all'".to_owned(),
            Self::Calendar { calendar, .. } => {
                let format = match calendar {
                    OverviewCalendar::Month => "%Y-%m",
                    OverviewCalendar::Year => "%Y",
                };
                format!(
                    "strftime('{format}', unixepoch({hour} || ':00:00Z') - settings.bucket_offset_seconds, 'unixepoch')"
                )
            }
            Self::Grid { hours: 1, .. } => hour.to_owned(),
            // Selected hours are at or after the origin, so truncating integer
            // division gives the floor.
            // https://sqlite.org/lang_expr.html#operators_and_parse_affecting_attributes
            Self::Grid { .. } => {
                format!("(unixepoch({hour} || ':00:00Z') - settings.bucket_origin) / settings.bucket_seconds")
            }
        }
    }

    /// `overviewBucketBinds`: `bucket_origin`, `bucket_seconds`,
    /// `bucket_offset_seconds`.
    pub(super) fn binds(&self) -> Result<[Value; 3], MetricsHourError> {
        let (origin, width, offset) = match self {
            Self::All => (0, 0, 0.0),
            Self::Calendar {
                timezone_offset_minutes,
                ..
            } => (0, 0, timezone_offset_minutes * 60.0),
            Self::Grid { origin, hours } => (parse_metrics_hour(origin)? / 1000, hours * METRICS_HOUR_MS / 1000, 0.0),
        };
        Ok([origin.into(), width.into(), offset.into()])
    }
}
