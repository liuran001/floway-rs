//! Latency and error telemetry. Port of `SqlPerformanceRepo` in
//! `gateway/repo/src/sql.ts`.

use std::collections::HashMap;
use std::sync::LazyLock;

use floway_gateway_contracts::performance::{
    PerformanceBucketRow, PerformanceDimensions, PerformanceMetric, PerformanceMetricsRecord,
    PerformanceOverviewResult, PerformanceQuerySlice, PerformanceSample,
};
use rusqlite::params;

use crate::ctx::Ctx;
use crate::monitoring::histogram::{TPOT_UPPER_EDGES_US, TTFT_UPPER_EDGES_MS, bucket_for_value};
use crate::monitoring::{
    ModelReadings, ModelReadingsQuery, PerformanceOverviewQuery, PerformanceSliceQuery, query_model_readings,
    query_performance_overview, query_performance_slices,
};
use crate::row::{Columns, Row};

const COUNT_COLUMNS: [&str; 8] = [
    "requests",
    "ttft_samples_ok",
    "errors_with_output",
    "errors_no_output",
    "neutral",
    "tpot_samples",
    "ttft_ms_sum",
    "tpot_us_sum",
];

/// `buildPerformanceSummarySql`.
fn summary_sql(update: impl Fn(&str) -> String) -> String {
    format!(
        "INSERT INTO performance_summary (hour, key_id, model, upstream, operation, runtime_location, {})
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (hour, key_id, model, upstream, operation, runtime_location) DO UPDATE SET {}",
        COUNT_COLUMNS.join(", "),
        COUNT_COLUMNS.map(update).join(", ")
    )
}

static SUMMARY_ADD_SQL: LazyLock<String> =
    LazyLock::new(|| summary_sql(|column| format!("{column} = {column} + excluded.{column}")));
static SUMMARY_SET_SQL: LazyLock<String> =
    LazyLock::new(|| summary_sql(|column| format!("{column} = excluded.{column}")));

/// The count columns of one `performance_summary` row.
#[derive(Default)]
struct SummaryCounts {
    requests: i64,
    ttft_samples_ok: i64,
    errors_with_output: i64,
    errors_no_output: i64,
    neutral: i64,
    tpot_samples: i64,
    ttft_ms_sum: f64,
    tpot_us_sum: f64,
}

fn read_dimensions(row: &Row<'_>) -> anyhow::Result<PerformanceDimensions> {
    Ok(PerformanceDimensions {
        hour: row.get("hour")?,
        key_id: row.get("key_id")?,
        model: row.get("model")?,
        upstream: row.get("upstream")?,
        operation: row.get::<_, String>("operation")?.parse()?,
        runtime_location: row.get("runtime_location")?,
    })
}

pub struct Performance<'c>(pub(crate) Ctx<'c>);

