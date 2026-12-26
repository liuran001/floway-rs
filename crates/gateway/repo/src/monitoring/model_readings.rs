//! What was recorded of single models at single upstreams, whoever asked them.
//! Of this server only.

use std::collections::HashMap;

use floway_gateway_contracts::metrics::{METRICS_HOUR_MS, parse_metrics_hour};
use floway_gateway_contracts::performance::{PerformanceBucketRow, PerformanceMetric, percentile_from_buckets};
use rusqlite::Row;

use super::range_binds;
use crate::ctx::Ctx;

pub struct ModelReadingsQuery<'q> {
    /// Upstreams and the ids they themselves have for the models.
    pub models: &'q [(String, String)],
    pub start: &'q str,
    pub end: &'q str,
    /// The hours of one slot; the slots follow one another from `start` on.
    pub slot_hours: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelReadings {
    /// Requests and those of them that failed, by slot.
    pub slots: Vec<(i64, i64)>,
    histogram: HashMap<(PerformanceMetric, i64), PerformanceBucketRow>,
}

impl ModelReadings {
    pub fn requests(&self) -> i64 {
        self.slots.iter().map(|(requests, _)| requests).sum()
    }

    pub fn errors(&self) -> i64 {
        self.slots.iter().map(|(_, errors)| errors).sum()
    }

    pub fn median(&self, metric: PerformanceMetric) -> Option<f64> {
        let buckets = self.histogram.values().filter(|bucket| bucket.metric == metric);
        percentile_from_buckets(buckets, 0.5)
    }

    pub fn add(&mut self, other: &Self) {
        if self.slots.len() < other.slots.len() {
            self.slots.resize(other.slots.len(), (0, 0));
        }
        for (slot, (requests, errors)) in self.slots.iter_mut().zip(&other.slots) {
            slot.0 += requests;
            slot.1 += errors;
        }
        for bucket in other.histogram.values() {
            self.count(bucket.clone());
        }
    }

    fn count(&mut self, bucket: PerformanceBucketRow) {
        let count = bucket.count;
        let known = self.histogram.entry((bucket.metric, bucket.lower));
        known.and_modify(|known| known.count += count).or_insert(bucket);
    }
}

/// Which of the models asked for a row is about. Rows about one model often
/// follow one another.
struct Places<'q> {
    by_upstream: HashMap<&'q str, HashMap<&'q str, usize>>,
    models: &'q [(String, String)],
    last: Option<usize>,
}

impl<'q> Places<'q> {
    fn new(models: &'q [(String, String)]) -> Self {
        let mut by_upstream: HashMap<&str, HashMap<&str, usize>> = HashMap::new();
        for (at, (upstream, model)) in models.iter().enumerate() {
            by_upstream.entry(upstream).or_default().insert(model, at);
        }
        Self {
            by_upstream,
            models,
            last: None,
        }
    }

    /// Of a row that begins with the upstream and the model.
    fn of(&mut self, row: &Row<'_>) -> anyhow::Result<Option<usize>> {
        let (upstream, model) = (row.get_ref(0)?.as_str()?, row.get_ref(1)?.as_str()?);
        let is_last = |at: &usize| self.models[*at].0 == upstream && self.models[*at].1 == model;
        if self.last.filter(is_last).is_none() {
            let models = self.by_upstream.get(upstream);
            self.last = models.and_then(|models| models.get(model)).copied();
        }
        Ok(self.last)
    }
}

/// The readings of every model asked for, in the same order.
pub(crate) fn query_model_readings(
    ctx: &Ctx<'_>,
    query: &ModelReadingsQuery<'_>,
) -> anyhow::Result<Vec<ModelReadings>> {
    let (start, end) = (parse_metrics_hour(query.start)?, parse_metrics_hour(query.end)?);
    let slot_ms = query.slot_hours * METRICS_HOUR_MS;
    let slots = usize::try_from((end - start).div_euclid(slot_ms) + i64::from((end - start) % slot_ms != 0))?;
    let empty = ModelReadings {
        slots: vec![(0, 0); slots],
        histogram: HashMap::new(),
    };
    let mut readings = vec![empty; query.models.len()];
    if query.models.is_empty() {
        return Ok(readings);
    }
    let binds = || rusqlite::params_from_iter(range_binds(0, query.start, query.end, false));
    ctx.atomic(|| {
        let mut places = Places::new(query.models);
        let mut stmt = ctx.conn.prepare_cached(
            "SELECT upstream, model, hour, requests, errors_with_output + errors_no_output
             FROM performance_summary WHERE hour >= ? AND hour < ? ORDER BY hour",
        )?;
        let mut rows = stmt.query(binds())?;
        let mut slot = (String::new(), 0);
        while let Some(row) = rows.next()? {
            let Some(at) = places.of(row)? else { continue };
            let hour = row.get_ref(2)?.as_str()?;
            if slot.0 != hour {
                slot = (
                    hour.to_owned(),
                    usize::try_from((parse_metrics_hour(hour)? - start) / slot_ms)?,
                );
            }
            let counts = &mut readings[at].slots[slot.1];
            counts.0 += row.get::<_, i64>(3)?;
            counts.1 += row.get::<_, i64>(4)?;
        }

        let mut stmt = ctx.conn.prepare_cached(
            "SELECT upstream, model, metric, lower, upper, count
             FROM performance_buckets WHERE hour >= ? AND hour < ?",
        )?;
        let mut rows = stmt.query(binds())?;
        while let Some(row) = rows.next()? {
            let Some(at) = places.of(row)? else { continue };
            readings[at].count(PerformanceBucketRow {
                // The column's CHECK admits only the two.
                metric: match row.get_ref(2)?.as_str()? {
                    "ttft_ms" => PerformanceMetric::TtftMs,
                    _ => PerformanceMetric::TpotUs,
                },
                lower: row.get(3)?,
                upper: row.get(4)?,
                count: row.get(5)?,
            });
        }
        Ok(())
    })?;
    Ok(readings)
}
