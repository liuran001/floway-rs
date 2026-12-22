//! What a seat may still use, of which Copilot tells in two ways that agree
//! field by field: the headers `x-quota-snapshot-<id>` of every successful
//! answer to a request, ahead of a stream too, and `GET /copilot_internal/user`
//! at GitHub, which an operator or a scheduled task asks. Port of
//! `upstreams/copilot/runtime/src/quota.ts` and of `copilotMetrics` in
//! `shared/src/upstream-metrics.ts`.
//!
//! ```text
//! x-quota-snapshot-chat: ent=-1&ov=0.0&ovPerm=false&rem=100.0&rst=2026-09-01T00%3A00%3A00Z&totRem=-1
//! x-quota-snapshot-premium_interactions: ent=10000000&ov=0.0&ovPerm=true&rem=97.1&rst=2026-09-01T00%3A00%3A00Z&totRem=9719759.1
//! ```
//!
//! - <https://github.com/github/gh-aw-firewall/blob/e2753f92d37d1c1b7f62bde61ab929cf0798571b/containers/api-proxy/billing-headers.js>
//! - <https://github.com/microsoft/vscode/blob/7234ef01c2cace7cfa911d792ce9c5b1f333fca5/extensions/copilot/src/platform/chat/common/chatQuotaServiceImpl.ts#L85-L153>

use anyhow::{Result, bail};
use floway_http::{Fetcher, HttpError, HttpHeaders, HttpResponse};
use floway_json::date::{self, iso_string};
use floway_json::string::trim;
use floway_json::{js_number, read_finite, to_number};
use floway_upstream_runtime::services::{UpstreamMetricObservation, UpstreamRuntimeRepo, record_upstream_metrics};
use serde_json::{Map, Value, json};

use crate::config::CopilotUpstreamConfig;
use crate::github::internal_request;
use crate::state::{CopilotState, resolve_unlimited};

const HEADER_PREFIX: &str = "x-quota-snapshot-";

/// `CopilotQuotaDetail`: one of the quotas of a seat. One with `unlimited` has
/// no limit, and one with neither that nor an entitlement above 0 is not the
/// seat's at all, rather than used up.
struct Detail {
    entitlement: f64,
    overage_count: f64,
    is_overage_permitted: bool,
    percent_remaining: f64,
    remaining: f64,
    is_unlimited: bool,
}

/// `CopilotQuotaSnapshot`: the quotas by their ids, when they were told and
/// when they begin anew, as text.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    observed_at: i64,
    reset_at: Option<String>,
    quotas: Map<String, Value>,
}

/// `isUnsafeQuotaId`: also names that objects of JavaScript give a meaning.
fn is_unsafe_id(id: &str) -> bool {
    matches!(id, "" | "__proto__" | "constructor" | "prototype")
}

/// `resetInstantOrNull`: some seats are told an empty time.
fn reset_instant(told: Option<&str>) -> Option<String> {
    let told = told.filter(|told| !trim(told).is_empty())?;
    date::parse(told).map(|_| told.to_owned())
}

impl Snapshot {
    fn new(now: i64) -> Self {
        Self {
            observed_at: now,
            reset_at: None,
            quotas: Map::new(),
        }
    }

    fn insert(&mut self, id: String, detail: &Detail) {
        let detail = json!({
            "entitlement": js_number(detail.entitlement),
            "overage_count": js_number(detail.overage_count),
            "overage_permitted": detail.is_overage_permitted,
            "percent_remaining": js_number(detail.percent_remaining),
            "quota_remaining": js_number(detail.remaining),
            "unlimited": detail.is_unlimited,
        });
        self.quotas.insert(id, detail);
    }

    /// `None` if nothing was told, which must not take the place of what was
    /// told before.
    fn told(self) -> Option<Self> {
        (!self.quotas.is_empty()).then_some(self)
    }

    pub fn to_value(&self) -> Value {
        json!({ "observed_at": iso_string(self.observed_at), "reset_at": self.reset_at, "quotas": self.quotas })
    }

