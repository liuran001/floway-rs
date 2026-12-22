//! Request logs. Port of `gateway/contracts/src/request-log-types.ts`.

use floway_pricing::DecimalString;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestLogStats {
    pub total_requests: i64,
    pub error_requests: i64,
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

#[cfg(test)]
mod tests {
    use super::nanodollars_to_decimal_usd;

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
