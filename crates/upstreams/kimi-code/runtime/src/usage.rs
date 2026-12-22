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

/// `KimiCodeAccountUsage`. The two generations of plans have other windows.
/// Both state ratios in `usages`; what the absolute counters count is not
/// documented, and the official client shows percentages.
/// <https://github.com/MoonshotAI/kimi-cli/blob/9ab1286b8fe4e6bcd116949a27ce5e0ac3389c82/src/kimi_cli/ui/shell/usage.py#L255-L270>
#[derive(Debug, Clone, PartialEq)]
pub struct AccountUsage {
    pub windows: Vec<QuotaWindow>,
    /// The part of the monthly allowance that code used. It is no limit of its
    /// own.
    pub monthly_code_used_ratio: Option<f64>,
}

/// <https://github.com/MoonshotAI/kimi-code/blob/fec742878d73678082b304c887e4fb1564088c54/packages/oauth/src/managed-usage.ts#L114-L145>
/// <https://github.com/MoonshotAI/kimi-code/blob/fec742878d73678082b304c887e4fb1564088c54/packages/oauth/src/managed-usage.ts#L198-L204>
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

/// `readKimiCodeUsage`.
/// <https://github.com/MoonshotAI/kimi-code/blob/fec742878d73678082b304c887e4fb1564088c54/apps/kimi-code/src/utils/usage/usage-format.ts#L92-L114>
pub fn read_kimi_code_usage(value: Option<&Value>) -> Checked<AccountUsage> {
    let body = object(value, "Kimi Code usages")?;
    let usages = object(body.get("usages"), "Kimi Code usages.usages")?;
    let is_monthly = !body.contains_key("usage");
    let longer = if is_monthly {
        ("monthly", "limit_month_total")
    } else {
        ("weekly", "limit_7d")
    };
    let window = |(id, field): (&'static str, &str)| {
        let path = format!("Kimi Code usages.{field}");
        let entry = object(usages.get(field), &path)?;
        Ok(QuotaWindow {
            id,
            used_ratio: used_ratio(entry, &path)?,
            resets_at: timestamp(entry.get("reset_time"), &format!("{path}.reset_time"))?.to_owned(),
        })
    };
    let windows = [("five_hour", "limit_5h"), longer].into_iter().map(window);
    let windows = windows.collect::<Checked<_>>()?;
    let monthly_code_used_ratio = if is_monthly {
        let path = "Kimi Code usages.limit_month_code";
        Some(used_ratio(object(usages.get("limit_month_code"), path)?, path)?)
    } else {
        None
    };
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
