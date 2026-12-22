//! Recorded usage. Port of the storage shapes in
//! `gateway/contracts/src/usage-metrics.ts`.

use floway_pricing::{BillingMetric, DecimalString, PricingError, PricingSelector, parse_non_negative_decimal_string};
use serde::{Deserialize, Serialize};

use crate::web_search::WebSearchBackendName;

pub const USAGE_UPSTREAM_DIMENSION_PREFIX: &str = "upstream:";
pub const USAGE_WITHOUT_UPSTREAM_DIMENSION_VALUE: &str = "none";
pub const TOKEN_USAGE_UNATTRIBUTED_USER_ID: i64 = 0;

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
