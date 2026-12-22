//! What Anthropic tells of an account's quota with every message. Port of
//! `upstreams/claude-code/shared/src/quota.ts` and `upstream-metrics.ts`.
//!
//! The set of `anthropic-ratelimit-unified-*` headers changes with the client's
//! version. Those that are known are read, and all of them kept as they are for
//! the dashboard.

use floway_http::HttpHeaders;
use floway_json::{date, js_number, read_finite, to_number};
use floway_pricing::{decimal_string_to_number, multiply_decimal_strings};
use floway_upstream_runtime::services::UpstreamMetricObservation;
use serde_json::{Map, Value, json};

use crate::state::Account;
use crate::validation::{Checked, plain_object, refuse};

const PREFIX: &str = "anthropic-ratelimit-";

fn number(text: &str) -> Option<f64> {
    Some(to_number(text)).filter(|number| number.is_finite())
}

/// `ClaudeCodeQuotaSnapshot` of the headers of a response, if it has any of
/// them.
pub fn parse_quota_headers(headers: &HttpHeaders) -> Option<Value> {
    let raw: Map<String, Value> = headers
        .iter()
        .filter_map(|header| {
            let name = header.name.to_ascii_lowercase();
            let value = header.plain_value()?;
            name.starts_with(PREFIX).then(|| (name, value.into()))
        })
        .collect();
    if raw.is_empty() {
        return None;
    }
    let text = |name: &str| raw.get(&format!("{PREFIX}unified-{name}")).and_then(Value::as_str);
    let count = |name: &str| text(name).and_then(number).map(js_number);
    // Times are told in seconds since 1970. One that no date can be is no time.
    let time = |name: &str| {
        let ms = number(text(name)?)? * 1000.0;
        (ms.abs() <= 253_402_300_799_999.0).then(|| date::iso_string(ms as i64))
    };
    let window = |name: &str| {
        let parts = ["status", "reset", "utilization"].map(|part| format!("{name}-{part}"));
        let [status, reset, utilization] = &parts;
        let is_told = parts.iter().any(|part| text(part).is_some());
        let window = json!({ "status": text(status), "reset": time(reset), "utilization": count(utilization) });
        (window, is_told)
    };
    let with = |(mut window, is_told): (Value, bool), key: &str, header: &str, value: Value| {
        window[key] = value;
        (is_told || text(header).is_some()).then_some(window)
    };
    let (five_hour, has_five_hour) = window("5h");
    let surpassed = text("7d-surpassed-threshold").map(str::to_ascii_lowercase);
    let surpassed = match surpassed.as_deref() {
        Some("true") => Value::Bool(true),
        Some("false") => Value::Bool(false),
        _ => Value::Null,
    };
    let disabled = "overage-disabled-reason";
    Some(json!({
        "status": text("status"),
        "reset": time("reset"),
        // The header says `available` while there is a fallback for when the
        // main capacity fails.
        // https://github.com/apstenku123/claude-code-reverse
        "fallbackAvailable": text("fallback").map(|fallback| fallback == "available"),
        "fallbackPercentage": count("fallback-percentage"),
        "representativeClaim": text("representative-claim"),
        "overage": with(window("overage"), "disabledReason", disabled, text(disabled).into()),
        "fiveHour": has_five_hour.then_some(five_hour),
        "sevenDay": with(window("7d"), "surpassedThreshold", "7d-surpassed-threshold", surpassed),
        "raw": raw,
    }))
}

/// `claudeCodeRateLimitedUntil`: when the account may be used for a model
/// again, by what it was last told. Limits of five hours and of seven days hold
/// for every model; others for the one whose answer told of them. Overage is
/// about extra usage, not about the subscription.
/// <https://registry.npmjs.org/@anthropic-ai/claude-code-darwin-arm64/-/claude-code-darwin-arm64-2.1.322.tgz>
pub fn rate_limited_until<'a>(account: &'a Account, now: i64, model_id: &str) -> Option<(&'a str, i64)> {
    let snapshot = account.quota_snapshot()?;
    let data = snapshot.get("data")?;
    fn text<'v>(object: &'v Value, key: &str) -> Option<&'v str> {
        object.get(key).and_then(Value::as_str)
    }
    if text(data, "status") != Some("rejected") {
        return None;
    }
    let windows = ["fiveHour", "sevenDay"].map(|key| &data[key]);
    let rejected = windows
        .into_iter()
        .filter(|window| text(window, "status") == Some("rejected"));
    let is_shared = matches!(text(data, "representativeClaim"), Some("five_hour" | "seven_day"));
    let is_own = snapshot.get("modelId").and_then(Value::as_str) == Some(model_id);
    let resets = rejected.chain((is_shared || is_own).then_some(data));
    let mut latest: Option<(&str, i64)> = None;
    for reset in resets.filter_map(|told| text(told, "reset")) {
        let until = date::parse(reset);
        if let Some(until) = until.filter(|until| *until > latest.map_or(now, |(_, latest)| latest)) {
            latest = Some((reset, until));
        }
    }
    latest
}