    /// `copilotMetrics`.
    /// <https://github.com/github/copilot-sdk/blob/6be623b01b194a61466385e3f708639ec98ce8ac/nodejs/src/generated/rpc.ts#L6572>
    fn metrics(&self) -> Vec<UpstreamMetricObservation> {
        let mut metrics = Vec::new();
        for (id, detail) in &self.quotas {
            let number = |key: &str| detail.get(key).and_then(read_finite).unwrap_or_default();
            let entitlement = number("entitlement");
            if detail["unlimited"] == true || entitlement == 0.0 {
                continue;
            }
            for (name, value) in [
                ("quota.remaining", number("quota_remaining")),
                ("quota.entitlement", entitlement),
            ] {
                metrics.push(UpstreamMetricObservation {
                    name: name.to_owned(),
                    labels: json!({ "quota": id }),
                    value,
                });
            }
        }
        metrics
    }
}

/// `parseQuotaDetail`: only what states every number, as zero would be taken
/// for a quota that is used up.
fn read_detail(told: &str) -> Result<Option<(Detail, Option<String>)>> {
    let told = told.strip_prefix('?').unwrap_or(told);
    let fields: Vec<_> = url::form_urlencoded::parse(told.as_bytes()).collect();
    let field = |key: &str| {
        let field = fields.iter().find(|(name, _)| name == key);
        field.map(|(_, value)| &**value)
    };
    let number = |key: &str| field(key).map(to_number).filter(|number| number.is_finite());
    let numbers = (number("ent"), number("ov"), number("rem"), number("totRem"));
    let (Some(entitlement), Some(overage_count), Some(percent_remaining), Some(remaining)) = numbers else {
        return Ok(None);
    };
    let detail = Detail {
        entitlement,
        overage_count,
        is_overage_permitted: field("ovPerm") == Some("true"),
        percent_remaining,
        remaining,
        is_unlimited: resolve_unlimited(entitlement, false)?,
    };
    Ok(Some((detail, reset_instant(field("rst")))))
}

/// `parseCopilotQuotaHeaders`. Refusals and the list of models state none.
pub fn read_headers(headers: &HttpHeaders, now: i64) -> Result<Option<Snapshot>> {
    let mut snapshot = Snapshot::new(now);
    for (name, value) in headers
        .iter()
        .filter_map(|header| Some((&header.name, header.plain_value()?)))
    {
        let name = name.to_ascii_lowercase();
        let Some(id) = name.strip_prefix(HEADER_PREFIX).filter(|id| !is_unsafe_id(id)) else {
            continue;
        };
        if let Some((detail, reset_at)) = read_detail(value)? {
            snapshot.insert(id.to_owned(), &detail);
            snapshot.reset_at = snapshot.reset_at.or(reset_at);
        }
    }
    Ok(snapshot.told())
}

/// `fetchCopilotUsage`.
pub async fn fetch_usage(
    github_host: &str,
    github_token: &str,
    fetcher: &dyn Fetcher,
) -> Result<HttpResponse, HttpError> {
    let request = internal_request(github_host, "user", github_token);
    fetcher.fetch(request).await
}

