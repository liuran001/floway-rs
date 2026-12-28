//! Request logs. Port of `gateway/contracts/src/request-log-types.ts`.

use floway_pricing::{
    BillingMetric, DecimalString, PricingError, PricingSelector, add_decimal_strings, multiply_decimal_strings,
    parse_decimal_string,
};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;

use crate::usage_metrics::UsageMetricRecord;

/// `REQUEST_LOG_OUTCOMES`.
pub const REQUEST_LOG_OUTCOMES: [&str; 5] = ["ok", "upstream_error", "gateway_error", "failed", "aborted"];

/// `REQUEST_LOG_OPERATIONS`.
pub const REQUEST_LOG_OPERATIONS: [&str; 11] = [
    "chat",
    "completions",
    "embeddings",
    "images",
    "audio",
    "rerank",
    "decision",
    "search",
    "compact",
    "count_tokens",
    "unknown",
];

pub const REQUEST_LOG_RETENTION_MAX_DAYS: i64 = 3650;

/// `RequestLogOutcome`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestLogOutcome {
    Ok,
    UpstreamError,
    GatewayError,
    Failed,
    Aborted,
}

impl RequestLogOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::UpstreamError => "upstream_error",
            Self::GatewayError => "gateway_error",
            Self::Failed => "failed",
            Self::Aborted => "aborted",
        }
    }
}

/// `RequestLogOperation`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestLogOperation {
    Chat,
    Completions,
    Embeddings,
    Images,
    Audio,
    Rerank,
    Decision,
    Search,
    Compact,
    CountTokens,
    Unknown,
}