/// Stored snapshots of `assertClaudeCodeQuotaSnapshot`.
pub fn assert_quota_snapshot(value: Option<&Value>, path: &str) -> Checked<()> {
    let snapshot = plain_object(value, path)?;
    fn is_text(value: Option<&Value>) -> bool {
        value.is_some_and(|value| value.is_null() || value.is_string())
    }
    fn is_number(value: Option<&Value>) -> bool {
        value.is_some_and(|value| value.is_null() || read_finite(value).is_some())
    }
    fn is_flag(value: Option<&Value>) -> bool {
        value.is_some_and(|value| value.is_null() || value.is_boolean())
    }
    let must = |is_so: bool, field: &str, what: &str| {
        if is_so {
            Ok(())
        } else {
            refuse(&format!("{path}.{field}"), what)
        }
    };
    const TEXT: &str = "must be a string or null";
    must(is_text(snapshot.get("status")), "status", TEXT)?;
    must(is_text(snapshot.get("reset")), "reset", TEXT)?;
    must(
        is_flag(snapshot.get("fallbackAvailable")),
        "fallbackAvailable",
        "must be boolean or null",
    )?;
    must(
        is_number(snapshot.get("fallbackPercentage")),
        "fallbackPercentage",
        "must be number or null",
    )?;
    must(
        is_text(snapshot.get("representativeClaim")),
        "representativeClaim",
        TEXT,
    )?;
    type Own = (&'static str, fn(Option<&Value>) -> bool, &'static str);
    let windows: [(&str, Option<Own>); 3] = [
        ("overage", Some(("disabledReason", is_text, TEXT))),
        ("fiveHour", None),
        (
            "sevenDay",
            Some(("surpassedThreshold", is_flag, "must be boolean or null")),
        ),
    ];
    for (name, own) in windows {
        let window = snapshot.get(name);
        if window.is_some_and(Value::is_null) {
            continue;
        }
        let window = plain_object(window, &format!("{path}.{name}"))?;
        must(is_text(window.get("status")), &format!("{name}.status"), TEXT)?;
        must(is_text(window.get("reset")), &format!("{name}.reset"), TEXT)?;
        must(
            is_number(window.get("utilization")),
            &format!("{name}.utilization"),
            "must be a number or null",
        )?;
        if let Some((key, is_so, what)) = own {
            must(is_so(window.get(key)), &format!("{name}.{key}"), what)?;
        }
    }
    plain_object(snapshot.get("raw"), &format!("{path}.raw"))?;
    Ok(())
}

fn utilization(quota: &str, value: f64) -> UpstreamMetricObservation {
    UpstreamMetricObservation {
        name: "quota.utilization".to_owned(),
        labels: json!({ "quota": quota }),
        value,
    }
}

/// `fractionToPercent`. In decimals, so that a header says the same as the
/// percentage of the usage endpoint: 0.07 times 100 is 7.000000000000001 in
/// binary.
fn percent(fraction: f64) -> Option<f64> {
    let fraction = floway_json::js_number_string(fraction)?;
    decimal_string_to_number(&multiply_decimal_strings(&fraction, "100").ok()?).ok()
}

/// `claudeCodeQuotaMetrics`. The share of the monthly limit of extra usage is
/// the same number as `extra_usage.utilization` of the usage endpoint.
/// <https://github.com/ghboke/claude-code-reverse/blob/main/src/src/components/Settings/Usage.tsx>
/// <https://github.com/ArkNill/claude-code-hidden-problem-analysis/blob/main/02_RATELIMIT-HEADERS.md>
/// <https://github.com/weltern/Clawdmeter/blob/main/docs/overage-mechanics.md>
pub fn quota_metrics(snapshot: &Value) -> Vec<UpstreamMetricObservation> {
    let windows = [
        ("five_hour", "fiveHour"),
        ("seven_day", "sevenDay"),
        ("extra_usage", "overage"),
    ];
    let metric = |(quota, key): (&str, &str)| {
        let fraction = read_finite(&snapshot[key]["utilization"])?;
        Some(utilization(quota, percent(fraction)?))
    };
    windows.into_iter().filter_map(metric).collect()
}

/// `claudeCodeProbeMetrics`.
pub fn usage_metrics(usage: &Map<String, Value>) -> Vec<UpstreamMetricObservation> {
    let metric =
        |(quota, window): (&String, &Value)| Some(utilization(quota, read_finite(window.get("utilization")?)?));
    usage.iter().filter_map(metric).collect()
}
