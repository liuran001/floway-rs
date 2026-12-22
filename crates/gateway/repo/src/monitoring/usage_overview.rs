//! Port of `gateway/repo/src/monitoring/usage-overview-sql.ts`.

use std::collections::{BTreeSet, HashMap};

use floway_gateway_contracts::locale_compare;
use floway_gateway_contracts::usage_metrics::{
    TOKEN_USAGE_UNATTRIBUTED_USER_ID, USAGE_UPSTREAM_DIMENSION_PREFIX, USAGE_WITHOUT_UPSTREAM_DIMENSION_VALUE,
    UsageDimensionValues, UsageOverviewAxes, UsageOverviewFilters, UsageOverviewMetric, UsageOverviewRecord,
    UsageOverviewResult,
};
use floway_pricing::{BillingMetric, DecimalString, add_decimal_strings, multiply_decimal_strings};
use rusqlite::params_from_iter;
use rusqlite::types::Value as SqlValue;
use serde::Deserialize;

use super::bucket::{OverviewBucket, OverviewBucketId};
use super::{json, range_binds, safe_integer, scoped_range, sorted_code_units};
use crate::ctx::Ctx;
use crate::usage::parse_stored_metric;

/// `UsageOverviewQueryOptions`. Non-admins see only the users and upstreams
/// listed; `hourly_buckets` are split into their hours.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageOverviewQuery {
    pub actor_user_id: i64,
    pub is_admin: bool,
    pub visible_user_ids: Vec<i64>,
    pub visible_upstreams: Vec<String>,
    pub start: String,
    pub end: String,
    pub owned_keys_only: bool,
    pub filters: UsageOverviewFilters,
    pub bucket: OverviewBucket,
    pub hourly_buckets: Vec<OverviewBucketId>,
}

