//! Port of `gateway/control-plane/src/{token-usage,search-usage}`.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::str::FromStr as _;

use axum::extract::State;
use floway_gateway_contracts::locale_compare;
use floway_gateway_contracts::metrics::parse_metrics_hour;
use floway_gateway_contracts::metrics_time::BucketGranularity;
use floway_gateway_contracts::usage_metrics::{
    TOKEN_USAGE_UNATTRIBUTED_USER_ID, UsageOverviewFilters, UsageOverviewMetric, UsageRecord, WebSearchUsageRecord,
    usage_upstream_from_dimension_value,
};
use floway_gateway_contracts::web_search::WebSearchBackendName;
use floway_gateway_repo::Ctx;
use floway_gateway_repo::api_keys::ApiKey;
use floway_gateway_repo::monitoring::{OverviewBucket, OverviewCalendar, UsageOverviewQuery};
use floway_gateway_repo::usage::WebSearchUsageFilter;
use floway_gateway_runtime::Caller;
use floway_json::date::iso_string;
use floway_pricing::{DecimalString, PricingError, add_decimal_strings, multiply_decimal_strings};
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::http::{Answer, Fault, Query, Service, bad_request, checked, not_found, ok};
use crate::schemas;
use crate::shared::monitoring::{Identity, MISSING_RANGE, Slices, WindowQuery, keys_wire, shift_hour};

#[derive(Deserialize)]
pub struct UsageQuery {
    start: Option<String>,
    end: Option<String>,
    key_id: Option<String>,
    include_key_metadata: Option<String>,
    include_user_metadata: Option<String>,
    view: String,
}

#[derive(Deserialize)]
pub struct WebSearchQuery {
    #[serde(flatten)]
    usage: UsageQuery,
    backend: Option<String>,
}

#[derive(Deserialize)]
pub struct OverviewQuery {
    #[serde(flatten)]
    window: WindowQuery,
    group_by: Option<String>,
    cursor: Option<String>,
    #[serde(default)]
    filter_model: Vec<String>,
    #[serde(default)]
    filter_upstream: Vec<String>,
    #[serde(default)]
    filter_user_id: Vec<String>,
    #[serde(default)]
    filter_key_id: Vec<String>,
}

checked! {
    UsageQuery: schemas::token_usage_query(),
    WebSearchQuery: schemas::web_search_usage_query(),
    OverviewQuery: schemas::token_usage_overview_query(),
}

/// Whose usage is asked for.
enum View {
    AllByUser { with_users: bool },
    SelfByKey { key_id: Option<String>, with_keys: bool },
}

struct Range {
    start: String,
    end: String,
}

impl UsageQuery {
    fn range(&self) -> Result<Range, Fault> {
        let given = |hour: &Option<String>| hour.clone().filter(|hour| !hour.is_empty());
        match (given(&self.start), given(&self.end)) {
            (Some(start), Some(end)) => Ok(Range { start, end }),
            _ => Err(bad_request(MISSING_RANGE)),
        }
    }

    /// `resolveUsageView`.
    fn view(self) -> Result<View, Fault> {
        let is_on = |flag: Option<String>| flag.as_deref() == Some("1");
        let key_id = self.key_id.filter(|id| !id.is_empty());
        if self.view == "self-by-key" {
            let with_keys = is_on(self.include_key_metadata);
            return Ok(View::SelfByKey { key_id, with_keys });
        }
        match key_id {
            Some(_) => Err(bad_request("key_id is not allowed in all-by-user mode")),
            None => Ok(View::AllByUser {
                with_users: is_on(self.include_user_metadata),
            }),
        }
    }
}

/// `buildKeyToUserMap`: records name the key and not the user.
fn key_to_user(repo: Ctx<'_>) -> anyhow::Result<HashMap<String, i64>> {
    let keys = repo.api_keys().list_including_deleted()?;
    Ok(keys.into_iter().map(|key| (key.id, key.user_id)).collect())
}

