//! Port of `gateway/repo/src/monitoring/usage-overview-sql.ts`, adding up in
//! memory what that does in SQL.

use std::collections::{BTreeMap, HashMap};

use floway_gateway_contracts::locale_compare;
use floway_gateway_contracts::usage_metrics::{
    TOKEN_USAGE_UNATTRIBUTED_USER_ID, USAGE_UPSTREAM_DIMENSION_PREFIX, USAGE_WITHOUT_UPSTREAM_DIMENSION_VALUE,
    UsageDimensionValues, UsageOverviewAxes, UsageOverviewFilters, UsageOverviewMetric, UsageOverviewRecord,
    UsageOverviewResult,
};
use floway_pricing::{BillingMetric, ExactDecimal};
use rusqlite::{Row, params_from_iter};

use super::bucket::{OverviewBucket, OverviewBucketId};
use super::columns::{Column, Hours, PerId, bucket_of_hour, key_owners, passes};
use super::{range_binds, safe_count, scoped_range, sorted_code_units};
use crate::ctx::Ctx;
use crate::usage::parse_stored_metric;

/// `UsageOverviewQueryOptions`. Non-admins see only the users and upstreams
/// listed; `hourly_buckets` are split into their hours.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageOverviewQuery {
    pub actor_user_id: i64,
    pub is_admin: bool,
    pub visible_user_ids: Vec<i64>,
    pub visible_upstreams: Vec<String>,
    /// Whether those not among `visible_upstreams` are left unnamed, as rows
    /// without an upstream are, unless `is_admin`.
    pub hides_upstreams: bool,
    pub start: String,
    pub end: String,
    pub owned_keys_only: bool,
    pub filters: UsageOverviewFilters,
    pub bucket: OverviewBucket,
    pub hourly_buckets: Vec<OverviewBucketId>,
}

#[derive(Default)]
struct Aggregate {
    requests: i64,
    /// With the first stored row each metric came from.
    metrics: Vec<(BillingMetric, ExactDecimal, i64)>,
    cost: Option<ExactDecimal>,
}

/// One stored metric.
struct Metric {
    metric: BillingMetric,
    quantity: ExactDecimal,
    cost: Option<ExactDecimal>,
    order: i64,
}

impl Aggregate {
    fn add_metric(&mut self, row: &Metric) {
        if let Some(cost) = &row.cost {
            match &mut self.cost {
                Some(sum) => sum.add(cost),
                None => self.cost = Some(cost.clone()),
            }
        }
        match self.metrics.iter_mut().find(|(metric, ..)| *metric == row.metric) {
            Some((_, quantity, first)) => {
                quantity.add(&row.quantity);
                *first = row.order.min(*first);
            }
            None => self.metrics.push((row.metric, row.quantity.clone(), row.order)),
        }
    }

    fn finish(mut self, group: String) -> anyhow::Result<UsageOverviewRecord> {
        self.metrics.sort_by(|(left, _, first), (right, _, second)| {
            first
                .cmp(second)
                .then_with(|| locale_compare(left.as_str(), right.as_str()))
        });
        Ok(UsageOverviewRecord {
            group,
            requests: safe_count(self.requests, "Usage overview requests")?,
            metrics: self
                .metrics
                .into_iter()
                .map(|(metric, quantity, _)| UsageOverviewMetric {
                    metric,
                    quantity: quantity.to_decimal_string(),
                })
                .collect(),
            cost: self.cost.map(|cost| cost.to_decimal_string()),
        })
    }
}

/// The axes in the order of [`Bucket::groups`], and of its facets without the
/// first one.
const AXES: usize = 5;

/// What a key, an upstream or a model means for the request.
#[derive(Clone, Copy)]
struct KeyFacts {
    user: usize,
    is_owned: bool,
    is_visible: bool,
    passes: bool,
}

#[derive(Clone, Copy)]
struct UpstreamFacts {
    value: usize,
    is_visible: bool,
    passes: bool,
}

#[derive(Default)]
struct Bucket {
    hours: Option<Hours>,
    /// Per axis by the number of its value.
    groups: [HashMap<usize, Aggregate>; AXES],
    facets: [Vec<bool>; AXES],
}

/// The rows read so far. Users are numbered like the other columns, by their
/// ids as text.
struct Reader<'q> {
    query: &'q UsageOverviewQuery,
    owners: HashMap<String, i64>,
    hours: Column,
    keys: Column,
    models: Column,
    upstreams: Column,
    upstream_values: Column,
    users: Column,
    hour_buckets: PerId<usize>,
    key_facts: PerId<KeyFacts>,
    model_passes: PerId<bool>,
    upstream_facts: PerId<UpstreamFacts>,
    bucket_index: HashMap<OverviewBucketId, usize>,
    buckets: Vec<Bucket>,
}

/// Where a row counts: its bucket and its value on every axis, `None` on that
/// of the keys if the actor does not own its key. Without a place it is only
/// known to exist.
struct Place {
    bucket: usize,
    axes: Option<[Option<usize>; AXES]>,
}

