//! Port of `gateway/repo/src/monitoring/performance-slices-sql.ts`, adding up
//! in memory what that does in SQL.

use std::collections::{BTreeMap, HashMap};

use floway_gateway_contracts::locale_compare;
use floway_gateway_contracts::performance::{
    PerformanceBucketRow, PerformanceDimensionValues, PerformanceGroupBy, PerformanceMetric,
    PerformanceOverviewFilters, PerformanceQuerySlice, PerformanceSliceRecord,
};

use super::bucket::{OverviewBucket, OverviewBucketId};
use super::columns::{Hours, PerId, bucket_of_hour};
use super::performance_rows::{Bounds, Counts, Facets, PerformanceRows, Selection};
use super::safe_count;
use crate::ctx::Ctx;

/// `PerformanceSliceQuery`.
#[derive(Debug, Clone, PartialEq)]
pub struct PerformanceSliceQuery {
    pub actor_user_id: i64,
    pub is_admin: bool,
    pub visible_user_ids: Vec<i64>,
    pub visible_upstreams: Vec<String>,
    /// Whether those not among `visible_upstreams` are left unnamed, as rows
    /// without an upstream are, unless `is_admin`.
    pub hides_upstreams: bool,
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

#[derive(Default)]
struct Aggregate {
    counts: Counts,
    /// By the numbers of their bounds; `None` where no row told of them.
    histogram: Vec<Option<i64>>,
}

impl Aggregate {
    fn add_histogram(&mut self, bounds: usize, count: i64) {
        if self.histogram.len() <= bounds {
            self.histogram.resize(bounds + 1, None);
        }
        *self.histogram[bounds].get_or_insert(0) += count;
    }

    fn finish(self, group: String, bounds: &Bounds) -> anyhow::Result<PerformanceSliceRecord> {
        let is_unsafe = |_| anyhow::anyhow!("Performance count exceeds the safe integer range");
        self.counts.check("Performance").map_err(is_unsafe)?;
        let mut buckets = Vec::new();
        for ((metric, lower, upper), count) in bounds.all.iter().zip(self.histogram) {
            if let Some(count) = count {
                buckets.push(PerformanceBucketRow {
                    metric: *metric,
                    lower: *lower,
                    upper: *upper,
                    count: safe_count(count, "").map_err(is_unsafe)?,
                });
            }
        }
        buckets.sort_by_key(|bucket| (bucket.metric == PerformanceMetric::TtftMs, bucket.lower));
        Ok(PerformanceSliceRecord {
            group,
            requests: self.counts.requests,
            errors: self.counts.errors,
            ttft_samples: self.counts.ttft_samples,
            tpot_samples: self.counts.tpot_samples,
            neutral: self.counts.neutral,
            buckets,
        })
    }
}

#[derive(Default)]
struct Slice {
    hours: Option<Hours>,
    groups: HashMap<usize, Aggregate>,
    total: Option<Aggregate>,
    facets: Facets,
}

/// `querySqlPerformanceSlices`: the authorized performance rows of
/// `[start, end)` per time bucket, with raw histograms for the caller to merge.
pub(crate) fn query_performance_slices(
    ctx: &Ctx<'_>,
    query: &PerformanceSliceQuery,
) -> anyhow::Result<Vec<PerformanceQuerySlice>> {
    let selection = Selection {
        actor_user_id: query.actor_user_id,
        is_admin: query.is_admin,
        visible_user_ids: &query.visible_user_ids,
        visible_upstreams: &query.visible_upstreams,
        hides_upstreams: query.hides_upstreams && !query.is_admin,
        start: &query.start,
        end: &query.end,
        owned_keys_only: query.owned_keys_only,
        filters: &query.filters,
    };
    ctx.atomic(|| {
        let mut rows = PerformanceRows::read(ctx, &selection, |_, _| Ok(()))?;
        let mut index: HashMap<OverviewBucketId, usize> = HashMap::new();
        let mut slices: Vec<Slice> = Vec::new();
        let mut hour_slices: PerId<usize> = PerId::default();
        // Asked for no dimension and for totals, the original adds every row
        // to the one group twice.
        let times = if query.include_totals && query.dimension == PerformanceGroupBy::None {
            2
        } else {
            1
        };
        let has_total = query.include_totals && times == 1;
        // The group of a summary, which has none on the axis of the keys if
        // the actor does not own its key.
        let group = |summary: &super::performance_rows::Summary| {
            summary
                .value(query.dimension)
                .filter(|_| query.dimension != PerformanceGroupBy::KeyId || summary.is_owned)
        };
        for summary in &rows.summaries {
            let value = group(summary);
            let is_counted = summary.passes && (value.is_some() || has_total);
            if !is_counted && !query.include_facets {
                continue;
            }
            let at = hour_slices.get(summary.hour, || {
                let id = bucket_of_hour(&query.bucket, &query.hourly_buckets, rows.hours.name(summary.hour))?;
                Ok(*index.entry(id).or_insert_with(|| {
                    slices.push(Slice::default());
                    slices.len() - 1
                }))
            })?;
            let slice = &mut slices[at];
            Hours::add(&mut slice.hours, &rows.hours, summary.hour);
            if query.include_facets {
                slice.facets.add(summary);
            }
            if summary.passes {
                if let Some(value) = value {
                    let group = slice.groups.entry(value).or_default();
                    (0..times).for_each(|_| group.counts.add(&summary.counts));
                }
                if has_total {
                    slice.total.get_or_insert_default().counts.add(&summary.counts);
                }
            }
        }
        let bounds = rows.read_histograms(ctx, &selection, |summary, bounds, count| {
            let value = group(summary);
            if value.is_none() && !has_total {
                return;
            }
            let at = hour_slices
                .get(summary.hour, || anyhow::bail!("an hour without a slice"))
                .expect("a counted summary has a slice");
            let slice = &mut slices[at];
            if let Some(value) = value {
                slice
                    .groups
                    .entry(value)
                    .or_default()
                    .add_histogram(bounds, count * times);
            }
            if has_total {
                slice.total.get_or_insert_default().add_histogram(bounds, count);
            }
        })?;
        let mut results = slices
            .into_iter()
            .map(|slice| {
                let hours = slice.hours.expect("a slice is made for a row");
                let named: BTreeMap<&str, Aggregate> = slice
                    .groups
                    .into_iter()
                    .map(|(value, aggregate)| (rows.name(query.dimension, value), aggregate))
                    .collect();
                let [key_ids, user_ids, models, upstreams, operations, runtime_locations] = slice
                    .facets
                    .names(&rows)?
                    .map(|names| names.into_iter().collect::<Vec<_>>());
                Ok(PerformanceQuerySlice {
                    first_hour: rows.hours.name(hours.first).to_owned(),
                    last_hour: rows.hours.name(hours.last).to_owned(),
                    rows: named
                        .into_iter()
                        .map(|(group, aggregate)| aggregate.finish(group.to_owned(), &bounds))
                        .collect::<anyhow::Result<_>>()?,
                    dimension_values: PerformanceDimensionValues {
                        models,
                        upstreams,
                        operations,
                        runtime_locations,
                        user_ids: user_ids.iter().map(|id| id.parse()).collect::<Result<_, _>>()?,
                        key_ids,
                    },
                    total: slice
                        .total
                        .map(|total| total.finish("all".to_owned(), &bounds))
                        .transpose()?,
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        results.sort_by(|left, right| locale_compare(&left.first_hour, &right.first_hour));
        Ok(results)
    })
}
