//! Port of `gateway/repo/src/monitoring/performance-overview-sql.ts`.

use std::collections::BTreeSet;

use floway_gateway_contracts::locale_compare;
use floway_gateway_contracts::metrics::PerformanceOperation;
use floway_gateway_contracts::performance::{
    PerformanceDimensionValues, PerformanceDisplayRecord, PerformanceGroupBy, PerformanceOverviewAxes,
    PerformanceOverviewFilters, PerformanceOverviewResult,
};
use rusqlite::params_from_iter;
use rusqlite::types::Value as SqlValue;
use serde_json::{Map, Value};

use super::{json, range_binds, safe_integer, scoped_range, sorted_code_units};
use crate::ctx::Ctx;

/// `PerformanceOverviewQueryOptions`. `bucket_for_hour` places an hour in the
/// time series.
pub struct PerformanceOverviewQuery<F> {
    pub actor_user_id: i64,
    pub is_admin: bool,
    pub visible_user_ids: Vec<i64>,
    pub visible_upstreams: Vec<String>,
    pub start: String,
    pub end: String,
    /// The series' dimension. The TypeScript type excludes `None`.
    pub group_by: PerformanceGroupBy,
    pub filters: PerformanceOverviewFilters,
    pub bucket_for_hour: F,
}

const GROUPING_SQL: &str = "CASE WHEN axes.axis = 'series' THEN settings.series_group_by ELSE axes.axis END";

pub(super) const VISIBILITY_SQL: &str = "settings.is_admin = 1
      OR api_keys.user_id IN (SELECT CAST(value AS INTEGER) FROM json_each(settings.visible_users_json))
      OR performance_summary.upstream IN (SELECT CAST(value AS TEXT) FROM json_each(settings.visible_upstreams_json))";

pub(super) const FILTERS_SQL: &str = "(json_array_length(settings.models_json) = 0 OR model IN (SELECT CAST(value AS TEXT) FROM json_each(settings.models_json)))
    AND (json_array_length(settings.upstreams_json) = 0 OR upstream IN (SELECT CAST(value AS TEXT) FROM json_each(settings.upstreams_json)))
    AND (json_array_length(settings.operations_json) = 0 OR operation IN (SELECT CAST(value AS TEXT) FROM json_each(settings.operations_json)))
    AND (json_array_length(settings.runtimes_json) = 0 OR runtime_location IN (SELECT CAST(value AS TEXT) FROM json_each(settings.runtimes_json)))
    AND (json_array_length(settings.users_json) = 0 OR user_id IN (SELECT CAST(value AS INTEGER) FROM json_each(settings.users_json)))
    AND (json_array_length(settings.keys_json) = 0 OR key_id IN (SELECT CAST(value AS TEXT) FROM json_each(settings.keys_json)))";

/// `performanceCoordinateSql`: two rows share every dimension.
pub(super) fn coordinate_sql(left: &str, right: &str) -> String {
    ["hour", "key_id", "model", "upstream", "operation", "runtime_location"]
        .map(|column| format!("{left}.{column} = {right}.{column}"))
        .join(" AND ")
}

/// `overviewGroupSql`: `source`'s value on the axis `grouping` names.
pub(super) fn group_sql(source: &str, grouping: &str) -> String {
    format!(
        "CASE {grouping}
  WHEN 'none' THEN 'all'
  WHEN 'keyId' THEN {source}.key_id
  WHEN 'userId' THEN CAST({source}.user_id AS TEXT)
  WHEN 'model' THEN {source}.model
  WHEN 'upstream' THEN {source}.upstream
  WHEN 'operation' THEN {source}.operation
  WHEN 'runtimeLocation' THEN {source}.runtime_location
END"
    )
}

fn where_sql(source: &str) -> String {
    format!(
        "(axes.owned_only = 0 OR {source}.owned = 1)
    AND ({GROUPING_SQL} != 'userId' OR {source}.user_id IS NOT NULL)"
    )
}

fn hours_sql(scoped: bool) -> String {
    let range = scoped_range("performance_summary", scoped);
    format!(
        "/* performance-overview-hours */
  SELECT performance_summary.hour AS hour
  FROM performance_summary
  WHERE {range}
  GROUP BY performance_summary.hour
  ORDER BY performance_summary.hour"
    )
}