impl<'q> Reader<'q> {
    fn new(ctx: &Ctx<'_>, query: &'q UsageOverviewQuery) -> anyhow::Result<Self> {
        Ok(Self {
            query,
            owners: key_owners(ctx)?,
            hours: Column::default(),
            keys: Column::default(),
            models: Column::default(),
            upstreams: Column::default(),
            upstream_values: Column::default(),
            users: Column::default(),
            hour_buckets: PerId::default(),
            key_facts: PerId::default(),
            model_passes: PerId::default(),
            upstream_facts: PerId::default(),
            bucket_index: HashMap::new(),
            buckets: Vec::new(),
        })
    }

    /// `None` for a row the actor may not see. The row begins with its key,
    /// model, upstream and hour.
    fn place(&mut self, row: &Row<'_>) -> anyhow::Result<Option<Place>> {
        let query = self.query;
        let key_name = row.get_ref(0)?.as_str()?;
        let key = self.keys.id(key_name);
        let key_facts = self.key_facts.get(key, || {
            let owner = self.owners.get(key_name).copied();
            let user_id = owner.unwrap_or(TOKEN_USAGE_UNATTRIBUTED_USER_ID);
            Ok(KeyFacts {
                user: self.users.id(&user_id.to_string()),
                is_owned: owner == Some(query.actor_user_id),
                is_visible: query.is_admin || query.visible_user_ids.contains(&user_id),
                passes: passes(&query.filters.user_ids, &user_id) && passes(&query.filters.key_ids, key_name),
            })
        })?;
        let upstream_id = row.get_ref(2)?.as_str_or_null()?;
        let is_visible = upstream_id.is_some_and(|id| query.visible_upstreams.iter().any(|known| known == id));
        let upstream_id = upstream_id.filter(|_| is_visible || query.is_admin || !query.hides_upstreams);
        // No upstream has an id of this kind.
        let upstream = self.upstreams.id(upstream_id.unwrap_or("\0"));
        let upstream_facts = self.upstream_facts.get(upstream, || {
            let value = upstream_id.map_or_else(
                || USAGE_WITHOUT_UPSTREAM_DIMENSION_VALUE.to_owned(),
                |id| format!("{USAGE_UPSTREAM_DIMENSION_PREFIX}{id}"),
            );
            Ok(UpstreamFacts {
                value: self.upstream_values.id(&value),
                is_visible,
                passes: passes(&query.filters.upstreams, value.as_str()),
            })
        })?;
        if !key_facts.is_visible && !upstream_facts.is_visible {
            return Ok(None);
        }
        let model_name = row.get_ref(1)?.as_str()?;
        let model = self.models.id(model_name);
        let model_passes = self
            .model_passes
            .get(model, || Ok(passes(&query.filters.models, model_name)))?;
        let hour_name = row.get_ref(3)?.as_str()?;
        let hour = self.hours.id(hour_name);
        let bucket = self.hour_buckets.get(hour, || {
            let id = bucket_of_hour(&query.bucket, &query.hourly_buckets, hour_name)?;
            Ok(*self.bucket_index.entry(id).or_insert_with(|| {
                self.buckets.push(Bucket::default());
                self.buckets.len() - 1
            }))
        })?;
        let seen = &mut self.buckets[bucket];
        Hours::add(&mut seen.hours, &self.hours, hour);
        let axes = [
            Some(0),
            key_facts.is_owned.then_some(key),
            Some(key_facts.user),
            Some(model),
            Some(upstream_facts.value),
        ];
        for (facets, value) in seen.facets.iter_mut().zip(axes) {
            let Some(value) = value else { continue };
            if facets.len() <= value {
                facets.resize(value + 1, false);
            }
            facets[value] = true;
        }
        let is_counted = key_facts.passes && upstream_facts.passes && model_passes;
        Ok(Some(Place {
            bucket,
            axes: is_counted.then_some(axes),
        }))
    }

    fn add(&mut self, place: Place, add: impl Fn(&mut Aggregate) -> anyhow::Result<()>) -> anyhow::Result<()> {
        let Some(axes) = place.axes else { return Ok(()) };
        for (groups, value) in self.buckets[place.bucket].groups.iter_mut().zip(axes) {
            if let Some(value) = value {
                add(groups.entry(value).or_default())?;
            }
        }
        Ok(())
    }

