//! Recorded usage. Port of the storage shapes in
//! `gateway/contracts/src/usage-metrics.ts`.

use std::collections::BTreeMap;

use floway_pricing::{
    BillingMetric, DecimalString, PriceVector, PricingError, PricingSelector, add_decimal_strings,
    decimal_string_to_number, parse_non_negative_decimal_string, rate,
};
use serde::{Deserialize, Serialize};

use crate::web_search::WebSearchBackendName;

pub const USAGE_UPSTREAM_DIMENSION_PREFIX: &str = "upstream:";
pub const USAGE_WITHOUT_UPSTREAM_DIMENSION_VALUE: &str = "none";
pub const TOKEN_USAGE_UNATTRIBUTED_USER_ID: i64 = 0;

/// `usageUpstreamFromDimensionValue`: the id of an upstream that a filter
/// offers, `None` for the usage without one.
pub fn usage_upstream_from_dimension_value(value: &str) -> Option<&str> {
    value.strip_prefix(USAGE_UPSTREAM_DIMENSION_PREFIX)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageMetricRecord {
    pub metric: BillingMetric,
    pub quantity: DecimalString,
    pub unit_price: Option<DecimalString>,
}

/// One bucket of recorded usage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageRecord {
    pub key_id: String,
    pub model: String,
    pub upstream: Option<String>,
    /// `YYYY-MM-DDTHH`, UTC.
    pub hour: String,
    /// `{}` is the base coordinate.
    pub pricing_selector: PricingSelector,
    pub requests: i64,
    pub metrics: Vec<UsageMetricRecord>,
}

/// Why `usageMetricRows` rejects a record.
#[derive(Debug, Clone, thiserror::Error)]
pub enum UsageMetricError {
    #[error("Duplicate usage metric: {0}")]
    Duplicate(&'static str),
    #[error("usage metric {metric} {field} must be canonical: {}", serde_json::Value::from(.value.as_str()))]
    NotCanonical {
        metric: &'static str,
        field: &'static str,
        value: String,
    },
    #[error(transparent)]
    Pricing(#[from] PricingError),
}

fn check_canonical(metric: BillingMetric, field: &'static str, value: &str) -> Result<(), UsageMetricError> {
    let metric = metric.as_str();
    if parse_non_negative_decimal_string(value, &format!("usage metric {metric} {field}"))? == value {
        Ok(())
    } else {
        Err(UsageMetricError::NotCanonical {
            metric,
            field,
            value: value.to_owned(),
        })
    }
}

/// `usageMetricRows`: the record's metrics once every one is distinct and in
/// canonical decimal form.
pub fn usage_metric_rows(record: &UsageRecord) -> Result<&[UsageMetricRecord], UsageMetricError> {
    for (at, row) in record.metrics.iter().enumerate() {
        if record.metrics[..at].iter().any(|seen| seen.metric == row.metric) {
            return Err(UsageMetricError::Duplicate(row.metric.as_str()));
        }
        check_canonical(row.metric, "quantity", &row.quantity)?;
        if let Some(unit_price) = &row.unit_price {
            check_canonical(row.metric, "unit price", unit_price)?;
        }
    }
    Ok(&record.metrics)
}

/// `UsageQuantities`: what a request used, in catalog order.
pub type UsageQuantities = BTreeMap<BillingMetric, DecimalString>;

/// `TokenUsage`: disjoint token counts as a protocol reports them. An absent
/// one is zero.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TokenUsage {
    pub input: Option<u64>,
    pub input_cache_read: Option<u64>,
    pub input_cache_write: Option<u64>,
    pub input_cache_write_1h: Option<u64>,
    pub input_image: Option<u64>,
    pub output: Option<u64>,
    pub output_image: Option<u64>,
    /// The upstream's normalized service tier, for pricing only.
    pub tier: Option<String>,
}

/// `tokenUsageQuantities`.
pub fn token_usage_quantities(tokens: &TokenUsage) -> UsageQuantities {
    [
        (BillingMetric::InputTokens, tokens.input),
        (BillingMetric::InputCacheReadTokens, tokens.input_cache_read),
        (BillingMetric::InputCacheWriteTokens, tokens.input_cache_write),
        (BillingMetric::InputCacheWrite1hTokens, tokens.input_cache_write_1h),
        (BillingMetric::InputImageTokens, tokens.input_image),
        (BillingMetric::OutputTokens, tokens.output),
        (BillingMetric::OutputImageTokens, tokens.output_image),
    ]
    .into_iter()
    .filter_map(|(metric, count)| Some((metric, count?.to_string())))
    .collect()
}

/// `usageMetrics`: the quantities with the price of each.
pub fn usage_metrics(quantities: &UsageQuantities, rates: Option<&PriceVector>) -> Vec<UsageMetricRecord> {
    quantities
        .iter()
        .map(|(metric, quantity)| UsageMetricRecord {
            metric: *metric,
            quantity: quantity.clone(),
            unit_price: rates.and_then(|rates| rate(rates, *metric)),
        })
        .collect()
}

const INPUT_TOKEN_METRICS: [BillingMetric; 6] = [
    BillingMetric::InputTokens,
    BillingMetric::InputCacheReadTokens,
    BillingMetric::InputCacheWriteTokens,
    BillingMetric::InputCacheWrite1hTokens,
    BillingMetric::InputImageTokens,
    BillingMetric::InputAudioTokens,
];

/// `sumInputTokenQuantities`.
pub fn sum_input_token_quantities(quantities: &UsageQuantities) -> Result<Option<f64>, PricingError> {
    let mut total = None;
    for quantity in INPUT_TOKEN_METRICS.iter().filter_map(|metric| quantities.get(metric)) {
        *total.get_or_insert(0.0) += decimal_string_to_number(quantity)?;
    }
    Ok(total)
}

/// `outputTokenQuantity`.
pub fn output_token_quantity(quantities: &UsageQuantities) -> Result<Option<f64>, PricingError> {
    quantities
        .get(&BillingMetric::OutputTokens)
        .map(|quantity| decimal_string_to_number(quantity))
        .transpose()
}

/// `mergeUsageQuantities`.
pub fn merge_usage_quantities<'q>(
    entries: impl IntoIterator<Item = &'q UsageQuantities>,
) -> Result<UsageQuantities, PricingError> {
    let mut totals = UsageQuantities::new();
    for (metric, quantity) in entries.into_iter().flatten() {
        let total = match totals.get(metric) {
            Some(total) => add_decimal_strings(total, quantity)?,
            None => quantity.clone(),
        };
        totals.insert(*metric, total);
    }
    Ok(totals)
}