/// The keys of the caller, which have the one that is asked for.
fn owned_keys(repo: Ctx<'_>, user_id: i64, key_id: Option<&str>) -> Result<Vec<ApiKey>, Fault> {
    let keys = repo.api_keys().list_by_user_id_including_deleted(user_id)?;
    let is_known = key_id.is_none_or(|id| keys.iter().any(|key| key.id == id));
    is_known.then_some(keys).ok_or_else(|| not_found("Unknown key_id"))
}

fn by_user_wire(identity: &Identity, records: Vec<(i64, Value)>, with_users: bool) -> Value {
    let (user_ids, records): (Vec<_>, Vec<_>) = records.into_iter().unzip();
    match with_users {
        false => records.into(),
        true => json!({ "view": "all-by-user", "records": records, "users": identity.users_wire(&user_ids) }),
    }
}

/// Adds to each record what its key is called.
fn named(mut record: Value, key_id: &str, keys: &[ApiKey]) -> Value {
    let key = keys
        .iter()
        .find(|key| key.id == key_id)
        .expect("only records of these keys");
    record["keyName"] = json!(key.name);
    record["keyCreatedAt"] = json!(key.created_at);
    record
}

// --- Tokens -------------------------------------------------------------------

#[derive(Default)]
struct Total {
    requests: i64,
    metrics: Vec<UsageOverviewMetric>,
    cost: Option<DecimalString>,
}

impl Total {
    fn add(&mut self, record: &UsageRecord) -> Result<(), PricingError> {
        self.requests += record.requests;
        for row in &record.metrics {
            if let Some(price) = &row.unit_price {
                let cost = multiply_decimal_strings(&row.quantity, price)?;
                let known = self.cost.as_deref().unwrap_or("0");
                self.cost = Some(add_decimal_strings(known, &cost)?);
            }
            match self.metrics.iter_mut().find(|known| known.metric == row.metric) {
                Some(known) => known.quantity = add_decimal_strings(&known.quantity, &row.quantity)?,
                None => self.metrics.push(UsageOverviewMetric {
                    metric: row.metric,
                    quantity: row.quantity.clone(),
                }),
            }
        }
        Ok(())
    }
}

/// `aggregateUsage`: by whose they are, model and hour; sorted by hour, whose
/// they are and model.
fn aggregate_tokens<'r, W: Hash + Eq + Copy>(
    records: impl IntoIterator<Item = &'r UsageRecord>,
    whose: impl Fn(&'r UsageRecord) -> W,
    order: impl Fn(W, W) -> Ordering,
    name: &str,
) -> Result<Vec<(W, Value)>, PricingError>
where
    Value: From<W>,
{
    let mut totals = IndexMap::<_, Total>::new();
    for record in records {
        let at = (whose(record), record.model.as_str(), record.hour.as_str());
        totals.entry(at).or_default().add(record)?;
    }
    totals.sort_by(|(left, model, hour), _, (right, other_model, other_hour), _| {
        let by_hour = locale_compare(hour, other_hour);
        by_hour
            .then_with(|| order(*left, *right))
            .then_with(|| locale_compare(model, other_model))
    });
    let wire = |((whose, model, hour), total): ((W, &str, &str), Total)| {
        let record = json!({
            name: Value::from(whose),
            "model": model,
            "hour": hour,
            "requests": total.requests,
            "metrics": total.metrics,
            "cost": total.cost,
        });
        (whose, record)
    };
    Ok(totals.into_iter().map(wire).collect())
}