impl Performance<'_> {
    fn upsert_summary(&self, sql: &str, at: &PerformanceDimensions, counts: &SummaryCounts) -> anyhow::Result<()> {
        self.0.run(
            sql,
            params![
                at.hour,
                at.key_id,
                at.model,
                at.upstream,
                at.operation.as_str(),
                at.runtime_location,
                counts.requests,
                counts.ttft_samples_ok,
                counts.errors_with_output,
                counts.errors_no_output,
                counts.neutral,
                counts.tpot_samples,
                counts.ttft_ms_sum,
                counts.tpot_us_sum,
            ],
        )?;
        Ok(())
    }

    fn count_in_bucket(
        &self,
        at: &PerformanceDimensions,
        metric: PerformanceMetric,
        (lower, upper): (i64, Option<i64>),
    ) -> anyhow::Result<()> {
        self.0.run(
            "INSERT INTO performance_buckets (hour, key_id, model, upstream, operation, runtime_location, metric, lower, upper, count)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 1)
             ON CONFLICT (hour, key_id, model, upstream, operation, runtime_location, metric, lower) DO UPDATE SET
               count = count + 1",
            params![
                at.hour,
                at.key_id,
                at.model,
                at.upstream,
                at.operation.as_str(),
                at.runtime_location,
                metric.as_str(),
                lower,
                upper,
            ],
        )?;
        Ok(())
    }

    /// One request that produced output.
    pub fn record_sample(&self, sample: &PerformanceSample) -> anyhow::Result<()> {
        let at = &sample.dimensions;
        let ttft_bucket = bucket_for_value(&TTFT_UPPER_EDGES_MS, sample.ttft_ms)?;
        let tpot_bucket = sample
            .tpot_us
            .map(|tpot_us| bucket_for_value(&TPOT_UPPER_EDGES_US, tpot_us))
            .transpose()?;
        self.0.atomic(|| {
            self.upsert_summary(
                &SUMMARY_ADD_SQL,
                at,
                &SummaryCounts {
                    requests: 1,
                    ttft_samples_ok: sample.success.into(),
                    errors_with_output: (!sample.success).into(),
                    tpot_samples: sample.tpot_us.is_some().into(),
                    ttft_ms_sum: sample.ttft_ms,
                    tpot_us_sum: sample.tpot_us.unwrap_or(0.0),
                    ..Default::default()
                },
            )?;
            self.count_in_bucket(at, PerformanceMetric::TtftMs, ttft_bucket)?;
            if let Some(bucket) = tpot_bucket {
                self.count_in_bucket(at, PerformanceMetric::TpotUs, bucket)?;
            }
            Ok(())
        })
    }

    /// One failure that produced no output.
    pub fn record_zero_output_error(&self, at: &PerformanceDimensions) -> anyhow::Result<()> {
        self.upsert_summary(
            &SUMMARY_ADD_SQL,
            at,
            &SummaryCounts {
                requests: 1,
                errors_no_output: 1,
                ..Default::default()
            },
        )
    }

    /// One success with nothing to time.
    pub fn record_neutral(&self, at: &PerformanceDimensions) -> anyhow::Result<()> {
        self.upsert_summary(
            &SUMMARY_ADD_SQL,
            at,
            &SummaryCounts {
                requests: 1,
                neutral: 1,
                ..Default::default()
            },
        )
    }

    pub fn query_overview(
        &self,
        query: &PerformanceOverviewQuery<impl Fn(&str) -> anyhow::Result<String>>,
    ) -> anyhow::Result<PerformanceOverviewResult> {
        query_performance_overview(&self.0, query)
    }

    pub fn query_slices(&self, query: &PerformanceSliceQuery) -> anyhow::Result<Vec<PerformanceQuerySlice>> {
        query_performance_slices(&self.0, query)
    }

    pub fn query_model_readings(&self, query: &ModelReadingsQuery<'_>) -> anyhow::Result<Vec<ModelReadings>> {
        query_model_readings(&self.0, query)
    }

    pub fn list_all(&self) -> anyhow::Result<Vec<PerformanceMetricsRecord>> {
        let mut records: Vec<PerformanceMetricsRecord> = Vec::new();
        let mut index = HashMap::new();
        let mut stmt = self.0.conn.prepare_cached(
            "SELECT hour, key_id, model, upstream, operation, runtime_location, requests, ttft_samples_ok, errors_with_output, errors_no_output, neutral, tpot_samples, ttft_ms_sum, tpot_us_sum
             FROM performance_summary ORDER BY hour",
        )?;
        let mut rows = stmt.query([])?;
        let columns = Columns::default();
        while let Some(row) = rows.next()?.map(|row| columns.row(row)) {
            let dimensions = read_dimensions(&row)?;
            index.insert(dimensions.clone(), records.len());
            records.push(PerformanceMetricsRecord {
                dimensions,
                requests: row.get("requests")?,
                ttft_samples_ok: row.get("ttft_samples_ok")?,
                errors_with_output: row.get("errors_with_output")?,
                errors_no_output: row.get("errors_no_output")?,
                neutral: row.get("neutral")?,
                tpot_samples: row.get("tpot_samples")?,
                ttft_ms_sum: row.get("ttft_ms_sum")?,
                tpot_us_sum: row.get("tpot_us_sum")?,
                buckets: Vec::new(),
            });
        }

        let mut stmt = self.0.conn.prepare_cached(
            "SELECT hour, key_id, model, upstream, operation, runtime_location, metric, lower, upper, count
             FROM performance_buckets ORDER BY hour, metric, lower",
        )?;
        let mut rows = stmt.query([])?;
        let columns = Columns::default();
        while let Some(row) = rows.next()?.map(|row| columns.row(row)) {
            let at = read_dimensions(&row)?;
            // Every write path stores the summary and its buckets together.
            let record = *index.get(&at).ok_or_else(|| {
                let operation = at.operation.as_str();
                let key = [
                    &at.hour,
                    &at.key_id,
                    &at.model,
                    &at.upstream,
                    operation,
                    &at.runtime_location,
                ]
                .join("\0");
                anyhow::anyhow!("performance_buckets row has no matching summary for key {key}")
            })?;
            records[record].buckets.push(PerformanceBucketRow {
                // The column's CHECK admits only the two.
                metric: match row.get::<_, String>("metric")?.as_str() {
                    "ttft_ms" => PerformanceMetric::TtftMs,
                    _ => PerformanceMetric::TpotUs,
                },
                lower: row.get("lower")?,
                upper: row.get("upper")?,
                count: row.get("count")?,
            });
        }
        Ok(records)
    }

    /// Replaces the record's summary and buckets.
    pub fn set(&self, record: &PerformanceMetricsRecord) -> anyhow::Result<()> {
        let at = &record.dimensions;
        self.0.atomic(|| {
            self.upsert_summary(
                &SUMMARY_SET_SQL,
                at,
                &SummaryCounts {
                    requests: record.requests,
                    ttft_samples_ok: record.ttft_samples_ok,
                    errors_with_output: record.errors_with_output,
                    errors_no_output: record.errors_no_output,
                    neutral: record.neutral,
                    tpot_samples: record.tpot_samples,
                    ttft_ms_sum: record.ttft_ms_sum,
                    tpot_us_sum: record.tpot_us_sum,
                },
            )?;
            self.0.run(
                "DELETE FROM performance_buckets WHERE hour = ? AND key_id = ? AND model = ? AND upstream = ? AND operation = ? AND runtime_location = ?",
                params![at.hour, at.key_id, at.model, at.upstream, at.operation.as_str(), at.runtime_location],
            )?;
            for bucket in &record.buckets {
                self.0.run(
                    "INSERT INTO performance_buckets (hour, key_id, model, upstream, operation, runtime_location, metric, lower, upper, count)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                    params![
                        at.hour,
                        at.key_id,
                        at.model,
                        at.upstream,
                        at.operation.as_str(),
                        at.runtime_location,
                        bucket.metric.as_str(),
                        bucket.lower,
                        bucket.upper,
                        bucket.count,
                    ],
                )?;
            }
            Ok(())
        })
    }

    pub fn delete_all(&self) -> anyhow::Result<()> {
        self.0.atomic(|| {
            self.0.run("DELETE FROM performance_buckets", [])?;
            self.0.run("DELETE FROM performance_summary", [])?;
            Ok(())
        })
    }
}