    fn finish(self) -> anyhow::Result<Vec<UsageOverviewResult>> {
        let columns = [
            None,
            Some(&self.keys),
            Some(&self.users),
            Some(&self.models),
            Some(&self.upstream_values),
        ];
        let name = &|axis: usize, value: usize| columns[axis].map_or("all", |column| column.name(value)).to_owned();
        let mut results = Vec::with_capacity(self.buckets.len());
        for bucket in self.buckets {
            let hours = bucket.hours.expect("a bucket is made for a row");
            let mut axes: [Vec<UsageOverviewRecord>; AXES] = Default::default();
            let mut groups: Vec<_> = bucket.groups.into_iter().enumerate().collect();
            // What is wrong is told of the first group by the name of its axis.
            groups.sort_by_key(|(axis, _)| ["none", "keyId", "userId", "model", "upstream"][*axis]);
            for (axis, groups) in groups {
                let named: BTreeMap<String, Aggregate> = groups
                    .into_iter()
                    .map(|(value, aggregate)| (name(axis, value), aggregate))
                    .collect();
                let mut records = named
                    .into_iter()
                    .map(|(group, aggregate)| aggregate.finish(group))
                    .collect::<anyhow::Result<Vec<_>>>()?;
                records.sort_by(|left, right| locale_compare(&left.group, &right.group));
                axes[axis] = records;
            }
            let [none, key_id, user_id, model, upstream] = axes;
            let facet = |axis: usize| {
                let values = bucket.facets[axis].iter().enumerate();
                values
                    .filter(|(_, is_seen)| **is_seen)
                    .map(move |(value, _)| name(axis, value))
            };
            let mut user_ids = facet(2).map(|id| id.parse()).collect::<Result<Vec<i64>, _>>()?;
            user_ids.sort_unstable();
            results.push(UsageOverviewResult {
                first_hour: self.hours.name(hours.first).to_owned(),
                last_hour: self.hours.name(hours.last).to_owned(),
                axes: UsageOverviewAxes {
                    none,
                    key_id,
                    user_id,
                    model,
                    upstream,
                },
                dimension_values: UsageDimensionValues {
                    key_ids: sorted_code_units(facet(1).collect()),
                    user_ids,
                    models: sorted_code_units(facet(3).collect()),
                    upstreams: sorted_code_units(facet(4).collect()),
                },
            });
        }
        results.sort_by(|left, right| locale_compare(&left.first_hour, &right.first_hour));
        Ok(results)
    }
}

/// `querySqlUsageOverview`: the authorized usage of `[start, end)` per time
/// bucket, aggregated along every axis.
pub(crate) fn query_usage_overview(
    ctx: &Ctx<'_>,
    query: &UsageOverviewQuery,
) -> anyhow::Result<Vec<UsageOverviewResult>> {
    ctx.atomic(|| {
        let mut reader = Reader::new(ctx, query)?;
        let scoped = query.owned_keys_only;
        let range = range_binds(query.actor_user_id, &query.start, &query.end, scoped);

        let mut stmt = ctx.conn.prepare_cached(&format!(
            "/* usage-overview-requests */ SELECT key_id, model, upstream, hour, requests FROM usage_requests WHERE {}",
            scoped_range("usage_requests", scoped)
        ))?;
        let mut rows = stmt.query(params_from_iter(&range))?;
        while let Some(row) = rows.next()? {
            let Some(place) = reader.place(row)? else { continue };
            let requests: i64 = row.get(4)?;
            reader.add(place, |aggregate| {
                aggregate.requests = aggregate
                    .requests
                    .checked_add(requests)
                    .ok_or_else(|| anyhow::anyhow!("Usage overview requests exceeds the safe integer range"))?;
                Ok(())
            })?;
        }

        let mut stmt = ctx.conn.prepare_cached(&format!(
            "/* usage-overview-metrics */ SELECT key_id, model, upstream, hour, metric, quantity, unit_price, usage.rowid FROM usage WHERE {}",
            scoped_range("usage", scoped)
        ))?;
        let mut rows = stmt.query(params_from_iter(&range))?;
        while let Some(row) = rows.next()? {
            let Some(place) = reader.place(row)? else { continue };
            // Every visible metric must be a sound one, counted or not.
            let metric = read_metric(
                row.get_ref(4)?.as_str()?,
                row.get_ref(5)?.as_str()?,
                row.get_ref(6)?.as_str_or_null()?,
                row.get(7)?,
            )?;
            reader.add(place, |aggregate| {
                aggregate.add_metric(&metric);
                Ok(())
            })?;
        }
        reader.finish()
    })
}

fn read_metric(metric: &str, quantity: &str, unit_price: Option<&str>, order: i64) -> anyhow::Result<Metric> {
    let known = (
        BillingMetric::from_name(metric),
        ExactDecimal::parse_canonical(quantity),
        unit_price.map(ExactDecimal::parse_canonical),
    );
    let (metric, quantity, unit_price) = match known {
        (Some(metric), Some(quantity), None) => (metric, quantity, None),
        (Some(metric), Some(quantity), Some(Some(unit_price))) => (metric, quantity, Some(unit_price)),
        _ => (
            parse_stored_metric(metric, quantity, unit_price)?,
            ExactDecimal::parse(quantity, "usage metric quantity")?,
            unit_price
                .map(|price| ExactDecimal::parse(price, "usage metric unit price"))
                .transpose()?,
        ),
    };
    Ok(Metric {
        metric,
        cost: unit_price.map(|unit_price| quantity.times(&unit_price)),
        quantity,
        order,
    })
}
