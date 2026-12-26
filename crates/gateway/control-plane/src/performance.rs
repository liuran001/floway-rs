//! Port of `gateway/control-plane/src/{performance,upstream-metrics}/routes.ts`.

use std::collections::HashMap;

use axum::extract::State;
use floway_gateway_access_control::{AccessPermission, AccessRequirement, AccessScope};
use floway_gateway_contracts::metrics::parse_metrics_hour;
use floway_gateway_contracts::metrics_time::{MetricsBucket, MetricsZone};
use floway_gateway_contracts::performance::{
    PerformanceGroupBy, PerformanceMetric, PerformanceOverviewFilters, PerformanceSliceRecord, percentile_from_buckets,
};
use floway_gateway_repo::Ctx;
use floway_gateway_repo::monitoring::{OverviewBucket, PerformanceOverviewQuery, PerformanceSliceQuery};
use floway_gateway_runtime::Caller;
use floway_json::date::iso_string;
use floway_json::js_number;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::access_control::check::check_many;
use crate::http::{Answer, Fault, Query, Service, bad_request, checked, not_found, ok};
use crate::schemas;
use crate::shared::monitoring::{Identity, Slices, Window, WindowQuery, object, shift_hour};

#[derive(Deserialize)]
pub struct OverviewQuery {
    #[serde(flatten)]
    window: WindowQuery,
    group_by: Option<PerformanceGroupBy>,
    format: Option<String>,
    dimension: Option<PerformanceGroupBy>,
    cursor: Option<String>,
    #[serde(default)]
    filter_model: Vec<String>,
    #[serde(default)]
    filter_upstream: Vec<String>,
    #[serde(default)]
    filter_operation: Vec<String>,
    #[serde(default)]
    filter_runtime_location: Vec<String>,
    #[serde(default)]
    filter_user_id: Vec<String>,
    #[serde(default)]
    filter_key_id: Vec<String>,
}

#[derive(Deserialize)]
pub struct MetricsQuery {
    upstream_id: String,
    start: i64,
    end: i64,
    step: i64,
}

checked! {
    OverviewQuery: schemas::performance_query(),
    MetricsQuery: schemas::upstream_metrics_query(),
}

/// What a request asks for, besides the time.
struct Asked {
    group_by: PerformanceGroupBy,
    dimension: PerformanceGroupBy,
    filters: PerformanceOverviewFilters,
    cursor: Option<String>,
    now_hour: String,
}

impl Asked {
    /// The summary is that of everyone's requests, unless something narrows
    /// them. Keys are always the caller's own.
    fn has_global_summary(&self, identity: &Identity) -> bool {
        !identity.actor.is_admin
            && self.group_by != PerformanceGroupBy::KeyId
            && self.filters == PerformanceOverviewFilters::default()
    }
}

fn global_summary_wire(record: &PerformanceSliceRecord) -> Value {
    let percentile = |metric: PerformanceMetric, percentile: f64| {
        let buckets = record.buckets.iter().filter(|bucket| bucket.metric == metric);
        percentile_from_buckets(buckets, percentile).map(js_number)
    };
    use PerformanceMetric::{TpotUs, TtftMs};
    json!({
        "group": record.group,
        "requests": record.requests,
        "errors": record.errors,
        "ttftSamples": record.ttft_samples,
        "tpotSamples": record.tpot_samples,
        "neutral": record.neutral,
        "bucket": "all",
        "ttftMsP50": percentile(TtftMs, 0.5),
        "ttftMsP95": percentile(TtftMs, 0.95),
        "ttftMsP99": percentile(TtftMs, 0.99),
        "tpotUsP50": percentile(TpotUs, 0.5),
        "tpotUsP95": percentile(TpotUs, 0.95),
        "tpotUsP99": percentile(TpotUs, 0.99),
    })
}

/// The bounds of the buckets of histograms, which the rows name by their place.
#[derive(Default)]
struct Edges {
    ttft: Bounds,
    tpot: Bounds,
}

#[derive(Default)]
struct Bounds {
    all: Vec<(i64, Option<i64>)>,
    /// By their lower bound.
    places: HashMap<i64, usize>,
}

impl Bounds {
    fn place(&mut self, lower: i64, upper: Option<i64>) -> usize {
        *self.places.entry(lower).or_insert_with(|| {
            self.all.push((lower, upper));
            self.all.len() - 1
        })
    }
}