/// The dimensions a usage overview groups by, `None` being the total.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UsageOverviewAxis {
    None,
    KeyId,
    UserId,
    Model,
    Upstream,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UsageOverviewMetric {
    pub metric: BillingMetric,
    pub quantity: DecimalString,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UsageOverviewRecord {
    pub group: String,
    pub requests: i64,
    pub metrics: Vec<UsageOverviewMetric>,
    pub cost: Option<DecimalString>,
}

/// Empty lists do not filter.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageOverviewFilters {
    pub key_ids: Vec<String>,
    pub user_ids: Vec<i64>,
    pub models: Vec<String>,
    /// Dimension values: `upstream:<id>` or `none`.
    pub upstreams: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageOverviewAxes {
    pub none: Vec<UsageOverviewRecord>,
    pub key_id: Vec<UsageOverviewRecord>,
    pub user_id: Vec<UsageOverviewRecord>,
    pub model: Vec<UsageOverviewRecord>,
    pub upstream: Vec<UsageOverviewRecord>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageDimensionValues {
    pub key_ids: Vec<String>,
    pub user_ids: Vec<i64>,
    pub models: Vec<String>,
    pub upstreams: Vec<String>,
}

/// One time bucket of a usage overview.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageOverviewResult {
    pub first_hour: String,
    pub last_hour: String,
    pub axes: UsageOverviewAxes,
    pub dimension_values: UsageDimensionValues,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebSearchUsageAction {
    Search,
    FetchPage,
}

impl WebSearchUsageAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Search => "search",
            Self::FetchPage => "fetch_page",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebSearchUsageRecord {
    pub backend: WebSearchBackendName,
    pub key_id: String,
    pub action: WebSearchUsageAction,
    pub hour: String,
    pub requests: i64,
}