// CTE references expand before materialization; one cube scan across axis rows
// keeps added dimensions from copying the entire filtered source tree.
// https://github.com/sqlite/sqlite/blob/version-3.54.1/src/select.c#L5672-L5682
fn overview_sql(scoped: bool) -> String {
    let orphan_join = coordinate_sql("performance_summary", "performance_buckets");
    let histogram_join = coordinate_sql("performance_buckets", "filtered_summary");
    let buckets_range = scoped_range("performance_buckets", scoped);
    let summary_range = if scoped {
        "api_keys.user_id = ? AND performance_summary.hour >= ? AND performance_summary.hour < ?".to_owned()
    } else {
        scoped_range("performance_summary", false)
    };
    let facet_group = group_sql("authorized_summary", "axes.axis");
    let summary_group = group_sql("summary_cube", GROUPING_SQL);
    let summary_where = where_sql("summary_cube");
    let histogram_group = group_sql("histogram_cube", GROUPING_SQL);
    let histogram_where = where_sql("histogram_cube");
    format!(
        "/* performance-overview */
WITH
settings(
  actor_user_id, is_admin, series_group_by,
  models_json, upstreams_json, operations_json, runtimes_json,
  users_json, keys_json, visible_users_json, visible_upstreams_json
) AS (
  VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
),
axes(axis, owned_only) AS (
  VALUES ('series', 0), ('none', 0), ('keyId', 1), ('userId', 0), ('model', 0), ('upstream', 0), ('operation', 0), ('runtimeLocation', 0)
),
bucket_map(hour, bucket) AS MATERIALIZED (
  SELECT key, CAST(value AS TEXT) FROM json_each(?)
),
orphan_buckets AS MATERIALIZED (
  SELECT 1 AS present
  FROM performance_buckets
  LEFT JOIN performance_summary ON {orphan_join}
  WHERE {buckets_range}
    AND performance_summary.hour IS NULL
  LIMIT 1
),
authorized_summary AS MATERIALIZED (
  SELECT
    performance_summary.*,
    api_keys.user_id,
    CASE WHEN api_keys.user_id = settings.actor_user_id THEN 1 ELSE 0 END AS owned
  FROM performance_summary
  CROSS JOIN settings
  LEFT JOIN api_keys ON api_keys.id = performance_summary.key_id
  WHERE {summary_range}
    AND ({VISIBILITY_SQL})
),
filtered_summary AS MATERIALIZED (
  SELECT authorized_summary.*
  FROM authorized_summary
  CROSS JOIN settings
  WHERE {FILTERS_SQL}
),
filtered_histogram AS MATERIALIZED (
  SELECT
    filtered_summary.*,
    performance_buckets.metric,
    performance_buckets.lower,
    performance_buckets.upper,
    performance_buckets.count
  FROM filtered_summary
  JOIN performance_buckets ON {histogram_join}
),
summary_cube AS MATERIALIZED (
  SELECT
    bucket_map.bucket AS time_bucket,
    key_id, user_id, owned, model, upstream, operation, runtime_location,
    SUM(requests) AS requests,
    SUM(ttft_samples_ok) AS ttft_samples_ok,
    SUM(errors_with_output) AS errors_with_output,
    SUM(errors_no_output) AS errors_no_output,
    SUM(neutral) AS neutral,
    SUM(tpot_samples) AS tpot_samples
  FROM filtered_summary
  JOIN bucket_map ON bucket_map.hour = filtered_summary.hour
  GROUP BY bucket_map.bucket, key_id, user_id, owned, model, upstream, operation, runtime_location
),
histogram_cube AS MATERIALIZED (
  SELECT
    bucket_map.bucket AS time_bucket,
    key_id, user_id, owned, model, upstream, operation, runtime_location,
    metric, lower, MAX(upper) AS upper, SUM(count) AS count
  FROM filtered_histogram
  JOIN bucket_map ON bucket_map.hour = filtered_histogram.hour
  GROUP BY bucket_map.bucket, key_id, user_id, owned, model, upstream, operation, runtime_location, metric, lower
),
summary_aggregates AS MATERIALIZED (
  SELECT
    axes.axis,
    CASE WHEN axes.axis = 'series' THEN summary_cube.time_bucket ELSE 'all' END AS bucket,
    {summary_group} AS group_value,
    SUM(summary_cube.requests) AS requests,
    SUM(summary_cube.errors_with_output) + SUM(summary_cube.errors_no_output) AS errors,
    SUM(summary_cube.ttft_samples_ok) + SUM(summary_cube.errors_with_output) AS ttft_samples,
    SUM(summary_cube.tpot_samples) AS tpot_samples,
    SUM(summary_cube.neutral) AS neutral
  FROM summary_cube
  CROSS JOIN axes
  CROSS JOIN settings
  WHERE {summary_where}
  GROUP BY axes.axis, bucket, group_value
),
invalid_histogram_bounds AS MATERIALIZED (
  SELECT 1 AS present
  FROM filtered_histogram
  GROUP BY metric, lower
  HAVING COUNT(DISTINCT COALESCE(CAST(upper AS TEXT), 'null')) > 1
  LIMIT 1
),
histogram AS MATERIALIZED (
  SELECT
    axes.axis,
    CASE WHEN axes.axis = 'series' THEN histogram_cube.time_bucket ELSE 'all' END AS bucket,
    {histogram_group} AS group_value,
    histogram_cube.metric,
    histogram_cube.lower,
    MAX(histogram_cube.upper) AS upper,
    SUM(histogram_cube.count) AS count
  FROM histogram_cube
  CROSS JOIN axes
  CROSS JOIN settings
  WHERE {histogram_where}
  GROUP BY axes.axis, bucket, group_value, histogram_cube.metric, histogram_cube.lower
),
ranked_histogram AS MATERIALIZED (
  SELECT
    histogram.*,
    SUM(count) OVER (
      PARTITION BY axis, bucket, group_value, metric
    ) AS total,
    COALESCE(SUM(count) OVER (
      PARTITION BY axis, bucket, group_value, metric
      ORDER BY upper IS NULL, upper, lower
      ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING
    ), 0) AS seen
  FROM histogram
),
percentiles(label, numerator) AS (
  VALUES ('p50', 50), ('p95', 95), ('p99', 99)
),
selected_percentiles AS MATERIALIZED (
  SELECT
    ranked_histogram.axis,
    ranked_histogram.bucket,
    ranked_histogram.group_value,
    ranked_histogram.metric,
    percentiles.label,
    CASE
      WHEN ranked_histogram.upper IS NULL THEN ranked_histogram.lower
      ELSE ranked_histogram.lower
        + (ranked_histogram.upper - ranked_histogram.lower) * 1.0
        * (((ranked_histogram.total * percentiles.numerator + 99) / 100) - ranked_histogram.seen)
        / (ranked_histogram.count + 1)
    END AS value
  FROM ranked_histogram
  CROSS JOIN percentiles
  WHERE ranked_histogram.total > 0
    AND ranked_histogram.seen < ((ranked_histogram.total * percentiles.numerator + 99) / 100)
    AND ranked_histogram.seen + ranked_histogram.count >= ((ranked_histogram.total * percentiles.numerator + 99) / 100)
),
percentile_values AS MATERIALIZED (
  SELECT
    axis,
    bucket,
    group_value,
    MAX(CASE WHEN metric = 'ttft_ms' AND label = 'p50' THEN value END) AS ttft_ms_p50,
    MAX(CASE WHEN metric = 'ttft_ms' AND label = 'p95' THEN value END) AS ttft_ms_p95,
    MAX(CASE WHEN metric = 'ttft_ms' AND label = 'p99' THEN value END) AS ttft_ms_p99,
    MAX(CASE WHEN metric = 'tpot_us' AND label = 'p50' THEN value END) AS tpot_us_p50,
    MAX(CASE WHEN metric = 'tpot_us' AND label = 'p95' THEN value END) AS tpot_us_p95,
    MAX(CASE WHEN metric = 'tpot_us' AND label = 'p99' THEN value END) AS tpot_us_p99
  FROM selected_percentiles
  GROUP BY axis, bucket, group_value
)
SELECT 'facet' AS row_kind, NULL AS axis, NULL AS bucket, NULL AS group_value,
    axes.axis AS dimension, {facet_group} AS facet_value,
    NULL AS requests_text, NULL AS errors_text, NULL AS ttft_samples_text,
    NULL AS tpot_samples_text, NULL AS neutral_text,
    NULL AS ttft_ms_p50, NULL AS ttft_ms_p95, NULL AS ttft_ms_p99,
    NULL AS tpot_us_p50, NULL AS tpot_us_p95, NULL AS tpot_us_p99
  FROM authorized_summary
  CROSS JOIN axes
  WHERE axes.axis NOT IN ('none', 'series')
    AND (axes.owned_only = 0 OR authorized_summary.owned = 1)
    AND (axes.axis != 'userId' OR authorized_summary.user_id IS NOT NULL)
  GROUP BY dimension, facet_value
UNION ALL
  SELECT
    'aggregate' AS row_kind,
    summary_aggregates.axis,
    summary_aggregates.bucket,
    summary_aggregates.group_value,
    NULL AS dimension,
    NULL AS facet_value,
    CAST(summary_aggregates.requests AS TEXT) AS requests_text,
    CAST(summary_aggregates.errors AS TEXT) AS errors_text,
    CAST(summary_aggregates.ttft_samples AS TEXT) AS ttft_samples_text,
    CAST(summary_aggregates.tpot_samples AS TEXT) AS tpot_samples_text,
    CAST(summary_aggregates.neutral AS TEXT) AS neutral_text,
    percentile_values.ttft_ms_p50,
    percentile_values.ttft_ms_p95,
    percentile_values.ttft_ms_p99,
    percentile_values.tpot_us_p50,
    percentile_values.tpot_us_p95,
    percentile_values.tpot_us_p99
  FROM summary_aggregates
  LEFT JOIN percentile_values USING (axis, bucket, group_value)
UNION ALL
  SELECT 'orphan' AS row_kind,
    NULL AS axis, NULL AS bucket, NULL AS group_value, NULL AS dimension, NULL AS facet_value,
    NULL AS requests_text, NULL AS errors_text, NULL AS ttft_samples_text,
    NULL AS tpot_samples_text, NULL AS neutral_text,
    NULL AS ttft_ms_p50, NULL AS ttft_ms_p95, NULL AS ttft_ms_p99,
    NULL AS tpot_us_p50, NULL AS tpot_us_p95, NULL AS tpot_us_p99
  FROM orphan_buckets
UNION ALL
  SELECT 'invalid_histogram' AS row_kind,
    NULL AS axis, NULL AS bucket, NULL AS group_value, NULL AS dimension, NULL AS facet_value,
    NULL AS requests_text, NULL AS errors_text, NULL AS ttft_samples_text,
    NULL AS tpot_samples_text, NULL AS neutral_text,
    NULL AS ttft_ms_p50, NULL AS ttft_ms_p95, NULL AS ttft_ms_p99,
    NULL AS tpot_us_p50, NULL AS tpot_us_p95, NULL AS tpot_us_p99
  FROM invalid_histogram_bounds
UNION ALL
  SELECT 'missing_hour' AS row_kind,
    NULL AS axis, NULL AS bucket, NULL AS group_value, NULL AS dimension, hour AS facet_value,
    NULL AS requests_text, NULL AS errors_text, NULL AS ttft_samples_text,
    NULL AS tpot_samples_text, NULL AS neutral_text,
    NULL AS ttft_ms_p50, NULL AS ttft_ms_p95, NULL AS ttft_ms_p99,
    NULL AS tpot_us_p50, NULL AS tpot_us_p95, NULL AS tpot_us_p99
  FROM filtered_summary
  WHERE NOT EXISTS (SELECT 1 FROM bucket_map WHERE bucket_map.hour = filtered_summary.hour)
  GROUP BY hour
ORDER BY row_kind, dimension, facet_value, axis, bucket, group_value"
    )
}

