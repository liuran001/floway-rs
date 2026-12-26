//! Port of `gateway/repo/src/monitoring/performance-overview-sql.ts`, adding
//! up in memory what that does in SQL.

use std::collections::{BTreeMap, HashMap};

use floway_gateway_contracts::locale_compare;
use floway_gateway_contracts::performance::{
    PerformanceDisplayRecord, PerformanceGroupBy, PerformanceMetric, PerformanceOverviewAxes,
    PerformanceOverviewFilters, PerformanceOverviewResult,
};

use super::columns::PerId;
use super::performance_rows::{Bounds, Counts, Facets, PerformanceRows, Selection};
use crate::ctx::Ctx;

/// `PerformanceOverviewQueryOptions`. `bucket_for_hour` places an hour in the
/// time series.
pub struct PerformanceOverviewQuery<F> {
    pub actor_user_id: i64,
    pub is_admin: bool,
    pub visible_user_ids: Vec<i64>,
    pub visible_upstreams: Vec<String>,
    /// Whether those not among `visible_upstreams` are left unnamed, as rows
    /// without an upstream are, unless `is_admin`.
    pub hides_upstreams: bool,
    pub start: String,
    pub end: String,
    /// The series' dimension. The TypeScript type excludes `None`.
    pub group_by: PerformanceGroupBy,
    pub filters: PerformanceOverviewFilters,
    pub bucket_for_hour: F,
}

/// The axes over the whole range, after which comes the series.
const TOTALS: [PerformanceGroupBy; 7] = [
    PerformanceGroupBy::None,
    PerformanceGroupBy::KeyId,
    PerformanceGroupBy::UserId,
    PerformanceGroupBy::Model,
    PerformanceGroupBy::Upstream,
    PerformanceGroupBy::Operation,
    PerformanceGroupBy::RuntimeLocation,
];

#[derive(Default)]
struct Aggregate {
    counts: Counts,
    /// By the numbers of their bounds.
    histogram: Vec<i64>,
}

/// The aggregates of an axis by the number of its value.
type Groups = HashMap<usize, Aggregate>;

/// The histogram buckets of a metric in the order they follow each other.
fn in_order(bounds: &Bounds, metric: PerformanceMetric) -> Vec<(usize, i64, Option<i64>)> {
    let mut order: Vec<_> = bounds
        .all
        .iter()
        .enumerate()
        .filter(|(_, (of, ..))| *of == metric)
        .map(|(at, (_, lower, upper))| (at, *lower, *upper))
        .collect();
    order.sort_by_key(|(_, lower, upper)| (upper.is_none(), *upper, *lower));
    order
}

/// Percentiles 50, 95 and 99, interpolated within the bucket of the nearest rank.
fn percentiles(histogram: &[i64], order: &[(usize, i64, Option<i64>)]) -> [Option<f64>; 3] {
    let count_of = |at: usize| histogram.get(at).copied().unwrap_or(0);
    let total: i64 = order.iter().map(|(at, ..)| count_of(*at)).sum();
    [50, 95, 99].map(|numerator| {
        let rank = (total * numerator + 99) / 100;
        let mut seen = 0;
        for (at, lower, upper) in order {
            let count = count_of(*at);
            if total > 0 && seen < rank && seen + count >= rank {
                return Some(match upper {
                    None => *lower as f64,
                    Some(upper) => *lower as f64 + (upper - lower) as f64 * (rank - seen) as f64 / (count + 1) as f64,
                });
            }
            seen += count;
        }
        None
    })
}