pub async fn tokens(State(control_plane): Service, caller: Caller, Query(query): Query<UsageQuery>) -> Answer {
    let Range { start, end } = query.range()?;
    let view = query.view()?;
    let usage = control_plane.call(move |repo| match view {
        View::AllByUser { with_users } => {
            let mut records = repo.usage().query(None, &start, &end)?;
            let key_to_user = key_to_user(repo)?;
            let identity = Identity::load(repo, caller.user)?;
            records.retain(|record| identity.sees(&record.key_id, record.upstream.as_deref(), &key_to_user));
            // What a deleted key used belongs to nobody.
            let whose = |record: &UsageRecord| {
                let user_id = key_to_user.get(&record.key_id).copied();
                user_id.unwrap_or(TOKEN_USAGE_UNATTRIBUTED_USER_ID)
            };
            let records = aggregate_tokens(&records, whose, |left, right| left.cmp(&right), "userId")?;
            Ok(by_user_wire(&identity, records, with_users))
        }
        View::SelfByKey { key_id, with_keys } => {
            let keys = owned_keys(repo, caller.user.id, key_id.as_deref())?;
            let ids = key_id.map_or_else(|| keys.iter().map(|key| key.id.clone()).collect(), |id| vec![id]);
            let records = repo.usage().query(Some(&ids), &start, &end)?;
            let records = aggregate_tokens(&records, |record| record.key_id.as_str(), locale_compare, "keyId")?;
            let named = records.into_iter().map(|(key_id, record)| named(record, key_id, &keys));
            let records: Vec<_> = named.collect();
            Ok(match with_keys {
                false => records.into(),
                true => json!({ "view": "self-by-key", "records": records, "keys": keys_wire(&keys) }),
            })
        }
    });
    ok(&usage.await?)
}

pub async fn overview(State(control_plane): Service, caller: Caller, Query(query): Query<OverviewQuery>) -> Answer {
    let mut now_hour = iso_string(control_plane.repo.now_ms());
    now_hour.truncate(13);
    let window = query.window.read()?;
    let overview = control_plane.call(move |repo| {
        let identity = Identity::load(repo, caller.user)?;
        identity.check_key_filter(&query.filter_key_id)?;
        let owned_keys_only = query.group_by.as_deref() == Some("keyId");
        let calendar = |calendar| OverviewBucket::Calendar {
            calendar,
            timezone_offset_minutes: window.timezone_offset_minutes,
        };
        let bucket = match window.bucket {
            BucketGranularity::Month => calendar(OverviewCalendar::Month),
            BucketGranularity::Year => calendar(OverviewCalendar::Year),
            other => other.hours().map_or(OverviewBucket::All, |hours| OverviewBucket::Grid {
                origin: window.start.clone(),
                hours,
            }),
        };
        let cursor = query
            .cursor
            .as_deref()
            .filter(|cursor| parse_metrics_hour(cursor).is_ok());
        let slices = Slices::plan(&window, &now_hour, cursor, &bucket)?;
        let mut found = Vec::new();
        if !slices.is_empty() {
            found = repo.usage().query_overview(&UsageOverviewQuery {
                actor_user_id: identity.actor.id,
                is_admin: identity.actor.is_admin,
                visible_user_ids: identity.sorted_user_ids(),
                visible_upstreams: identity.sorted_upstream_ids(),
                hides_upstreams: true,
                start: slices.scan_start.clone(),
                end: slices.window_end.clone(),
                owned_keys_only,
                filters: UsageOverviewFilters {
                    key_ids: query.filter_key_id,
                    user_ids: query.filter_user_id.iter().filter_map(|id| id.parse().ok()).collect(),
                    models: query.filter_model,
                    upstreams: query.filter_upstream,
                },
                bucket: bucket.clone(),
                hourly_buckets: slices.hourly_buckets,
            })?;
        }
        found.sort_by(|left, right| left.first_hour.cmp(&right.first_hour));
        let (mut user_ids, mut upstream_ids) = (Vec::new(), HashSet::new());
        let key_order = identity.key_order();
        let mut buckets = Vec::with_capacity(found.len());
        for mut found in found {
            (found.axes.key_id).sort_by(|left, right| key_order.compare(&left.group, &right.group));
            key_order.sort(&mut found.dimension_values.key_ids);
            user_ids.extend(&found.dimension_values.user_ids);
            let upstreams = found.dimension_values.upstreams.iter();
            upstream_ids.extend(
                upstreams
                    .filter_map(|value| usage_upstream_from_dimension_value(value))
                    .map(str::to_owned),
            );
            buckets.push(json!({
                "bucket": bucket.key(&found.first_hour)?,
                "start": found.first_hour,
                "end": shift_hour(&found.last_hour, 1)?,
                "axes": found.axes,
                "dimensionValues": found.dimension_values,
            }));
        }
        let mut overview = json!({
            "cursor": slices.cursor,
            "reset": slices.reset,
            "start": slices.scan_start,
            "end": slices.window_end,
            "buckets": buckets,
            "users": identity.users_wire(&user_ids),
            "keys": identity.keys_wire(),
        });
        let fields = overview.as_object_mut().expect("made as an object");
        fields.extend(identity.visibility(owned_keys_only));
        fields.insert("upstreams".to_owned(), identity.upstreams_wire(&upstream_ids).into());
        Ok(overview)
    });
    ok(&overview.await?)
}