// CTE references expand before materialization; filters stay scalar and axes
// tabular so each dimension does not copy the authorized source tree.
// https://github.com/sqlite/sqlite/blob/version-3.54.1/src/select.c#L5672-L5682
fn overview_sql(scoped: bool, bucket: &OverviewBucket) -> String {
    let requests_range = scoped_range("usage_requests", scoped);
    let usage_range = scoped_range("usage", scoped);
    let bucket_sql = bucket.sql("facts.hour");
    format!(
        "/* usage-overview */
WITH
settings(
  actor_user_id, is_admin, unattributed_user_id, no_upstream_value, upstream_prefix,
  models_json, upstreams_json, users_json, keys_json, visible_users_json, visible_upstreams_json,
  bucket_origin, bucket_seconds, bucket_offset_seconds, hourly_buckets
) AS (
  VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
),
facts AS MATERIALIZED (
  SELECT
    'request' AS fact_kind,
    usage_requests.rowid AS source_order,
    usage_requests.key_id,
    usage_requests.model,
    usage_requests.upstream,
    usage_requests.hour,
    usage_requests.requests,
    NULL AS metric,
    NULL AS quantity,
    NULL AS unit_price
  FROM usage_requests
  WHERE {requests_range}
  UNION ALL
  SELECT
    'metric' AS fact_kind,
    usage.rowid AS source_order,
    usage.key_id,
    usage.model,
    usage.upstream,
    usage.hour,
    0 AS requests,
    usage.metric,
    usage.quantity,
    usage.unit_price
  FROM usage
  WHERE {usage_range}
),
authorized AS MATERIALIZED (
  SELECT
    facts.*,
    COALESCE(api_keys.user_id, settings.unattributed_user_id) AS user_id,
    CASE WHEN api_keys.user_id = settings.actor_user_id THEN 1 ELSE 0 END AS owned,
    CASE
      WHEN facts.upstream IS NULL THEN settings.no_upstream_value
      ELSE settings.upstream_prefix || facts.upstream
    END AS upstream_value,
    {bucket_sql} AS chart_bucket
  FROM facts
  CROSS JOIN settings
  LEFT JOIN api_keys ON api_keys.id = facts.key_id
  WHERE settings.is_admin = 1
    OR COALESCE(api_keys.user_id, settings.unattributed_user_id) IN (
      SELECT CAST(value AS INTEGER) FROM json_each(settings.visible_users_json)
    )
    OR facts.upstream IN (SELECT CAST(value AS TEXT) FROM json_each(settings.visible_upstreams_json))
),
bucketed AS MATERIALIZED (
  SELECT authorized.*,
    CASE WHEN chart_bucket IN (SELECT value FROM json_each((SELECT hourly_buckets FROM settings)))
      THEN authorized.hour ELSE chart_bucket END AS bucket
  FROM authorized
),
filtered AS MATERIALIZED (
  SELECT bucketed.*
  FROM bucketed
  CROSS JOIN settings
  WHERE
    (json_array_length(settings.models_json) = 0 OR model IN (SELECT CAST(value AS TEXT) FROM json_each(settings.models_json)))
    AND (json_array_length(settings.upstreams_json) = 0 OR upstream_value IN (SELECT CAST(value AS TEXT) FROM json_each(settings.upstreams_json)))
    AND (json_array_length(settings.users_json) = 0 OR user_id IN (SELECT CAST(value AS INTEGER) FROM json_each(settings.users_json)))
    AND (json_array_length(settings.keys_json) = 0 OR key_id IN (SELECT CAST(value AS TEXT) FROM json_each(settings.keys_json)))
),
axes(axis, owned_only) AS (
  VALUES
    ('none', 0),
    ('keyId', 1),
    ('userId', 0),
    ('model', 0),
    ('upstream', 0)
),
projected AS MATERIALIZED (
  SELECT
    filtered.*,
    axes.axis,
    CASE axes.axis
      WHEN 'none' THEN 'all'
      WHEN 'keyId' THEN filtered.key_id
      WHEN 'userId' THEN CAST(filtered.user_id AS TEXT)
      WHEN 'model' THEN filtered.model
      WHEN 'upstream' THEN filtered.upstream_value
    END AS group_value
  FROM filtered
  CROSS JOIN axes
  WHERE (axes.owned_only = 0 OR filtered.owned = 1)
),
facet_rows AS (
  SELECT 'facet' AS row_kind, NULL AS axis, bucketed.bucket, NULL AS group_value,
    axes.axis AS dimension,
    CASE axes.axis
      WHEN 'keyId' THEN bucketed.key_id
      WHEN 'userId' THEN CAST(bucketed.user_id AS TEXT)
      WHEN 'model' THEN bucketed.model
      WHEN 'upstream' THEN bucketed.upstream_value
    END AS facet_value,
    NULL AS requests_text,
    NULL AS metric, NULL AS quantity, NULL AS unit_price, NULL AS occurrences_text, NULL AS metric_order,
    MIN(bucketed.hour) AS first_hour, MAX(bucketed.hour) AS last_hour
  FROM bucketed
  CROSS JOIN axes
  WHERE axes.axis <> 'none'
    AND (axes.owned_only = 0 OR bucketed.owned = 1)
  GROUP BY bucketed.bucket, dimension, facet_value
),
request_rows AS (
  SELECT 'request' AS row_kind, axis, bucket, group_value, NULL AS dimension, NULL AS facet_value,
    CAST(SUM(requests) AS TEXT) AS requests_text,
    NULL AS metric, NULL AS quantity, NULL AS unit_price, NULL AS occurrences_text, NULL AS metric_order,
    NULL AS first_hour, NULL AS last_hour
  FROM projected
  WHERE fact_kind = 'request'
  GROUP BY axis, bucket, group_value
),
metric_terms AS MATERIALIZED (
  SELECT 'metric' AS row_kind, axis, bucket, group_value, NULL AS dimension, NULL AS facet_value,
    NULL AS requests_text, metric, quantity, unit_price,
    CAST(COUNT(*) AS TEXT) AS occurrences_text,
    MIN(source_order) AS metric_order
  FROM projected
  WHERE fact_kind = 'metric'
  GROUP BY axis, bucket, group_value, metric, quantity, unit_price
),
metric_numbered AS MATERIALIZED (
  SELECT *,
    (ROW_NUMBER() OVER (
      PARTITION BY axis, bucket, group_value, metric
      ORDER BY quantity, unit_price
    ) - 1) / 64 AS term_chunk
  FROM metric_terms
),
metric_rows AS (
  SELECT 'metric' AS row_kind, axis, bucket, group_value, dimension, facet_value,
    requests_text, metric,
    json_group_array(json_object(
      'quantity', quantity,
      'unitPrice', unit_price,
      'occurrences', occurrences_text
    )) AS quantity,
    NULL AS unit_price,
    NULL AS occurrences_text,
    MIN(metric_order) AS metric_order, NULL AS first_hour, NULL AS last_hour
  FROM metric_numbered
  GROUP BY axis, bucket, group_value, metric, term_chunk
),
validation_terms AS MATERIALIZED (
  SELECT metric, quantity, unit_price
  FROM authorized
  WHERE fact_kind = 'metric'
  GROUP BY metric, quantity, unit_price
),
validation_numbered AS MATERIALIZED (
  SELECT *, (ROW_NUMBER() OVER (ORDER BY metric, quantity, unit_price) - 1) / 64 AS term_chunk
  FROM validation_terms
),
validation_rows AS (
  SELECT 'validation' AS row_kind,
    NULL AS axis, NULL AS bucket, NULL AS group_value, NULL AS dimension, NULL AS facet_value,
    NULL AS requests_text, NULL AS metric,
    json_group_array(json_object(
      'metric', metric,
      'quantity', quantity,
      'unitPrice', unit_price
    )) AS quantity,
    NULL AS unit_price, NULL AS occurrences_text, NULL AS metric_order,
    NULL AS first_hour, NULL AS last_hour
  FROM validation_numbered
  GROUP BY term_chunk
),
wire AS (
  SELECT * FROM facet_rows
  UNION ALL SELECT * FROM request_rows
  UNION ALL SELECT * FROM metric_rows
  UNION ALL SELECT * FROM validation_rows
)
SELECT * FROM wire
ORDER BY row_kind, dimension, facet_value, axis, bucket, group_value, metric_order, metric, unit_price, quantity"
    )
}