const AXES: [&str; 8] = [
    "series",
    "none",
    "keyId",
    "userId",
    "model",
    "upstream",
    "operation",
    "runtimeLocation",
];

/// `querySqlPerformanceOverview`.
///
/// The TypeScript reads the hours and the rows in separate statements and
/// repeats when an hour appears in between. Both run in one transaction here,
/// so they see the same rows.
pub(crate) fn query_performance_overview(
    ctx: &Ctx<'_>,
    query: &PerformanceOverviewQuery<impl Fn(&str) -> anyhow::Result<String>>,
) -> anyhow::Result<PerformanceOverviewResult> {
    ctx.atomic(|| {
        let scoped = query.group_by == PerformanceGroupBy::KeyId;
        let range = range_binds(query.actor_user_id, &query.start, &query.end, scoped);
        let buckets = ctx
            .all(&hours_sql(scoped), params_from_iter(&range), |row| {
                row.get::<_, String>(0)
            })?
            .into_iter()
            .map(|hour| {
                let bucket = (query.bucket_for_hour)(&hour)?;
                Ok((hour, Value::String(bucket)))
            })
            .collect::<anyhow::Result<Map<String, Value>>>()?;
        let mut binds: Vec<SqlValue> = vec![
            query.actor_user_id.into(),
            query.is_admin.into(),
            query.group_by.as_str().to_owned().into(),
            json(&query.filters.models),
            json(&query.filters.upstreams),
            json(&query.filters.operations),
            json(&query.filters.runtime_locations),
            json(&query.filters.user_ids),
            json(&query.filters.key_ids),
            json(&query.visible_user_ids),
            json(&query.visible_upstreams),
            json(&buckets),
        ];
        binds.extend(range.iter().cloned());
        binds.extend(range);
        finish_overview(ctx, &overview_sql(scoped), binds)
    })
}

