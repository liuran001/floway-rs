//! What Kimi says of an account's usage. Port of
//! `upstreams/kimi-code/shared/src/usage.ts` and `kimiCodeMetrics` in
//! `upstream-metrics.ts`.

use floway_json::to_number;
use floway_upstream_runtime::services::UpstreamMetricObservation;
use serde_json::{Map, Value, json};

use crate::validation::{Checked, number, object, refuse, timestamp};

/// `KimiCodeQuotaWindow`.
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaWindow {
    pub id: &'static str,
    /// Of the whole allowance, which is 1.
    pub used_ratio: f64,
    pub resets_at: String,
}

/// `KimiCodeAccountUsage`.
#[derive(Debug, Clone, PartialEq)]
pub struct AccountUsage {
    pub windows: Vec<QuotaWindow>,
    /// The part of the monthly allowance that code used. It is no limit of its
    /// own.
    pub monthly_code_used_ratio: Option<f64>,
}

/// <https://github.com/MoonshotAI/kimi-code/blob/2a856a0d412cf1e5f31007547616c42418565efb/packages/account/src/managed-usage.ts#L191-L198>
fn used_ratio(entry: &Map<String, Value>, path: &str) -> Checked<f64> {
    let path = format!("{path}.used_ratio");
    let stated = entry.get("used_ratio");
    let ratio = match stated.and_then(Value::as_str) {
        Some(text) if !floway_json::string::trim(text).is_empty() => {
            number(Some(&floway_json::js_number(to_number(text))), &path)?
        }
        _ => number(stated, &path)?,
    };
    if ratio < 0.0 {
        return refuse(&path, "must be nonnegative");
    }
    Ok(ratio)
}

/// The windows of the official client, in its order.
/// <https://github.com/MoonshotAI/kimi-code/blob/2a856a0d412cf1e5f31007547616c42418565efb/apps/kimi-code/src/utils/usage/usage-format.ts#L55-L69>
const WINDOW_FIELDS: [(&str, &str); 3] = [
    ("five_hour", "limit_5h"),
    ("weekly", "limit_7d"),
    ("monthly", "limit_month_total"),
];

/// `readKimiCodeUsage`. Kimi may leave out each pool of `usages`, and may state
/// the counters `usage` and `limits` next to any of them; what those count is
/// not documented.
/// <https://github.com/MoonshotAI/kimi-code/blob/2a856a0d412cf1e5f31007547616c42418565efb/packages/account/src/managed-usage.ts#L111-L130>
pub fn read_kimi_code_usage(value: Option<&Value>) -> Checked<AccountUsage> {
    let body = object(value, "Kimi Code usages")?;
    let usages = object(body.get("usages"), "Kimi Code usages.usages")?;
    let pool = |field: &str| {
        let path = format!("Kimi Code usages.{field}");
        let stated = usages.get(field).filter(|pool| !pool.is_null());
        let pool = stated.map(|pool| object(Some(pool), &path)).transpose()?;
        Ok(pool.map(|pool| (pool, path)))
    };
    let mut windows = Vec::new();
    for (id, field) in WINDOW_FIELDS {
        let Some((entry, path)) = pool(field)? else { continue };
        windows.push(QuotaWindow {
            id,
            used_ratio: used_ratio(entry, &path)?,
            resets_at: timestamp(entry.get("reset_time"), &format!("{path}.reset_time"))?.to_owned(),
        });
    }
    // A part of the monthly window, and nothing without it.
    // https://github.com/MoonshotAI/kimi-code/blob/2a856a0d412cf1e5f31007547616c42418565efb/apps/kimi-code/src/utils/usage/usage-format.ts#L71-L77
    let is_monthly = windows.iter().any(|window| window.id == "monthly");
    let code = if is_monthly { pool("limit_month_code")? } else { None };
    let monthly_code_used_ratio = code.map(|(entry, path)| used_ratio(entry, &path)).transpose()?;
    Ok(AccountUsage {
        windows,
        monthly_code_used_ratio,
    })
}

/// `kimiCodeMetrics`.
pub fn metrics(usage: &AccountUsage) -> Vec<UpstreamMetricObservation> {
    let metric = |window: &QuotaWindow| UpstreamMetricObservation {
        name: "quota.used_percent".to_owned(),
        labels: json!({ "window": window.id }),
        value: window.used_ratio * 100.0,
    };
    usage.windows.iter().map(metric).collect()
}
