//! Port of `gateway/repo/src/upstreams/metrics-sql.ts`.

use floway_upstream_shared::metrics::{UpstreamMetricIdentity, normalize_upstream_metric_identity};
use rusqlite::params;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::ctx::Ctx;
use crate::row::{Columns, Row};

pub const UPSTREAM_METRICS_INTERVAL_MS: i64 = 60_000;

const COLUMNS: &str = "upstream_id AS upstreamId, metric_name AS name, metric_labels AS labelsJson, timestamp, value";

/// One gauge sample.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamMetricRecord {
    pub upstream_id: String,
    pub name: String,
    /// Milliseconds since the Unix epoch.
    pub timestamp: i64,
    #[serde(serialize_with = "serialize_js_number")]
    pub value: f64,
    pub labels: Map<String, Value>,
}

fn serialize_js_number<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    floway_json::js_number(*value).serialize(serializer)
}

fn to_record(row: &Row<'_>) -> anyhow::Result<UpstreamMetricRecord> {
    let labels: String = row.get("labelsJson")?;
    let UpstreamMetricIdentity { name, labels } =
        normalize_upstream_metric_identity(&row.get::<_, String>("name")?, &serde_json::from_str(&labels)?)?;
    Ok(UpstreamMetricRecord {
        upstream_id: row.get("upstreamId")?,
        name,
        timestamp: row.get("timestamp")?,
        value: row.get("value")?,
        labels,
    })
}

pub struct UpstreamMetrics<'c>(pub(crate) Ctx<'c>);

impl UpstreamMetrics<'_> {
    fn query_records(&self, sql: &str, params: impl rusqlite::Params) -> anyhow::Result<Vec<UpstreamMetricRecord>> {
        let mut stmt = self.0.conn.prepare_cached(sql)?;
        let mut rows = stmt.query(params)?;
        let mut out = Vec::new();
        let columns = Columns::default();
        while let Some(row) = rows.next()?.map(|row| columns.row(row)) {
            out.push(to_record(&row)?);
        }
        Ok(out)
    }

    fn upsert(&self, record: &UpstreamMetricRecord, guard: &str) -> anyhow::Result<()> {
        let identity = normalize_upstream_metric_identity(&record.name, &Value::Object(record.labels.clone()))?;
        self.0.run(
            &format!(
                "INSERT INTO upstream_metrics (upstream_id, metric_name, metric_labels, bucket, timestamp, value)
                 VALUES (?, ?, ?, ?, ?, ?)
                 ON CONFLICT (upstream_id, metric_name, metric_labels, bucket) DO UPDATE SET
                   timestamp = excluded.timestamp, value = excluded.value
                 {guard}"
            ),
            params![
                record.upstream_id,
                identity.name,
                serde_json::to_string(&identity.labels)?,
                record.timestamp.div_euclid(UPSTREAM_METRICS_INTERVAL_MS),
                record.timestamp,
                record.value,
            ],
        )?;
        Ok(())
    }

    /// Every observation is a sample, unchanged values included. Each minute
    /// bucket keeps its latest sample, so a delayed observation can fill an
    /// older minute without replacing a newer sample from that minute.
    pub fn record(&self, record: &UpstreamMetricRecord) -> anyhow::Result<()> {
        self.upsert(record, "WHERE excluded.timestamp >= upstream_metrics.timestamp")
    }

    /// Replacement upsert used by admin restore paths.
    pub fn set(&self, record: &UpstreamMetricRecord) -> anyhow::Result<()> {
        self.upsert(record, "")
    }

    pub fn list_all(&self) -> anyhow::Result<Vec<UpstreamMetricRecord>> {
        self.query_records(
            &format!("SELECT {COLUMNS} FROM upstream_metrics ORDER BY timestamp, upstreamId, name, labelsJson"),
            [],
        )
    }

    pub fn delete_all(&self) -> anyhow::Result<()> {
        self.0.run("DELETE FROM upstream_metrics", [])?;
        Ok(())
    }

    /// The latest sample of every series in each `step`-wide window of
    /// `[start, end)`.
    pub fn query(
        &self,
        upstream_id: &str,
        start: i64,
        end: i64,
        step: i64,
    ) -> anyhow::Result<Vec<UpstreamMetricRecord>> {
        self.query_records(
            &format!(
                "SELECT upstreamId, name, labelsJson, timestamp, value FROM (
                   SELECT {COLUMNS}, ROW_NUMBER() OVER (
                     PARTITION BY metric_name, metric_labels, CAST((timestamp - ?) / ? AS INTEGER) ORDER BY timestamp DESC
                   ) AS recency
                   FROM upstream_metrics
                   WHERE timestamp >= ? AND timestamp < ? AND upstream_id = ?
                 )
                 WHERE recency = 1
                 ORDER BY timestamp, upstreamId, name, labelsJson"
            ),
            params![start, step, start, end, upstream_id],
        )
    }
}