struct Row {
    kind: String,
    axis: Option<String>,
    group_value: Option<String>,
    dimension: Option<String>,
    facet_value: Option<String>,
    requests: Option<String>,
    metric: Option<String>,
    terms: Option<String>,
    metric_order: Option<i64>,
    first_hour: Option<String>,
    last_hour: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MetricTerm {
    quantity: String,
    unit_price: Option<String>,
    occurrences: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ValidationTerm {
    metric: String,
    quantity: String,
    unit_price: Option<String>,
}

#[derive(Default)]
struct Aggregate {
    requests: i64,
    /// With the first stored row each metric came from.
    metrics: Vec<(BillingMetric, DecimalString, i64)>,
    cost: Option<DecimalString>,
}

impl Aggregate {
    fn add_terms(&mut self, metric: &str, terms: &str, order: i64) -> anyhow::Result<()> {
        for term in serde_json::from_str::<Vec<MetricTerm>>(terms)? {
            let metric = parse_stored_metric(metric, &term.quantity, term.unit_price.as_deref())?;
            let occurrences = safe_integer(Some(&term.occurrences), "Usage overview metric occurrence count")?;
            let contribution = multiply_decimal_strings(&term.quantity, &occurrences.to_string())?;
            if let Some(unit_price) = &term.unit_price {
                let cost = multiply_decimal_strings(&contribution, unit_price)?;
                self.cost = Some(add_decimal_strings(self.cost.as_deref().unwrap_or("0"), &cost)?);
            }
            match self.metrics.iter_mut().find(|(existing, ..)| *existing == metric) {
                Some((_, quantity, first)) => {
                    *quantity = add_decimal_strings(quantity, &contribution)?;
                    *first = order.min(*first);
                }
                None => self.metrics.push((metric, contribution, order)),
            }
        }
        Ok(())
    }

    fn finish(mut self, group: String) -> UsageOverviewRecord {
        self.metrics.sort_by(|(left, _, first), (right, _, second)| {
            first
                .cmp(second)
                .then_with(|| locale_compare(left.as_str(), right.as_str()))
        });
        UsageOverviewRecord {
            group,
            requests: self.requests,
            metrics: self
                .metrics
                .into_iter()
                .map(|(metric, quantity, _)| UsageOverviewMetric { metric, quantity })
                .collect(),
            cost: self.cost,
        }
    }
}

/// One axis's records in first-seen order.
#[derive(Default)]
struct Groups(Vec<(String, Aggregate)>, HashMap<String, usize>);

impl Groups {
    fn entry(&mut self, group: String) -> &mut Aggregate {
        let at = *self.1.entry(group).or_insert_with_key(|group| {
            self.0.push((group.clone(), Aggregate::default()));
            self.0.len() - 1
        });
        &mut self.0[at].1
    }

    fn finish(self) -> Vec<UsageOverviewRecord> {
        let mut records: Vec<_> = self
            .0
            .into_iter()
            .map(|(group, aggregate)| aggregate.finish(group))
            .collect();
        records.sort_by(|left, right| locale_compare(&left.group, &right.group));
        records
    }
}

fn finish_bucket(rows: Vec<Row>) -> anyhow::Result<UsageOverviewResult> {
    let mut hours: Option<(String, String)> = None;
    let mut groups: [Groups; 5] = Default::default();
    let mut facets: [BTreeSet<String>; 4] = Default::default();
    for row in rows {
        if row.kind == "facet" {
            let at = ["keyId", "userId", "model", "upstream"]
                .iter()
                .position(|dimension| row.dimension.as_deref() == Some(dimension));
            let (Some(at), Some(value), Some(first), Some(last)) = (at, row.facet_value, row.first_hour, row.last_hour)
            else {
                anyhow::bail!("Stored Usage overview returned an invalid facet row");
            };
            hours = Some(match hours {
                None => (first, last),
                Some((earliest, latest)) => (earliest.min(first), latest.max(last)),
            });
            facets[at].insert(value);
            continue;
        }
        let axis = ["none", "keyId", "userId", "model", "upstream"]
            .iter()
            .position(|axis| row.axis.as_deref() == Some(axis));
        let (Some(axis), Some(group)) = (axis, row.group_value) else {
            anyhow::bail!("Stored Usage overview returned an invalid aggregate coordinate");
        };
        let aggregate = groups[axis].entry(group);
        if row.kind == "request" {
            aggregate.requests = safe_integer(row.requests.as_deref(), "Usage overview requests")?;
            continue;
        }
        let (Some(metric), Some(terms), Some(order)) = (row.metric, row.terms, row.metric_order) else {
            anyhow::bail!("Stored Usage overview metric row is incomplete");
        };
        aggregate.add_terms(&metric, &terms, order)?;
    }
    let (first_hour, last_hour) =
        hours.ok_or_else(|| anyhow::anyhow!("Usage overview bucket has no authorized hours"))?;
    let [none, key_id, user_id, model, upstream] = groups.map(Groups::finish);
    let [key_ids, user_ids, models, upstreams] = facets;
    let mut user_ids = user_ids.iter().map(|id| id.parse()).collect::<Result<Vec<i64>, _>>()?;
    user_ids.sort_unstable();
    Ok(UsageOverviewResult {
        first_hour,
        last_hour,
        axes: UsageOverviewAxes {
            none,
            key_id,
            user_id,
            model,
            upstream,
        },
        dimension_values: UsageDimensionValues {
            key_ids: sorted_code_units(key_ids),
            user_ids,
            models: sorted_code_units(models),
            upstreams: sorted_code_units(upstreams),
        },
    })
}

/// `querySqlUsageOverview`: the authorized usage of `[start, end)` per time
/// bucket, aggregated along every axis.
pub(crate) fn query_usage_overview(
    ctx: &Ctx<'_>,
    query: &UsageOverviewQuery,
) -> anyhow::Result<Vec<UsageOverviewResult>> {
    let scoped = query.owned_keys_only;
    let mut binds: Vec<SqlValue> = vec![
        query.actor_user_id.into(),
        query.is_admin.into(),
        TOKEN_USAGE_UNATTRIBUTED_USER_ID.into(),
        USAGE_WITHOUT_UPSTREAM_DIMENSION_VALUE.to_owned().into(),
        USAGE_UPSTREAM_DIMENSION_PREFIX.to_owned().into(),
        json(&query.filters.models),
        json(&query.filters.upstreams),
        json(&query.filters.user_ids),
        json(&query.filters.key_ids),
        json(&query.visible_user_ids),
        json(&query.visible_upstreams),
    ];
    binds.extend(query.bucket.binds()?);
    binds.push(json(&query.hourly_buckets));
    let range = range_binds(query.actor_user_id, &query.start, &query.end, scoped);
    binds.extend(range.iter().cloned());
    binds.extend(range);

    let mut stmt = ctx.conn.prepare_cached(&overview_sql(scoped, &query.bucket))?;
    let mut rows = stmt.query(params_from_iter(binds))?;
    let mut buckets: Vec<Vec<Row>> = Vec::new();
    let mut index: HashMap<OverviewBucketId, usize> = HashMap::new();
    while let Some(row) = rows.next()? {
        let kind: String = row.get("row_kind")?;
        let terms: Option<String> = row.get("quantity")?;
        if kind == "validation" {
            let terms = terms.ok_or_else(|| anyhow::anyhow!("Stored Usage overview validation terms are missing"))?;
            for term in serde_json::from_str::<Vec<ValidationTerm>>(&terms)? {
                parse_stored_metric(&term.metric, &term.quantity, term.unit_price.as_deref())?;
            }
            continue;
        }
        let bucket = row
            .get::<_, Option<OverviewBucketId>>("bucket")?
            .ok_or_else(|| anyhow::anyhow!("Usage overview has an invalid bucket"))?;
        let at = *index.entry(bucket).or_insert_with(|| {
            buckets.push(Vec::new());
            buckets.len() - 1
        });
        buckets[at].push(Row {
            kind,
            axis: row.get("axis")?,
            group_value: row.get("group_value")?,
            dimension: row.get("dimension")?,
            facet_value: row.get("facet_value")?,
            requests: row.get("requests_text")?,
            metric: row.get("metric")?,
            terms,
            metric_order: row.get("metric_order")?,
            first_hour: row.get("first_hour")?,
            last_hour: row.get("last_hour")?,
        });
    }
    let mut results = buckets
        .into_iter()
        .map(finish_bucket)
        .collect::<anyhow::Result<Vec<_>>>()?;
    results.sort_by(|left, right| locale_compare(&left.first_hour, &right.first_hour));
    Ok(results)
}