impl RequestLogOperation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Completions => "completions",
            Self::Embeddings => "embeddings",
            Self::Images => "images",
            Self::Audio => "audio",
            Self::Rerank => "rerank",
            Self::Decision => "decision",
            Self::Search => "search",
            Self::Compact => "compact",
            Self::CountTokens => "count_tokens",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestLogUsageMetric {
    pub metric: BillingMetric,
    pub quantity: DecimalString,
    pub unit_price: Option<DecimalString>,
    pub cost: Option<DecimalString>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestLogUsageDetail {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pricing_selector: Option<PricingSelector>,
    /// `Some(None)`: the upstream named no tier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<Option<String>>,
    pub metrics: Vec<RequestLogUsageMetric>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestLogFailoverAttempt {
    pub upstream_id: String,
    pub status: Option<i64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestLogAdminMeta {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_ip: Option<String>,
    pub runtime_location: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_request_id: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failover_attempts: Vec<RequestLogFailoverAttempt>,
    pub request_bytes: u64,
    pub response_bytes: u64,
}

fn js_number_or_null<S: Serializer>(value: &Option<f64>, serializer: S) -> Result<S::Ok, S::Error> {
    value.map(floway_json::js_number).serialize(serializer)
}

/// `RequestLogRecord`. `operation`, `outcome` and `target_api` are stored as
/// written; `usage_detail` and `admin_meta` are JSON the reader does not
/// validate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestLogRecord {
    pub id: String,
    pub started_at: i64,
    pub created_at: i64,
    pub user_id: i64,
    pub key_id: String,
    pub upstream_id: Option<String>,
    pub method: String,
    pub path: String,
    pub operation: String,
    pub requested_model: Option<String>,
    pub model: Option<String>,
    pub target_api: Option<String>,
    pub is_stream: bool,
    pub status: Option<i64>,
    pub outcome: String,
    pub duration_ms: i64,
    #[serde(serialize_with = "js_number_or_null")]
    pub ttft_ms: Option<f64>,
    #[serde(serialize_with = "js_number_or_null")]
    pub tpot_us: Option<f64>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    #[serde(rename = "cacheWrite1hTokens")]
    pub cache_write_1h_tokens: i64,
    pub cost_nanodollars: Option<i64>,
    pub cost_usd: Option<DecimalString>,
    pub usage_detail: Option<Value>,
    pub error_summary: Option<String>,
    pub admin_meta: Option<Value>,
    pub has_dump: bool,
}

/// The error summary of a client that left while it was sent events.
pub const CLIENT_LEFT_STREAM: &str = "Client cancelled response stream";
/// The same of a turn over a WebSocket.
pub const CLIENT_LEFT_WEB_SOCKET: &str = "responses ws turn failed (stopped=true, source-failed=false)";
/// The statuses by which an upstream says that the request itself is at fault.
/// Others of 4xx may as well be about its account, its limits or its models.
pub const REFUSED_REQUEST_STATUSES: [u16; 4] = [400, 413, 415, 422];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestLogStats {
    pub total_requests: i64,
    /// Every request that did not succeed.
    pub error_requests: i64,
    /// Those of `error_requests` that failed because of the client: it left,
    /// or its request was refused. They say nothing about how well Floway and
    /// its upstreams serve, so no success rate counts them.
    pub client_error_requests: i64,
    pub total_input_tokens: i64,
    pub total_output_tokens: i64,
    pub total_cache_read_tokens: i64,
    pub total_cache_write_tokens: i64,
    pub total_cost_nanodollars: i64,
    pub total_cost_usd: DecimalString,
    pub rpm: i64,
    pub tpm: i64,
}

/// `nanodollarsToDecimalUsd`.
pub fn nanodollars_to_decimal_usd(nanodollars: i64) -> DecimalString {
    let sign = if nanodollars < 0 { "-" } else { "" };
    let abs = nanodollars.unsigned_abs();
    let text = format!("{sign}{}.{:09}", abs / 1_000_000_000, abs % 1_000_000_000);
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// `decimalUsdToNanodollars`: rounded half up at the tenth digit.
pub fn decimal_usd_to_nanodollars(cost_usd: &str) -> Result<i64, PricingError> {
    let canonical = parse_decimal_string(cost_usd, "costUsd")?;
    let (negative, unsigned) = match canonical.strip_prefix('-') {
        Some(unsigned) => (true, unsigned),
        None => (false, canonical.as_str()),
    };
    let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
    let digit = |at: usize| fraction.as_bytes().get(at).map_or(0, |digit| i64::from(digit - b'0'));
    let nanodollars = (0..9).fold(0, |nano, at| nano * 10 + digit(at)) + i64::from(digit(9) >= 5);
    let whole: i64 = whole.parse().expect("a canonical decimal has a whole part");
    let value = whole.saturating_mul(1_000_000_000).saturating_add(nanodollars);
    Ok(if negative { -value } else { value })
}

/// `computeUsageDetailCost`: each metric with what it cost, and the sum of
/// those that have a price.
pub fn compute_usage_detail_cost(
    metrics: &[UsageMetricRecord],
) -> Result<(Vec<RequestLogUsageMetric>, Option<DecimalString>), PricingError> {
    let mut total: Option<DecimalString> = None;
    let mut priced = Vec::with_capacity(metrics.len());
    for row in metrics {
        let cost = match &row.unit_price {
            Some(unit_price) => Some(multiply_decimal_strings(&row.quantity, unit_price)?),
            None => None,
        };
        if let Some(cost) = &cost {
            total = Some(match &total {
                Some(total) => add_decimal_strings(total, cost)?,
                None => cost.clone(),
            });
        }
        priced.push(RequestLogUsageMetric {
            metric: row.metric,
            quantity: row.quantity.clone(),
            unit_price: row.unit_price.clone(),
            cost,
        });
    }
    Ok((priced, total))
}

#[cfg(test)]
mod tests {
    use super::{decimal_usd_to_nanodollars, nanodollars_to_decimal_usd};

    #[test]
    fn dollars_round_half_up_to_nanodollars() {
        for (usd, expected) in [
            ("0", 0),
            ("1.5", 1_500_000_000),
            ("0.0000000014", 1),
            ("0.0000000015", 2),
            ("0.00000000149", 1),
            ("-0.0000000015", -2),
            ("12.03", 12_030_000_000),
        ] {
            assert_eq!(decimal_usd_to_nanodollars(usd).unwrap(), expected, "{usd}");
        }
    }

    #[test]
    fn nanodollars_print_as_canonical_decimals() {
        for (nanodollars, expected) in [
            (0, "0"),
            (1, "0.000000001"),
            (-1_500_000_000, "-1.5"),
            (100_000_000_000, "100"),
            (12_030_000_000, "12.03"),
        ] {
            assert_eq!(nanodollars_to_decimal_usd(nanodollars), expected);
        }
    }
}
