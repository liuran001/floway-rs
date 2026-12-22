//! What ChatGPT tells of an account's quota with every answer. Port of
//! `quota.ts` in `upstreams/chatgpt/runtime/src` and of `chatgptMetrics` in
//! `shared/src/upstream-metrics.ts`.

use anyhow::{Context as _, Result, anyhow, bail};
use floway_http::HttpHeaders;
use floway_json::date::{self, iso_string};
use floway_json::string::trim;
use floway_json::{js_number, read_finite, to_number};
use floway_upstream_runtime::services::{UpstreamMetricObservation, UpstreamRuntimeRepo, record_upstream_metrics};
use serde_json::{Map, Value, json};

use crate::state::{Account, is_unsafe_key};

/// `ChatGPTQuotaSnapshot`: a reading, as it is stored.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot(pub Map<String, Value>);

/// A time in ms as text, if it is one of the years 0 to 9999.
fn time(ms: f64) -> Option<String> {
    (-62_167_219_200_000.0..=253_402_300_799_999.0)
        .contains(&ms)
        .then(|| iso_string(ms as i64))
}

/// [`time`], for which zero says that there is none.
fn instant(ms: f64) -> Option<String> {
    time(ms).filter(|_| ms > 0.0)
}

impl Snapshot {
    pub fn new(now: i64) -> Self {
        Self(Map::from_iter([("observed_at".to_owned(), iso_string(now).into())]))
    }

    pub fn set(&mut self, key: &str, value: Option<impl Into<Value>>) {
        if let Some(value) = value {
            self.0.insert(key.to_owned(), value.into());
        }
    }

    pub fn text(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(Value::as_str)
    }

    pub fn number(&self, key: &str) -> Option<f64> {
        self.0.get(key).and_then(read_finite)
    }

    /// `hasChatGPTQuotaReading`.
    fn is_reading(&self) -> bool {
        self.0.len() > 1
    }

    /// `chatgptQuotaActiveLimitKey`.
    fn limit_key(&self) -> &str {
        let key = self.text("active_limit").map(trim);
        let key = key.filter(|key| !key.is_empty() && !is_unsafe_key(key));
        key.unwrap_or("unknown")
    }

    /// `chatgptQuotaRestrictionUntil`: when the last of the windows that are
    /// used up begins anew, as far as that is known.
    /// <https://github.com/openai/codex/blob/602d2add6e6df7e2c301c0507434b02a7463337d/codex-rs/codex-api/src/rate_limits.rs>
    fn restricted_until(&self) -> Option<String> {
        let reset = |window: &str| {
            let used = self.number(&format!("{window}_used_percent"))?;
            let reset = self
                .text(&format!("{window}_reset_after_at"))
                .filter(|_| used >= 100.0)?;
            date::parse(reset).filter(|at| *at > 0)
        };
        let last = ["primary", "secondary"].into_iter().filter_map(reset).max();
        last.map(iso_string)
    }

    /// `projectChatGPTQuota`: as the dashboard gets it.
    fn projected(&self) -> Self {
        let mut own = self.clone();
        if own.0.shift_remove("ratelimited_until").is_some() {
            own.set("ratelimited_until", own.restricted_until());
        }
        own
    }

    /// `chatgptMetrics`.
    /// <https://github.com/openai/codex/blob/6c0c6759d0617d7670826b61aca0a931bbb6db1f/codex-rs/codex-api/src/rate_limits.rs>
    fn metrics(&self) -> Vec<UpstreamMetricObservation> {
        let limit = self.text("active_limit").unwrap_or_default();
        let window = |window: &str| {
            let value = self.number(&format!("{window}_used_percent"))?;
            let minutes = self.number(&format!("{window}_window_minutes"));
            let seconds = minutes.filter(|minutes| *minutes > 0.0)? * 60.0;
            Some(UpstreamMetricObservation {
                name: "quota.window.used_percent".to_owned(),
                labels: json!({ "limit": limit, "window_seconds": js_number(seconds) }),
                value,
            })
        };
        let credits = self.number("credits_balance").map(|value| UpstreamMetricObservation {
            name: "credits.balance".to_owned(),
            labels: json!({}),
            value,
        });
        let windows = ["primary", "secondary"].into_iter().filter_map(window);
        windows.chain(credits).collect()
    }
}

