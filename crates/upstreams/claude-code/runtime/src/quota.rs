//! `anthropic-ratelimit-unified-*` header parser and quota snapshot model.
//! Port of `upstreams/claude-code/shared/src/quota.ts`.

use std::collections::BTreeMap;

use floway_http::HttpHeaders;
use floway_json::date::{self, iso_string};
use floway_json::read_finite;
use floway_upstream_shared::ValidationError;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::state::ClaudeCodeQuotaSnapshotEntry;

const HEADER_PREFIX: &str = "anthropic-ratelimit-";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClaudeCodeQuotaWindow {
    pub status: Option<String>,
    pub reset: Option<String>,
    pub utilization: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeCodeQuotaSevenDay {
    pub status: Option<String>,
    pub reset: Option<String>,
    pub utilization: Option<f64>,
    pub surpassed_threshold: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeCodeQuotaOverage {
    pub status: Option<String>,
    pub reset: Option<String>,
    pub utilization: Option<f64>,
    pub disabled_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeCodeQuotaSnapshot {
    pub status: Option<String>,
    pub reset: Option<String>,
    /// Parsed against the literal `"available"` per Claude Code v2.1.10 cli.js:
    /// <https://github.com/apstenku123/claude-code-reverse>
    pub fallback_available: Option<bool>,
    pub fallback_percentage: Option<f64>,
    pub representative_claim: Option<String>,
    pub overage: Option<ClaudeCodeQuotaOverage>,
    pub five_hour: Option<ClaudeCodeQuotaWindow>,
    pub seven_day: Option<ClaudeCodeQuotaSevenDay>,
    /// Fable-family independent 7-day quota window (`anthropic-ratelimit-unified-7d_oi-*`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seven_day_oi: Option<ClaudeCodeQuotaSevenDay>,
    pub raw: BTreeMap<String, String>,
}

fn is_fable_model(model_id: Option<&str>) -> bool {
    model_id.is_some_and(|m| m.to_ascii_lowercase().contains("fable"))
}

fn five_hour_exhausted(w: &ClaudeCodeQuotaWindow) -> bool {
    w.status.as_deref() == Some("rejected") || w.utilization.is_some_and(|u| u >= 1.0)
}

fn seven_day_exhausted(w: &ClaudeCodeQuotaSevenDay) -> bool {
    w.status.as_deref() == Some("rejected")
        || w.surpassed_threshold == Some(true)
        || w.utilization.is_some_and(|u| u >= 1.0)
}

/// `claudeCodeRateLimitedUntil`: omitting `model_id` checks shared limits;
/// supplying it also includes model-scoped limits such as `7d_oi` (Fable
/// family) and the observed model's quota rejection.
/// <https://registry.npmjs.org/@anthropic-ai/claude-code-darwin-arm64/-/claude-code-darwin-arm64-2.1.322.tgz>
pub fn claude_code_rate_limited_until(
    snapshot: Option<&ClaudeCodeQuotaSnapshotEntry>,
    now_ms: i64,
    model_id: Option<&str>,
) -> Option<String> {
    let snapshot = snapshot?;
    let data = &snapshot.data;
    let mut resets: Vec<&str> = Vec::new();
    if let Some(w) = &data.five_hour
        && five_hour_exhausted(w)
        && let Some(reset) = w.reset.as_deref().or(data.reset.as_deref())
    {
        resets.push(reset);
    }
    if let Some(w) = &data.seven_day
        && seven_day_exhausted(w)
        && let Some(reset) = w.reset.as_deref().or(data.reset.as_deref())
    {
        resets.push(reset);
    }
    if is_fable_model(model_id)
        && let Some(w) = &data.seven_day_oi
        && seven_day_exhausted(w)
        && let Some(reset) = w.reset.as_deref().or(data.reset.as_deref())
    {
        resets.push(reset);
    }
    if data.status.as_deref() == Some("rejected") {
        let claim = data.representative_claim.as_deref();
        let claim_is_shared = matches!(claim, Some("five_hour" | "seven_day"));
        let claim_is_oi_match = claim == Some("seven_day_oi") && is_fable_model(model_id);
        let matches_model =
            claim != Some("seven_day_oi") && model_id.is_some() && snapshot.model_id.as_deref() == model_id;
        if (claim_is_shared || claim_is_oi_match || matches_model)
            && let Some(reset) = data.reset.as_deref()
        {
            resets.push(reset);
        }
    }

    let mut latest: Option<(&str, i64)> = None;
    for reset in resets {
        let Some(ts) = date::parse(reset) else {
            continue;
        };
        let threshold = latest.map_or(now_ms, |(_, t)| t);
        if ts > threshold {
            latest = Some((reset, ts));
        }
    }
    latest.map(|(s, _)| s.to_owned())
}

fn parse_unix_seconds_to_iso(raw: Option<&str>) -> Option<String> {
    let raw = raw?;
    let n: f64 = raw.trim().parse().ok()?;
    if !n.is_finite() {
        return None;
    }
    let ms = (n * 1000.0).trunc();
    if !ms.is_finite() || ms < i64::MIN as f64 || ms > i64::MAX as f64 {
        return None;
    }
    Some(iso_string(ms as i64))
}

fn parse_number(raw: Option<&str>) -> Option<f64> {
    let raw = raw?;
    let n: f64 = raw.trim().parse().ok()?;
    n.is_finite().then_some(n)
}

fn parse_boolean(raw: Option<&str>) -> Option<bool> {
    let raw = raw?;
    match raw.to_ascii_lowercase().as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

fn header_get(headers: &HttpHeaders, suffix: &str) -> Option<String> {
    let name = format!("{HEADER_PREFIX}{suffix}");
    let values: Vec<&str> = headers.get_all(&name).collect();
    if values.is_empty() {
        None
    } else {
        Some(values.join(", "))
    }
}

fn collect_raw(headers: &HttpHeaders) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for entry in headers.iter() {
        let lower = entry.name.to_ascii_lowercase();
        if lower.starts_with(HEADER_PREFIX)
            && let Some(value) = entry.plain_value()
        {
            out.entry(lower)
                .and_modify(|existing: &mut String| {
                    existing.push_str(", ");
                    existing.push_str(value);
                })
                .or_insert_with(|| value.to_owned());
        }
    }
    out
}

/// `parseClaudeCodeQuotaHeaders`.
pub fn parse_claude_code_quota_headers(headers: &HttpHeaders) -> ClaudeCodeQuotaSnapshot {
    let fallback_header = header_get(headers, "unified-fallback");

    let five_hour = {
        let status = header_get(headers, "unified-5h-status");
        let reset = header_get(headers, "unified-5h-reset");
        let util = header_get(headers, "unified-5h-utilization");
        if status.is_none() && reset.is_none() && util.is_none() {
            None
        } else {
            Some(ClaudeCodeQuotaWindow {
                status,
                reset: parse_unix_seconds_to_iso(reset.as_deref()),
                utilization: parse_number(util.as_deref()),
            })
        }
    };

    let seven_day = {
        let status = header_get(headers, "unified-7d-status");
        let reset = header_get(headers, "unified-7d-reset");
        let util = header_get(headers, "unified-7d-utilization");
        let surpassed = header_get(headers, "unified-7d-surpassed-threshold");
        if status.is_none() && reset.is_none() && util.is_none() && surpassed.is_none() {
            None
        } else {
            Some(ClaudeCodeQuotaSevenDay {
                status,
                reset: parse_unix_seconds_to_iso(reset.as_deref()),
                utilization: parse_number(util.as_deref()),
                surpassed_threshold: parse_boolean(surpassed.as_deref()),
            })
        }
    };

    let seven_day_oi = {
        let status = header_get(headers, "unified-7d_oi-status");
        let reset = header_get(headers, "unified-7d_oi-reset");
        let util = header_get(headers, "unified-7d_oi-utilization");
        let surpassed = header_get(headers, "unified-7d_oi-surpassed-threshold");
        if status.is_none() && reset.is_none() && util.is_none() && surpassed.is_none() {
            None
        } else {
            Some(ClaudeCodeQuotaSevenDay {
                status,
                reset: parse_unix_seconds_to_iso(reset.as_deref()),
                utilization: parse_number(util.as_deref()),
                surpassed_threshold: parse_boolean(surpassed.as_deref()),
            })
        }
    };

    let overage = {
        let status = header_get(headers, "unified-overage-status");
        let reset = header_get(headers, "unified-overage-reset");
        let util = header_get(headers, "unified-overage-utilization");
        let disabled_reason = header_get(headers, "unified-overage-disabled-reason");
        if status.is_none() && reset.is_none() && util.is_none() && disabled_reason.is_none() {
            None
        } else {
            Some(ClaudeCodeQuotaOverage {
                status,
                reset: parse_unix_seconds_to_iso(reset.as_deref()),
                utilization: parse_number(util.as_deref()),
                disabled_reason,
            })
        }
    };

    ClaudeCodeQuotaSnapshot {
        status: header_get(headers, "unified-status"),
        reset: parse_unix_seconds_to_iso(header_get(headers, "unified-reset").as_deref()),
        fallback_available: fallback_header.map(|v| v == "available"),
        fallback_percentage: parse_number(header_get(headers, "unified-fallback-percentage").as_deref()),
        representative_claim: header_get(headers, "unified-representative-claim"),
        overage,
        five_hour,
        seven_day,
        seven_day_oi,
        raw: collect_raw(headers),
    }
}

fn opt_string(obj: &Map<String, Value>, key: &str, where_label: &str) -> Result<Option<String>, ValidationError> {
    match obj.get(key) {
        Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        _ => Err(ValidationError(format!("{where_label}.{key} must be a string or null"))),
    }
}

fn opt_number(obj: &Map<String, Value>, key: &str, where_label: &str) -> Result<Option<f64>, ValidationError> {
    match obj.get(key) {
        Some(Value::Null) => Ok(None),
        Some(v) if read_finite(v).is_some() => Ok(read_finite(v)),
        _ => Err(ValidationError(format!("{where_label}.{key} must be a number or null"))),
    }
}

fn opt_bool(obj: &Map<String, Value>, key: &str, where_label: &str) -> Result<Option<bool>, ValidationError> {
    match obj.get(key) {
        Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        _ => Err(ValidationError(format!("{where_label}.{key} must be boolean or null"))),
    }
}

fn assert_window(value: &Value, where_label: &str) -> Result<ClaudeCodeQuotaWindow, ValidationError> {
    let Some(obj) = value.as_object() else {
        return Err(ValidationError(format!("{where_label} must be a plain object")));
    };
    Ok(ClaudeCodeQuotaWindow {
        status: opt_string(obj, "status", where_label)?,
        reset: opt_string(obj, "reset", where_label)?,
        utilization: opt_number(obj, "utilization", where_label)?,
    })
}

/// `assertClaudeCodeQuotaSnapshot`.
pub fn assert_claude_code_quota_snapshot(
    value: &Value,
    where_label: &str,
) -> Result<ClaudeCodeQuotaSnapshot, ValidationError> {
    let Some(obj) = value.as_object() else {
        return Err(ValidationError(format!("{where_label} must be a plain object")));
    };
    let status = opt_string(obj, "status", where_label)?;
    let reset = opt_string(obj, "reset", where_label)?;
    let fallback_available = opt_bool(obj, "fallbackAvailable", where_label)?;
    let fallback_percentage = match obj.get("fallbackPercentage") {
        Some(Value::Null) => None,
        Some(v) if read_finite(v).is_some() => read_finite(v),
        _ => {
            return Err(ValidationError(format!(
                "{where_label}.fallbackPercentage must be number or null"
            )));
        }
    };
    let representative_claim = opt_string(obj, "representativeClaim", where_label)?;

    let overage = match obj.get("overage") {
        Some(Value::Null) => None,
        Some(v) => {
            let label = format!("{where_label}.overage");
            let w = assert_window(v, &label)?;
            let disabled_reason = opt_string(v.as_object().unwrap(), "disabledReason", &label)?;
            Some(ClaudeCodeQuotaOverage {
                status: w.status,
                reset: w.reset,
                utilization: w.utilization,
                disabled_reason,
            })
        }
        None => return Err(ValidationError(format!("{where_label}.overage must be a plain object"))),
    };

    let five_hour = match obj.get("fiveHour") {
        Some(Value::Null) => None,
        Some(v) => Some(assert_window(v, &format!("{where_label}.fiveHour"))?),
        None => {
            return Err(ValidationError(format!(
                "{where_label}.fiveHour must be a plain object"
            )));
        }
    };

    let seven_day = match obj.get("sevenDay") {
        Some(Value::Null) => None,
        Some(v) => {
            let label = format!("{where_label}.sevenDay");
            let w = assert_window(v, &label)?;
            let surpassed_threshold = opt_bool(v.as_object().unwrap(), "surpassedThreshold", &label)?;
            Some(ClaudeCodeQuotaSevenDay {
                status: w.status,
                reset: w.reset,
                utilization: w.utilization,
                surpassed_threshold,
            })
        }
        None => {
            return Err(ValidationError(format!(
                "{where_label}.sevenDay must be a plain object"
            )));
        }
    };

    let seven_day_oi = match obj.get("sevenDayOi") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let label = format!("{where_label}.sevenDayOi");
            let w = assert_window(v, &label)?;
            let surpassed_threshold = opt_bool(v.as_object().unwrap(), "surpassedThreshold", &label)?;
            Some(ClaudeCodeQuotaSevenDay {
                status: w.status,
                reset: w.reset,
                utilization: w.utilization,
                surpassed_threshold,
            })
        }
    };

    let Some(raw_obj) = obj.get("raw").and_then(Value::as_object) else {
        return Err(ValidationError(format!("{where_label}.raw must be a plain object")));
    };
    let mut raw = BTreeMap::new();
    for (k, v) in raw_obj {
        if let Some(s) = v.as_str() {
            raw.insert(k.clone(), s.to_owned());
        }
    }

    Ok(ClaudeCodeQuotaSnapshot {
        status,
        reset,
        fallback_available,
        fallback_percentage,
        representative_claim,
        overage,
        five_hour,
        seven_day,
        seven_day_oi,
        raw,
    })
}
