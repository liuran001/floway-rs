//! Aggregations behind the monitoring pages. Mirrors
//! `gateway/repo/src/monitoring`.

mod bucket;
pub(crate) mod histogram;
mod performance_overview;
mod performance_slices;
mod usage_overview;

pub use bucket::{OverviewBucket, OverviewBucketId, OverviewCalendar};
pub use performance_overview::PerformanceOverviewQuery;
pub(crate) use performance_overview::query_performance_overview;
pub use performance_slices::PerformanceSliceQuery;
pub(crate) use performance_slices::query_performance_slices;
pub use usage_overview::UsageOverviewQuery;
pub(crate) use usage_overview::query_usage_overview;

/// `scopedRange`: rows of one time range, only the actor's keys when `scoped`.
fn scoped_range(table: &str, scoped: bool) -> String {
    let range = format!("{table}.hour >= ? AND {table}.hour < ?");
    if scoped {
        format!("{table}.key_id IN (SELECT id FROM api_keys WHERE user_id = ?) AND {range}")
    } else {
        range
    }
}

/// The parameters of one [`scoped_range`].
fn range_binds(actor_user_id: i64, start: &str, end: &str, scoped: bool) -> Vec<rusqlite::types::Value> {
    let mut binds = Vec::with_capacity(3);
    if scoped {
        binds.push(actor_user_id.into());
    }
    binds.push(start.to_owned().into());
    binds.push(end.to_owned().into());
    binds
}

/// `safeInteger`: a `CAST(SUM(…) AS TEXT)` count. Text, because SQLite's own
/// integers exceed what a JavaScript number holds exactly.
fn safe_integer(value: Option<&str>, label: &str) -> anyhow::Result<i64> {
    let digits = value
        .filter(|value| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "{label} must be a non-negative integer: {}",
                value.map_or(serde_json::Value::Null, serde_json::Value::from)
            )
        })?;
    digits
        .parse::<i64>()
        .ok()
        .filter(|parsed| *parsed < 1 << 53)
        .ok_or_else(|| anyhow::anyhow!("{label} exceeds the safe integer range: {digits}"))
}

fn json<T: serde::Serialize + ?Sized>(value: &T) -> rusqlite::types::Value {
    serde_json::to_string(value).expect("a filter list serializes").into()
}

/// `[...values].sort()`: UTF-16 code unit order.
fn sorted_code_units(values: std::collections::BTreeSet<String>) -> Vec<String> {
    let mut values: Vec<String> = values.into_iter().collect();
    values.sort_by(|left, right| floway_json::string::compare_code_units(left, right));
    values
}