/// `parseChatGPTQuotaHeaders`: what the head of an answer tells, if it does. A
/// blank header stands for something the plan does not have, not for zero.
pub fn read_headers(headers: &HttpHeaders, is_rate_limited: bool, now: i64) -> Option<Snapshot> {
    let told = |name: &str| {
        headers
            .get(&format!("x-codex-{name}"))
            .map(trim)
            .filter(|text| !text.is_empty())
    };
    let number = |name: &str| told(name).map(to_number).filter(|number| number.is_finite());
    let flag = |name: &str| match told(name)?.to_ascii_lowercase().as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    };
    // `-reset-at` tells the time, in seconds or for a few days as a date, and
    // the older `-reset-after-seconds` how long it is until then. Plans without
    // a window state 0.
    // https://github.com/openai/codex/commit/0e08dd605
    let reset = |window: &str| {
        let at = told(&format!("{window}-reset-at")).and_then(|at| {
            let seconds = to_number(at);
            let ms = if seconds.is_finite() {
                seconds * 1000.0
            } else {
                date::parse(at)? as f64
            };
            instant(ms)
        });
        at.or_else(|| {
            let seconds = number(&format!("{window}-reset-after-seconds")).filter(|seconds| *seconds > 0.0)?;
            instant(now as f64 + seconds * 1000.0)
        })
    };
    let mut snapshot = Snapshot::new(now);
    snapshot.set("active_limit", told("active-limit"));
    snapshot.set("plan_type", told("plan-type"));
    for window in ["primary", "secondary"] {
        let used = number(&format!("{window}-used-percent")).map(js_number);
        snapshot.set(&format!("{window}_used_percent"), used);
        let minutes = number(&format!("{window}-window-minutes")).map(js_number);
        snapshot.set(&format!("{window}_window_minutes"), minutes);
        snapshot.set(&format!("{window}_reset_after_at"), reset(window));
    }
    snapshot.set("credits_has_credits", flag("credits-has-credits"));
    snapshot.set("credits_balance", number("credits-balance").map(js_number));
    if is_rate_limited {
        snapshot.set("ratelimited_until", snapshot.restricted_until());
    }
    snapshot.is_reading().then_some(snapshot)
}

/// `parseChatGPTQuotaEvent`: what a `codex.rate_limits` tells, by which turns
/// over a WebSocket state what the head of an answer does.
/// <https://github.com/openai/codex/blob/bdf9511ddee7a8c9eeaa70f4510b1773ad9f33bd/codex-rs/codex-api/src/rate_limits.rs#L104-L178>
pub fn read_event(event: &Value, now: i64) -> Option<Snapshot> {
    let text = |key: &str| event.get(key).and_then(Value::as_str).map(trim);
    let told = |key: &str| text(key).filter(|text| !text.is_empty());
    let mut snapshot = Snapshot::new(now);
    let limit = told("metered_limit_name").or_else(|| told("limit_name"));
    snapshot.set(
        "active_limit",
        limit.map(|limit| limit.to_lowercase().replace('-', "_")),
    );
    snapshot.set("plan_type", told("plan_type"));
    for window in ["primary", "secondary"] {
        let own = event.get("rate_limits").and_then(|limits| limits.get(window));
        let number = |key: &str| own.and_then(|own| read_finite(own.get(key)?));
        let Some(used) = number("used_percent") else { continue };
        snapshot.set(&format!("{window}_used_percent"), Some(js_number(used)));
        let minutes = number("window_minutes").map(js_number);
        snapshot.set(&format!("{window}_window_minutes"), minutes);
        let reset = number("reset_at").and_then(|at| instant(at * 1000.0));
        snapshot.set(&format!("{window}_reset_after_at"), reset);
    }
    if let Some(credits) = event.get("credits") {
        let has_credits = credits.get("has_credits").and_then(Value::as_bool);
        snapshot.set("credits_has_credits", has_credits);
        snapshot.set(
            "credits_balance",
            credits.get("balance").and_then(balance).map(js_number),
        );
    }
    snapshot.is_reading().then_some(snapshot)
}

/// A number, or text that is one.
fn balance(value: &Value) -> Option<f64> {
    match value.as_str() {
        Some(text) if trim(text).is_empty() => None,
        Some(text) => Some(to_number(text)).filter(|number| number.is_finite()),
        None => read_finite(value),
    }
}

/// `parseChatGPTUsage`: what `/wham/usage` tells of every limit.
/// <https://github.com/openai/codex/blob/1badea29abf49e56530a778ac3bb2d3da3bc4d5e/codex-rs/backend-client/src/client.rs#L612-L657>
pub fn read_usage(usage: &Value, now: i64) -> Result<Vec<Snapshot>> {
    fn object(value: &Value) -> Result<&Map<String, Value>> {
        value
            .as_object()
            .context("ChatGPT usage response must contain an object")
    }
    fn number(object: &Map<String, Value>, key: &str) -> Result<f64> {
        let number = object.get(key).and_then(read_finite);
        number.context("ChatGPT usage response must contain a finite number")
    }
    fn given<'v>(object: &'v Map<String, Value>, key: &str) -> Option<&'v Value> {
        object.get(key).filter(|value| !value.is_null())
    }
    let body = object(usage)?;
    let plan = match body.get("plan_type") {
        Some(plan) => Some(plan.as_str().context("ChatGPT usage plan_type must be a string")?),
        None => None,
    };
    let snapshot = |limit: &str, limits: Option<&Value>, credits: Option<&Value>| -> Result<Snapshot> {
        let mut snapshot = Snapshot::new(now);
        snapshot.set("active_limit", Some(limit));
        snapshot.set("plan_type", plan);
        for window in ["primary", "secondary"] {
            let Some(limits) = limits else { continue };
            let Some(own) = given(object(limits)?, &format!("{window}_window")) else {
                continue;
            };
            let own = object(own)?;
            let used = number(own, "used_percent")?;
            snapshot.set(&format!("{window}_used_percent"), Some(js_number(used)));
            let minutes = number(own, "limit_window_seconds")? / 60.0;
            snapshot.set(&format!("{window}_window_minutes"), Some(js_number(minutes)));
            let reset = time(number(own, "reset_at")? * 1000.0).context("Invalid time value")?;
            snapshot.set(&format!("{window}_reset_after_at"), Some(reset));
        }
        if let Some(credits) = credits {
            let credits = object(credits)?;
            if let Some(has_credits) = credits.get("has_credits") {
                let has_credits = has_credits.as_bool();
                let has_credits = has_credits.context("ChatGPT usage has_credits must be a boolean")?;
                snapshot.set("credits_has_credits", Some(has_credits));
            }
            if let Some(told) = given(credits, "balance") {
                let told = balance(told).context("ChatGPT usage response must contain a finite number")?;
                snapshot.set("credits_balance", Some(js_number(told)));
            }
        }
        Ok(snapshot)
    };
    let mut snapshots = vec![snapshot("codex", given(body, "rate_limit"), given(body, "credits"))?];
    if let Some(others) = given(body, "additional_rate_limits") {
        let others = others
            .as_array()
            .context("ChatGPT additional_rate_limits must be an array")?;
        for other in others {
            let other = object(other)?;
            let limit = other.get("metered_feature").and_then(Value::as_str);
            let limit = limit.filter(|limit| !limit.is_empty());
            let limit = limit.context("ChatGPT metered_feature must be a non-empty string")?;
            snapshots.push(snapshot(limit, given(other, "rate_limit"), None)?);
        }
    }
    Ok(snapshots)
}