fn finish_overview(ctx: &Ctx<'_>, sql: &str, binds: Vec<SqlValue>) -> anyhow::Result<PerformanceOverviewResult> {
    let mut records: [Vec<PerformanceDisplayRecord>; 8] = Default::default();
    let mut facets: [BTreeSet<String>; 6] = Default::default();
    let mut stmt = ctx.conn.prepare_cached(sql)?;
    let mut rows = stmt.query(params_from_iter(binds))?;
    while let Some(row) = rows.next()? {
        let text = |column: &str| row.get::<_, Option<String>>(column);
        match row.get::<_, String>("row_kind")?.as_str() {
            "missing_hour" => anyhow::bail!("Performance overview bucket map is incomplete"),
            "orphan" => anyhow::bail!("performance_buckets row has no matching summary"),
            "invalid_histogram" => anyhow::bail!("performance_buckets rows disagree on histogram bounds"),
            "facet" => {
                let dimension = text("dimension")?;
                let at = AXES[2..].iter().position(|axis| dimension.as_deref() == Some(axis));
                let (Some(at), Some(value)) = (at, text("facet_value")?) else {
                    anyhow::bail!("Stored Performance overview returned an invalid facet row");
                };
                if AXES[2 + at] == "operation" {
                    value.parse::<PerformanceOperation>()?;
                }
                facets[at].insert(value);
            }
            _ => {
                let axis = text("axis")?;
                let at = AXES.iter().position(|known| axis.as_deref() == Some(known));
                let (Some(at), Some(bucket), Some(group)) = (at, text("bucket")?, text("group_value")?) else {
                    anyhow::bail!("Stored Performance overview returned an invalid aggregate coordinate");
                };
                let count = |column: &str, label: &str| {
                    safe_integer(text(column)?.as_deref(), &format!("Performance overview {label}"))
                };
                records[at].push(PerformanceDisplayRecord {
                    bucket,
                    group,
                    requests: count("requests_text", "requests")?,
                    errors: count("errors_text", "errors")?,
                    ttft_samples: count("ttft_samples_text", "TTFT samples")?,
                    tpot_samples: count("tpot_samples_text", "TPOT samples")?,
                    neutral: count("neutral_text", "neutral requests")?,
                    ttft_ms_p50: row.get("ttft_ms_p50")?,
                    ttft_ms_p95: row.get("ttft_ms_p95")?,
                    ttft_ms_p99: row.get("ttft_ms_p99")?,
                    tpot_us_p50: row.get("tpot_us_p50")?,
                    tpot_us_p95: row.get("tpot_us_p95")?,
                    tpot_us_p99: row.get("tpot_us_p99")?,
                });
            }
        }
    }
    for records in &mut records {
        records.sort_by(|left, right| {
            locale_compare(&left.bucket, &right.bucket).then_with(|| locale_compare(&left.group, &right.group))
        });
    }
    let [
        series,
        none,
        key_id,
        user_id,
        model,
        upstream,
        operation,
        runtime_location,
    ] = records;
    let [key_ids, user_ids, models, upstreams, operations, runtime_locations] = facets;
    let mut user_ids = user_ids.iter().map(|id| id.parse()).collect::<Result<Vec<i64>, _>>()?;
    user_ids.sort_unstable();
    Ok(PerformanceOverviewResult {
        series,
        axes: PerformanceOverviewAxes {
            none,
            key_id,
            user_id,
            model,
            upstream,
            operation,
            runtime_location,
        },
        dimension_values: PerformanceDimensionValues {
            models: sorted_code_units(models),
            upstreams: sorted_code_units(upstreams),
            operations: sorted_code_units(operations),
            runtime_locations: sorted_code_units(runtime_locations),
            user_ids,
            key_ids: sorted_code_units(key_ids),
        },
    })
}
