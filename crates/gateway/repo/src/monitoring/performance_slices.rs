//! Port of `gateway/repo/src/monitoring/performance-slices-sql.ts`.

use std::collections::HashMap;

use floway_gateway_contracts::locale_compare;
use floway_gateway_contracts::metrics::PerformanceOperation;
use floway_gateway_contracts::performance::{
    PerformanceBucketRow, PerformanceGroupBy, PerformanceMetric, PerformanceOverviewFilters, PerformanceQuerySlice,
    PerformanceSliceRecord,
};
use rusqlite::params_from_iter;
use rusqlite::types::Value as SqlValue;

use super::bucket::{OverviewBucket, OverviewBucketId};
use super::performance_overview::{FILTERS_SQL, VISIBILITY_SQL, coordinate_sql, group_sql};
use super::{json, range_binds, scoped_range};
use crate::ctx::Ctx;

/// `PerformanceSliceQuery`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PerformanceSliceQuery {
    pub actor_user_id: i64,
    pub is_admin: bool,
    pub visible_user_ids: Vec<i64>,
    pub visible_upstreams: Vec<String>,
    pub start: String,
    pub end: String,
    pub filters: PerformanceOverviewFilters,
    pub dimension: PerformanceGroupBy,
    pub owned_keys_only: bool,
    pub bucket: OverviewBucket,
    pub hourly_buckets: Vec<OverviewBucketId>,
    pub include_totals: bool,
    pub include_facets: bool,
}

fn slice_sql(query: &PerformanceSliceQuery) -> String {
    let bucket_sql = query.bucket.sql("performance_summary.hour");
    let summary_range = scoped_range("performance_summary", query.owned_keys_only);
    let buckets_range = scoped_range("performance_buckets", query.owned_keys_only);
    let group = group_sql("sliced", "axes.axis");
    let facet_group = group_sql("sliced", "facet_axes.axis");
    let histogram_join = coordinate_sql("projected", "performance_buckets");
    let orphan_join = coordinate_sql("performance_buckets", "performance_summary");
    format!(
        "/* performance-slices */
WITH settings(
  actor_user_id, is_admin, dimension, include_totals, include_facets, models_json, upstreams_json,
  operations_json, runtimes_json, users_json, keys_json, visible_users_json, visible_upstreams_json,
  bucket_origin, bucket_seconds, bucket_offset_seconds, hourly_buckets
) AS (VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)),
authorized AS MATERIALIZED (
  SELECT performance_summary.*, api_keys.user_id, settings.actor_user_id = api_keys.user_id AS owned,
    {bucket_sql} AS chart_bucket
  FROM performance_summary
  CROSS JOIN settings
  LEFT JOIN api_keys ON api_keys.id = performance_summary.key_id
  WHERE {summary_range}
    AND ({VISIBILITY_SQL})
),
sliced AS MATERIALIZED (
  SELECT authorized.*, CASE WHEN chart_bucket IN (SELECT value FROM json_each((SELECT hourly_buckets FROM settings)))
    THEN hour ELSE chart_bucket END AS bucket
  FROM authorized
),
axes(axis) AS (
  SELECT dimension FROM settings UNION ALL SELECT 'none' FROM settings WHERE include_totals
),
projected AS MATERIALIZED (
  SELECT sliced.*, axes.axis, {group} AS group_value
  FROM sliced
  CROSS JOIN axes
  CROSS JOIN settings
  WHERE (axes.axis != 'keyId' OR owned)
    AND (axes.axis != 'userId' OR user_id IS NOT NULL)
    AND {FILTERS_SQL}
),
summaries AS (
  SELECT 'summary' AS kind, axis, bucket, group_value, MIN(hour) AS first_hour, MAX(hour) AS last_hour,
    json_array(CAST(SUM(requests) AS TEXT), CAST(SUM(errors_with_output + errors_no_output) AS TEXT),
      CAST(SUM(ttft_samples_ok + errors_with_output) AS TEXT), CAST(SUM(tpot_samples) AS TEXT), CAST(SUM(neutral) AS TEXT)) AS payload
  FROM projected GROUP BY axis, bucket, group_value
),
histograms AS (
  SELECT 'histogram' AS kind, projected.axis, projected.bucket, projected.group_value, NULL AS first_hour, NULL AS last_hour,
    json_array(metric, lower, upper, CAST(SUM(count) AS TEXT)) AS payload
  FROM projected JOIN performance_buckets ON {histogram_join}
  GROUP BY axis, bucket, group_value, metric, lower, upper
),
facet_axes(axis) AS (VALUES ('model'), ('upstream'), ('operation'), ('runtimeLocation'), ('userId'), ('keyId')),
facets AS (
  SELECT 'facet' AS kind, facet_axes.axis, sliced.bucket, {facet_group} AS group_value,
    MIN(hour) AS first_hour, MAX(hour) AS last_hour, NULL AS payload
  FROM settings
  CROSS JOIN sliced
  CROSS JOIN facet_axes
  WHERE settings.include_facets
    AND (facet_axes.axis != 'keyId' OR owned)
    AND (facet_axes.axis != 'userId' OR user_id IS NOT NULL)
  GROUP BY facet_axes.axis, sliced.bucket, group_value
),
orphan AS (
  SELECT 'orphan' AS kind, NULL AS axis, NULL AS bucket, NULL AS group_value,
    NULL AS first_hour, NULL AS last_hour, NULL AS payload
  FROM performance_buckets
  LEFT JOIN performance_summary ON {orphan_join}
  WHERE {buckets_range}
    AND performance_summary.hour IS NULL
  LIMIT 1
)
SELECT * FROM summaries UNION ALL SELECT * FROM facets UNION ALL SELECT * FROM histograms UNION ALL SELECT * FROM orphan
ORDER BY kind DESC, bucket, axis, group_value"
    )
}