impl Edges {
    fn encode(&mut self, record: &PerformanceSliceRecord) -> Value {
        let (mut ttft, mut tpot) = (Vec::new(), Vec::new());
        for bucket in &record.buckets {
            let (bounds, counts) = match bucket.metric {
                PerformanceMetric::TtftMs => (&mut self.ttft, &mut ttft),
                PerformanceMetric::TpotUs => (&mut self.tpot, &mut tpot),
            };
            counts.push((bounds.place(bucket.lower, bucket.upper), bucket.count));
        }
        json!({
            "group": record.group,
            "requests": record.requests,
            "errors": record.errors,
            "ttftSamples": record.ttft_samples,
            "tpotSamples": record.tpot_samples,
            "neutral": record.neutral,
            "ttft": ttft,
            "tpot": tpot,
        })
    }
}

/// `format=buckets`: histograms, for a client that puts slices together.
fn slices(repo: Ctx<'_>, identity: &Identity, window: &Window, asked: Asked) -> Result<Value, Fault> {
    let hours = window.bucket.hours();
    let hours = hours.ok_or_else(|| bad_request("Performance queries require fixed-width buckets"))?;
    let previous = asked.cursor.as_deref();
    if previous.is_some_and(|cursor| parse_metrics_hour(cursor).is_err()) {
        return Err(bad_request("Cursor must be a valid UTC hour"));
    }
    let grid = OverviewBucket::Grid {
        origin: window.start.clone(),
        hours,
    };
    let plan = Slices::plan(window, &asked.now_hour, previous, &grid)?;
    let has_summary = asked.dimension == asked.group_by;
    let is_summary_global = has_summary && asked.has_global_summary(identity);
    let owned_keys_only = asked.group_by == PerformanceGroupBy::KeyId;
    let query = PerformanceSliceQuery {
        actor_user_id: identity.actor.id,
        is_admin: identity.actor.is_admin,
        visible_user_ids: identity.sorted_user_ids(),
        visible_upstreams: identity.sorted_upstream_ids(),
        hides_upstreams: true,
        start: plan.scan_start.clone(),
        end: plan.window_end.clone(),
        filters: asked.filters,
        dimension: asked.dimension,
        owned_keys_only,
        bucket: grid.clone(),
        hourly_buckets: plan.hourly_buckets.clone(),
        include_totals: has_summary && !is_summary_global,
        include_facets: has_summary,
    };
    let found = match plan.is_empty() {
        true => Vec::new(),
        false => repo.performance().query_slices(&query)?,
    };
    let global = match is_summary_global && window.start < plan.window_end {
        false => Vec::new(),
        true => repo.performance().query_slices(&PerformanceSliceQuery {
            start: window.start.clone(),
            is_admin: true,
            dimension: PerformanceGroupBy::None,
            bucket: OverviewBucket::All,
            hourly_buckets: Vec::new(),
            include_totals: false,
            include_facets: false,
            ..query
        })?,
    };

    let mut edges = Edges::default();
    let key_order = identity.key_order();
    let (mut user_ids, mut upstream_ids) = (Vec::new(), Vec::new());
    let mut buckets = Vec::with_capacity(found.len());
    for mut slice in found {
        user_ids.extend(&slice.dimension_values.user_ids);
        upstream_ids.extend(slice.dimension_values.upstreams.iter().cloned());
        let groups = slice.rows.iter().map(|row| &row.group);
        match asked.dimension {
            PerformanceGroupBy::UserId => user_ids.extend(groups.filter_map(|id| id.parse::<i64>().ok())),
            PerformanceGroupBy::Upstream => upstream_ids.extend(groups.cloned()),
            _ => {}
        }
        // The bounds are numbered in the order of the query.
        let mut rows: Vec<_> = slice.rows.iter().map(|row| (&row.group, edges.encode(row))).collect();
        if asked.dimension == PerformanceGroupBy::KeyId {
            rows.sort_by(|(left, _), (right, _)| key_order.compare(left, right));
        }
        key_order.sort(&mut slice.dimension_values.key_ids);
        let mut bucket = json!({
            "bucket": grid.key(&slice.first_hour)?,
            "start": slice.first_hour,
            "end": shift_hour(&slice.last_hour, 1)?,
            "rows": rows.into_iter().map(|(_, row)| row).collect::<Vec<_>>(),
        });
        if let Some(total) = &slice.total {
            bucket["total"] = edges.encode(total);
        }
        bucket["dimensionValues"] = json!(slice.dimension_values);
        buckets.push(bucket);
    }
    let mut response = object(json!({
        "start": plan.scan_start,
        "end": plan.window_end,
        "cursor": plan.cursor,
        "reset": plan.reset,
        "buckets": buckets,
        "edges": { "ttft_ms": edges.ttft.all, "tpot_us": edges.tpot.all },
    }));
    response.extend(identity.visibility(owned_keys_only));
    response.insert("users".to_owned(), identity.users_wire(&user_ids).into());
    response.insert("keys".to_owned(), identity.keys_wire().into());
    let upstreams = identity.upstreams_wire(&upstream_ids.into_iter().collect());
    response.insert("upstreams".to_owned(), upstreams.into());
    if is_summary_global {
        let summary = global.first().and_then(|slice| slice.rows.first());
        response.insert("globalSummary".to_owned(), summary.map(global_summary_wire).into());
    }
    Ok(response.into())
}