/// `querySqlPerformanceOverview`.
///
/// The TypeScript reads the hours and the rows in separate statements and
/// repeats when an hour appears in between. Both run in one transaction here,
/// so they see the same rows.
pub(crate) fn query_performance_overview(
    ctx: &Ctx<'_>,
    query: &PerformanceOverviewQuery<impl Fn(&str) -> anyhow::Result<String>>,
) -> anyhow::Result<PerformanceOverviewResult> {
    let selection = Selection {
        actor_user_id: query.actor_user_id,
        is_admin: query.is_admin,
        visible_user_ids: &query.visible_user_ids,
        visible_upstreams: &query.visible_upstreams,
        hides_upstreams: query.hides_upstreams && !query.is_admin,
        start: &query.start,
        end: &query.end,
        owned_keys_only: query.group_by == PerformanceGroupBy::KeyId,
        filters: &query.filters,
    };
    ctx.atomic(|| {
        let mut buckets: Vec<String> = Vec::new();
        let mut hour_buckets: PerId<usize> = PerId::default();
        let mut rows = PerformanceRows::read(ctx, &selection, |hour, name| {
            let bucket = (query.bucket_for_hour)(name)?;
            hour_buckets.get(hour, || {
                Ok(buckets.iter().position(|known| *known == bucket).unwrap_or_else(|| {
                    buckets.push(bucket);
                    buckets.len() - 1
                }))
            })?;
            Ok(())
        })?;
        let buckets_of: Vec<usize> = rows
            .summaries
            .iter()
            .map(|summary| {
                hour_buckets.get(summary.hour, || {
                    anyhow::bail!("Performance overview bucket map is incomplete")
                })
            })
            .collect::<anyhow::Result<_>>()?;
        let mut totals: [Groups; TOTALS.len()] = Default::default();
        let mut series: Vec<Groups> = buckets.iter().map(|_| Groups::default()).collect();
        let mut facets = Facets::default();

        // Which aggregates a summary counts in.
        let each = |summary: &super::performance_rows::Summary,
                    bucket: usize,
                    totals: &mut [Groups; TOTALS.len()],
                    series: &mut [Groups],
                    add: &mut dyn FnMut(&mut Aggregate)| {
            for (groups, axis) in totals.iter_mut().zip(TOTALS) {
                if axis == PerformanceGroupBy::KeyId && !summary.is_owned {
                    continue;
                }
                if let Some(value) = summary.value(axis) {
                    add(groups.entry(value).or_default());
                }
            }
            if let Some(value) = summary.value(query.group_by) {
                add(series[bucket].entry(value).or_default());
            }
        };
        for (summary, bucket) in rows.summaries.iter().zip(&buckets_of) {
            facets.add(summary);
            if summary.passes {
                each(summary, *bucket, &mut totals, &mut series, &mut |aggregate| {
                    aggregate.counts.add(&summary.counts);
                });
            }
        }
        let dimension_values = facets.sorted(&rows)?;
        let bounds = rows.read_histograms(ctx, &selection, |summary, bounds, count| {
            let bucket = hour_buckets
                .get(summary.hour, || anyhow::bail!("an hour without a bucket"))
                .expect("every hour of a summary has a bucket");
            each(summary, bucket, &mut totals, &mut series, &mut |aggregate| {
                if aggregate.histogram.len() <= bounds {
                    aggregate.histogram.resize(bounds + 1, 0);
                }
                aggregate.histogram[bounds] += count;
            });
        })?;

        let orders = [PerformanceMetric::TtftMs, PerformanceMetric::TpotUs].map(|metric| in_order(&bounds, metric));
        let records = |groups: Groups, axis: PerformanceGroupBy, bucket: &str| -> anyhow::Result<Vec<_>> {
            let named: BTreeMap<&str, Aggregate> = groups
                .into_iter()
                .map(|(value, aggregate)| (rows.name(axis, value), aggregate))
                .collect();
            let records = named.into_iter().map(|(group, aggregate)| {
                aggregate.counts.check("Performance overview")?;
                let [ttft, tpot] = orders.each_ref().map(|order| percentiles(&aggregate.histogram, order));
                Ok(PerformanceDisplayRecord {
                    bucket: bucket.to_owned(),
                    group: group.to_owned(),
                    requests: aggregate.counts.requests,
                    errors: aggregate.counts.errors,
                    ttft_samples: aggregate.counts.ttft_samples,
                    tpot_samples: aggregate.counts.tpot_samples,
                    neutral: aggregate.counts.neutral,
                    ttft_ms_p50: ttft[0],
                    ttft_ms_p95: ttft[1],
                    ttft_ms_p99: ttft[2],
                    tpot_us_p50: tpot[0],
                    tpot_us_p95: tpot[1],
                    tpot_us_p99: tpot[2],
                })
            });
            let mut records = records.collect::<anyhow::Result<Vec<_>>>()?;
            records.sort_by(|left, right| locale_compare(&left.group, &right.group));
            Ok(records)
        };
        // What is wrong is told of the first group by the name of its axis.
        let mut axes: [Vec<PerformanceDisplayRecord>; TOTALS.len()] = Default::default();
        let mut totals: Vec<_> = totals.into_iter().zip(TOTALS).enumerate().collect();
        totals.sort_by_key(|(_, (_, axis))| axis.as_str());
        for (at, (groups, axis)) in totals {
            axes[at] = records(groups, axis, "all")?;
        }
        let mut named_series: Vec<(String, Groups)> = buckets.into_iter().zip(series).collect();
        named_series.sort_by(|(left, _), (right, _)| locale_compare(left, right));
        let mut in_series = Vec::new();
        for (bucket, groups) in named_series {
            in_series.extend(records(groups, query.group_by, &bucket)?);
        }
        let [none, key_id, user_id, model, upstream, operation, runtime_location] = axes;
        Ok(PerformanceOverviewResult {
            series: in_series,
            axes: PerformanceOverviewAxes {
                none,
                key_id,
                user_id,
                model,
                upstream,
                operation,
                runtime_location,
            },
            dimension_values,
        })
    })
}