// --- Web search ---------------------------------------------------------------

/// Searches and pages together, by backend, whose they are and hour; sorted by
/// hour, whose they are and backend.
fn aggregate_searches<'r, W: Hash + Eq + Copy>(
    records: impl IntoIterator<Item = &'r WebSearchUsageRecord>,
    whose: impl Fn(&'r WebSearchUsageRecord) -> W,
    order: impl Fn(W, W) -> Ordering,
    name: &str,
) -> Vec<(W, Value)>
where
    Value: From<W>,
{
    let mut totals = IndexMap::new();
    for record in records {
        let at = (record.backend.as_str(), whose(record), record.hour.as_str());
        *totals.entry(at).or_insert(0) += record.requests;
    }
    totals.sort_by(|(backend, left, hour), _, (other_backend, right, other_hour), _| {
        let by_hour = locale_compare(hour, other_hour);
        by_hour
            .then_with(|| order(*left, *right))
            .then_with(|| locale_compare(backend, other_backend))
    });
    let wire = |((backend, whose, hour), requests): ((&str, W, &str), i64)| {
        let record = json!({ "backend": backend, name: Value::from(whose), "hour": hour, "requests": requests });
        (whose, record)
    };
    totals.into_iter().map(wire).collect()
}

pub async fn web_search(State(control_plane): Service, caller: Caller, Query(query): Query<WebSearchQuery>) -> Answer {
    let Range { start, end } = query.usage.range()?;
    let backend = query.backend.as_deref().map(WebSearchBackendName::from_str).transpose();
    let backend = backend.map_err(|_| bad_request("backend must be one of 'tavily', 'microsoft-web-iq', 'jina'"))?;
    let view = query.usage.view()?;
    let filter = move |key_id| WebSearchUsageFilter {
        backend,
        key_id,
        action: None,
    };
    let usage = control_plane.call(move |repo| match view {
        View::AllByUser { with_users } => {
            let mut records = repo.web_search_usage().query(&filter(None), &start, &end)?;
            let key_to_user = key_to_user(repo)?;
            let identity = Identity::load(repo, caller.user)?;
            records.retain(|record| identity.sees(&record.key_id, None, &key_to_user));
            let whose = |record: &WebSearchUsageRecord| key_to_user.get(&record.key_id).copied().unwrap_or(0);
            let records = aggregate_searches(&records, whose, |left, right| left.cmp(&right), "userId");
            Ok(by_user_wire(&identity, records, with_users))
        }
        View::SelfByKey { key_id, with_keys } => {
            let keys = owned_keys(repo, caller.user.id, key_id.as_deref())?;
            let mut records = repo.web_search_usage().query(&filter(key_id), &start, &end)?;
            records.retain(|record| keys.iter().any(|key| key.id == record.key_id));
            let records = aggregate_searches(&records, |record| record.key_id.as_str(), locale_compare, "keyId");
            Ok(match with_keys {
                false => records.into_iter().map(|(_, record)| record).collect(),
                true => {
                    let named = records.into_iter().map(|(key_id, record)| named(record, key_id, &keys));
                    json!({
                        "view": "self-by-key",
                        "records": named.collect::<Vec<_>>(),
                        "keys": keys_wire(&keys),
                    })
                }
            })
        }
    });
    ok(&usage.await?)
}