/// `safeCount`.
fn safe_count(value: &str) -> anyhow::Result<i64> {
    super::safe_integer(Some(value), "")
        .map_err(|_| anyhow::anyhow!("Performance count exceeds the safe integer range"))
}

/// Where a summary row landed: its slice, and its place in `rows` unless it is
/// the slice's total.
type ItemPosition = (usize, Option<usize>);

/// `querySqlPerformanceSlices`: the authorized performance rows of
/// `[start, end)` per time bucket, with raw histograms for the caller to merge.
pub(crate) fn query_performance_slices(
    ctx: &Ctx<'_>,
    query: &PerformanceSliceQuery,
) -> anyhow::Result<Vec<PerformanceQuerySlice>> {
    let mut binds: Vec<SqlValue> = vec![
        query.actor_user_id.into(),
        query.is_admin.into(),
        query.dimension.as_str().to_owned().into(),
        query.include_totals.into(),
        query.include_facets.into(),
        json(&query.filters.models),
        json(&query.filters.upstreams),
        json(&query.filters.operations),
        json(&query.filters.runtime_locations),
        json(&query.filters.user_ids),
        json(&query.filters.key_ids),
        json(&query.visible_user_ids),
        json(&query.visible_upstreams),
    ];
    binds.extend(query.bucket.binds()?);
    binds.push(json(&query.hourly_buckets));
    let range = range_binds(query.actor_user_id, &query.start, &query.end, query.owned_keys_only);
    binds.extend(range.iter().cloned());
    binds.extend(range);

    let mut slices: Vec<PerformanceQuerySlice> = Vec::new();
    let mut slice_index: HashMap<OverviewBucketId, usize> = HashMap::new();
    let mut items: HashMap<(OverviewBucketId, String, String), ItemPosition> = HashMap::new();
    let mut bounds: HashMap<(PerformanceMetric, i64), Option<i64>> = HashMap::new();
    let mut stmt = ctx.conn.prepare_cached(&slice_sql(query))?;
    let mut rows = stmt.query(params_from_iter(binds))?;
    while let Some(row) = rows.next()? {
        let kind: String = row.get("kind")?;
        if kind == "orphan" {
            anyhow::bail!("performance_buckets row has no matching summary");
        }
        let key: (OverviewBucketId, String, String) = (row.get("bucket")?, row.get("axis")?, row.get("group_value")?);
        if kind == "histogram" {
            let &(slice, position) = items
                .get(&key)
                .ok_or_else(|| anyhow::anyhow!("Performance histogram has no summary"))?;
            let (metric, lower, upper, count): (PerformanceMetric, i64, Option<i64>, String) =
                serde_json::from_str(&row.get::<_, String>("payload")?)?;
            if *bounds.entry((metric, lower)).or_insert(upper) != upper {
                anyhow::bail!("performance_buckets rows disagree on histogram bounds");
            }
            let slice = &mut slices[slice];
            let item = match position {
                Some(at) => &mut slice.rows[at],
                None => slice.total.as_mut().expect("the total row was stored"),
            };
            item.buckets.push(PerformanceBucketRow {
                metric,
                lower,
                upper,
                count: safe_count(&count)?,
            });
            continue;
        }
        let (first_hour, last_hour): (String, String) = (row.get("first_hour")?, row.get("last_hour")?);
        let at = *slice_index.entry(key.0.clone()).or_insert_with(|| {
            slices.push(PerformanceQuerySlice {
                first_hour: first_hour.clone(),
                last_hour: last_hour.clone(),
                rows: Vec::new(),
                dimension_values: Default::default(),
                total: None,
            });
            slices.len() - 1
        });
        let slice = &mut slices[at];
        if first_hour < slice.first_hour {
            slice.first_hour = first_hour;
        }
        if last_hour > slice.last_hour {
            slice.last_hour = last_hour;
        }
        if kind == "facet" {
            let (_, axis, value) = key;
            let values = &mut slice.dimension_values;
            match axis.as_str() {
                "model" => values.models.push(value),
                "upstream" => values.upstreams.push(value),
                "operation" => {
                    value.parse::<PerformanceOperation>()?;
                    values.operations.push(value);
                }
                "runtimeLocation" => values.runtime_locations.push(value),
                "userId" => values.user_ids.push(value.parse()?),
                "keyId" => values.key_ids.push(value),
                _ => anyhow::bail!("Performance slice has an invalid facet"),
            }
            continue;
        }
        let counts: [String; 5] = serde_json::from_str(&row.get::<_, String>("payload")?)?;
        let [requests, errors, ttft_samples, tpot_samples, neutral] = counts.each_ref().map(|count| safe_count(count));
        let item = PerformanceSliceRecord {
            group: key.2.clone(),
            requests: requests?,
            errors: errors?,
            ttft_samples: ttft_samples?,
            tpot_samples: tpot_samples?,
            neutral: neutral?,
            buckets: Vec::new(),
        };
        let position = if key.1 == query.dimension.as_str() {
            slice.rows.push(item);
            Some(slice.rows.len() - 1)
        } else {
            slice.total = Some(item);
            None
        };
        items.insert(key, (at, position));
    }
    slices.sort_by(|left, right| locale_compare(&left.first_hour, &right.first_hour));
    Ok(slices)
}