/// `projectCopilotUsageResponse`: the quotas in an answer to [`fetch_usage`],
/// any field of which may be absent. Seats from before GitHub counted in
/// credits state `limited_user_quotas` instead, which are not read.
///
/// - <https://github.com/TopiCsarno/yapcap/blob/152ea67c3abd44776268627d58533003099da951/fixtures/copilot/copilot_user_response.json>
/// - <https://github.com/bugwz/AIMeter/blob/b93c15558863c3eb3fe1a0e71197c233343c9400/docs/providers/copliot/demo.free.json>
pub fn read_usage(usage: &Value, now: i64) -> Result<Option<Snapshot>> {
    if usage.is_null() {
        bail!("Cannot read properties of null (reading 'quota_snapshots')");
    }
    let mut snapshot = Snapshot::new(now);
    let quotas = usage.get("quota_snapshots").and_then(Value::as_object);
    for (id, told) in quotas.into_iter().flatten().filter(|(id, _)| !is_unsafe_id(id)) {
        let number = |key: &str| told.get(key).and_then(read_finite);
        let is_set = |key: &str| told.get(key) == Some(&Value::Bool(true));
        let (Some(entitlement), Some(remaining)) = (number("entitlement"), number("quota_remaining")) else {
            continue;
        };
        let percent_remaining = number("percent_remaining").unwrap_or(if entitlement > 0.0 {
            remaining / entitlement * 100.0
        } else {
            0.0
        });
        let detail = Detail {
            entitlement,
            overage_count: number("overage_count").unwrap_or_default(),
            is_overage_permitted: is_set("overage_permitted"),
            percent_remaining,
            remaining,
            is_unlimited: resolve_unlimited(entitlement, is_set("unlimited"))?,
        };
        snapshot.insert(id.clone(), &detail);
    }
    snapshot.reset_at = reset_instant(usage.get("quota_reset_date_utc").and_then(Value::as_str));
    Ok(snapshot.told())
}

/// `projectCopilotSeat`: the plan in an answer to [`fetch_usage`], the only
/// place that names it. Free seats and those for education are told by the SKU.
/// <https://github.com/microsoft/vscode/blob/b285c0292b56772e2784d014ac1dbcf809c58a17/src/vs/workbench/services/chat/common/chatEntitlementService.ts#L1013-L1030>
pub fn read_seat(usage: &Value, now: i64) -> Option<Value> {
    let text = |key: &str| usage.get(key).and_then(Value::as_str).filter(|text| !text.is_empty());
    let (plan, sku) = (text("copilot_plan"), text("access_type_sku"));
    let seat = || json!({ "observed_at": iso_string(now), "plan": plan, "sku": sku });
    plan.or(sku).map(|_| seat())
}

/// Keeps `data` under `key`, and that it was told at `fetched_at`.
async fn put(
    repo: &dyn UpstreamRuntimeRepo,
    upstream_id: &str,
    key: &'static str,
    fetched_at: i64,
    data: Value,
) -> Result<()> {
    let entry = json!({ "fetchedAt": fetched_at, "data": data });
    let keep = move |current: Value, _| Ok(CopilotState::read(&current)?.with(key, entry.clone()));
    repo.save_state(upstream_id, Box::new(keep)).await
}

/// `putCopilotSeat`.
pub async fn put_seat(repo: &dyn UpstreamRuntimeRepo, upstream_id: &str, seat: Value) -> Result<()> {
    put(repo, upstream_id, "seat", repo.now_ms(), seat).await
}

/// `putCopilotQuota`.
pub async fn put_quota(repo: &dyn UpstreamRuntimeRepo, upstream_id: &str, snapshot: &Snapshot) -> Result<()> {
    let at = snapshot.observed_at;
    put(repo, upstream_id, "quotaSnapshot", at, snapshot.to_value()).await?;
    record_upstream_metrics(repo, upstream_id, &snapshot.metrics(), at).await
}

/// Asks for the quotas and the plan of a seat, and keeps what it is told.
pub async fn refresh(
    config: &CopilotUpstreamConfig,
    fetcher: &dyn Fetcher,
    repo: &dyn UpstreamRuntimeRepo,
    upstream_id: &str,
) -> Result<()> {
    let response = fetch_usage(&config.github_host, &config.github_token, fetcher).await?;
    let status = response.status;
    let body = response.body.text().await?;
    if !(200..300).contains(&status) {
        let start = floway_json::string::truncated(&body, 256).unwrap_or(body);
        bail!("Copilot usage returned {status}: {start}");
    }
    let usage = floway_json::parse_as_js(&body)?;
    let now = repo.now_ms();
    let snapshot = read_usage(&usage, now)?;
    let seat = read_seat(&usage, now);
    if let Some(snapshot) = snapshot {
        put_quota(repo, upstream_id, &snapshot).await?;
    }
    if let Some(seat) = seat {
        put_seat(repo, upstream_id, seat).await?;
    }
    Ok(())
}
