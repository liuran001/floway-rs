//! Aggregations behind the monitoring pages. Mirrors
//! `gateway/repo/src/monitoring`.

mod bucket;
mod columns;
pub(crate) mod histogram;
mod model_readings;
mod performance_overview;
mod performance_rows;
mod performance_slices;
mod usage_overview;

pub use bucket::{OverviewBucket, OverviewBucketId, OverviewCalendar};
pub(crate) use model_readings::query_model_readings;
pub use model_readings::{ModelReadings, ModelReadingsQuery};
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

/// `safeInteger`: a count that JavaScript's numbers hold exactly.
fn safe_count(count: i64, label: &str) -> anyhow::Result<i64> {
    if count < 0 {
        anyhow::bail!("{label} must be a non-negative integer: \"{count}\"");
    }
    if count >= 1 << 53 {
        anyhow::bail!("{label} exceeds the safe integer range: {count}");
    }
    Ok(count)
}

/// `[...values].sort()`: UTF-16 code unit order.
fn sorted_code_units(values: std::collections::BTreeSet<String>) -> Vec<String> {
    let mut values: Vec<String> = values.into_iter().collect();
    values.sort_by(|left, right| floway_json::string::compare_code_units(left, right));
    values
}