fn percentiles(repo: Ctx<'_>, identity: &Identity, window: Window, asked: Asked) -> Result<Value, Fault> {
    let has_global_summary = asked.has_global_summary(identity);
    let zone = window.time_zone;
    let zone = zone.unwrap_or(MetricsZone::OffsetMinutes(window.timezone_offset_minutes));
    let bucket = MetricsBucket::new(window.bucket, zone, &window.start)?;
    let query = PerformanceOverviewQuery {
        actor_user_id: identity.actor.id,
        is_admin: identity.actor.is_admin,
        visible_user_ids: identity.sorted_user_ids(),
        visible_upstreams: identity.sorted_upstream_ids(),
        hides_upstreams: true,
        start: window.start,
        end: window.end,
        group_by: asked.group_by,
        filters: asked.filters,
        bucket_for_hour: |hour: &str| Ok(bucket.of(hour)?),
    };
    let mut overview = repo.performance().query_overview(&query)?;
    if has_global_summary {
        let global = repo.performance().query_overview(&PerformanceOverviewQuery {
            is_admin: true,
            visible_user_ids: Vec::new(),
            visible_upstreams: Vec::new(),
            group_by: PerformanceGroupBy::Model,
            ..query
        })?;
        overview.axes.none = global.axes.none;
    }
    let key_order = identity.key_order();
    (overview.axes.key_id).sort_by(|left, right| key_order.compare(&left.group, &right.group));
    if asked.group_by == PerformanceGroupBy::KeyId {
        overview.series.sort_by(|left, right| {
            let by_bucket = left.bucket.cmp(&right.bucket);
            by_bucket.then_with(|| key_order.compare(&left.group, &right.group))
        });
    }
    key_order.sort(&mut overview.dimension_values.key_ids);
    let users = identity.users_wire(&overview.dimension_values.user_ids);
    let upstream_ids = overview.dimension_values.upstreams.iter().cloned().collect();
    let mut response = object(serde_json::to_value(overview)?);
    response.insert("users".to_owned(), users.into());
    response.insert("keys".to_owned(), identity.keys_wire().into());
    response.insert("upstreams".to_owned(), identity.upstreams_wire(&upstream_ids).into());
    Ok(response.into())
}

pub async fn overview(State(control_plane): Service, caller: Caller, Query(query): Query<OverviewQuery>) -> Answer {
    let window = query.window.read()?;
    let mut now_hour = iso_string(control_plane.repo.now_ms());
    now_hour.truncate(13);
    let group_by = query.group_by.unwrap_or(PerformanceGroupBy::Model);
    let asked = Asked {
        group_by,
        dimension: query.dimension.unwrap_or(group_by),
        filters: PerformanceOverviewFilters {
            key_ids: query.filter_key_id,
            user_ids: query.filter_user_id.iter().filter_map(|id| id.parse().ok()).collect(),
            models: query.filter_model,
            upstreams: query.filter_upstream,
            operations: query.filter_operation,
            runtime_locations: query.filter_runtime_location,
        },
        cursor: query.cursor,
        now_hour,
    };
    let overview = control_plane.call(move |repo| {
        let identity = Identity::load(repo, caller.user)?;
        identity.check_key_filter(&asked.filters.key_ids)?;
        match query.format {
            Some(_) => slices(repo, &identity, &window, asked),
            None => percentiles(repo, &identity, window, asked),
        }
    });
    ok(&overview.await?)
}

pub async fn upstream_metrics(
    State(control_plane): Service,
    caller: Caller,
    Query(query): Query<MetricsQuery>,
) -> Answer {
    let MetricsQuery {
        upstream_id,
        start,
        end,
        step,
    } = query;
    let records = control_plane.call(move |repo| {
        let target = AccessScope::Upstream {
            upstream_id: upstream_id.clone(),
        };
        let view = AccessRequirement::Flag(AccessPermission::UpstreamView);
        let is_allowed = check_many(repo, &caller.user, &[(target, view)])? == [true];
        if !is_allowed || repo.upstreams().get_by_id(&upstream_id)?.is_none() {
            return Err(not_found("Upstream not found"));
        }
        Ok(repo.upstream_metrics().query(&upstream_id, start, end, step)?)
    });
    ok(&json!({ "records": records.await?, "start": start, "end": end, "step": step }))
}