fn not_found(operation: &str, upstream_id: &str, account_id: Option<&str>) -> anyhow::Error {
    let account_id = account_id.unwrap_or("null");
    anyhow!("{operation}: ChatGPT account {account_id} not found in upstream {upstream_id}")
}

/// `putChatGPTQuota`: keeps a reading in place of the last of its limit.
pub async fn put_quota(
    repo: &dyn UpstreamRuntimeRepo,
    upstream_id: &str,
    account_id: Option<&str>,
    snapshot: Snapshot,
) -> Result<()> {
    let observed_at = snapshot.text("observed_at").and_then(date::parse);
    let observed_at = observed_at.context("A quota snapshot states when it was observed")?;
    let metrics = snapshot.metrics();
    let (id, account) = (upstream_id.to_owned(), account_id.map(str::to_owned));
    let keep = move |current: Value, _| {
        let Some(mut kept) = Account::read_of(&current, account.as_deref())? else {
            bail!(not_found("putChatGPTQuota", &id, account.as_deref()));
        };
        let mut snapshots = kept.quota_snapshots().cloned().unwrap_or_default();
        let entry = json!({ "fetchedAt": observed_at, "data": snapshot.0 });
        snapshots.insert(snapshot.limit_key().to_owned(), entry);
        kept.set("quotaSnapshot", snapshots);
        Ok(kept.into_state())
    };
    repo.save_state(upstream_id, Box::new(keep)).await?;
    record_upstream_metrics(repo, upstream_id, &metrics, observed_at).await
}

/// `getChatGPTQuota`: every reading that is kept, by its limit. None is too
/// old, as the dashboard states when it was made.
pub async fn quota(
    repo: &dyn UpstreamRuntimeRepo,
    upstream_id: &str,
    account_id: Option<&str>,
) -> Result<Option<Map<String, Value>>> {
    let Some((record, _)) = repo.get_by_id(upstream_id).await? else {
        return Ok(None);
    };
    let account = Account::read_of(&record.state, account_id)?;
    let snapshots = account.as_ref().and_then(Account::quota_snapshots);
    let snapshots = snapshots.filter(|snapshots| !snapshots.is_empty());
    Ok(snapshots.map(|snapshots| {
        let projected = snapshots.iter().map(|(limit, entry)| {
            let data = entry.get("data").and_then(Value::as_object).cloned();
            let data = Snapshot(data.unwrap_or_default()).projected();
            (limit.clone(), Value::Object(data.0))
        });
        projected.collect()
    }))
}

/// `clearChatGPTQuota`: after a reset was redeemed nothing that was read holds,
/// and the next answer tells anew.
/// <https://github.com/openai/codex/blob/ac7634b9f73ec1bf96466be7a5869f0949d20b30/codex-rs/app-server/README.md#8-earned-rate-limit-resets-chatgpt>
pub async fn clear_quota(repo: &dyn UpstreamRuntimeRepo, upstream_id: &str, account_id: Option<&str>) -> Result<()> {
    let (id, account) = (upstream_id.to_owned(), account_id.map(str::to_owned));
    let clear = move |current: Value, _| {
        let Some(mut kept) = Account::read_of(&current, account.as_deref())? else {
            bail!(not_found("clearChatGPTQuota", &id, account.as_deref()));
        };
        if kept.quota_snapshots().is_none() {
            return Ok(current);
        }
        kept.set("quotaSnapshot", Value::Null);
        Ok(kept.into_state())
    };
    repo.save_state(upstream_id, Box::new(clear)).await
}
