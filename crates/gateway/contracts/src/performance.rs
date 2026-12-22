//! Port of `gateway/contracts/src/performance-types.ts`.

use serde::ser::SerializeMap as _;
use serde::{Deserialize, Serialize, Serializer};

use crate::metrics::PerformanceOperation;

fn js_number<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    floway_json::js_number(*value).serialize(serializer)
}

fn js_number_or_null<S: Serializer>(value: &Option<f64>, serializer: S) -> Result<S::Ok, S::Error> {
    value.map(floway_json::js_number).serialize(serializer)
}

/// Time to first token in milliseconds, or time per output token in
/// microseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PerformanceMetric {
    TtftMs,
    TpotUs,
}

impl PerformanceMetric {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TtftMs => "ttft_ms",
            Self::TpotUs => "tpot_us",
        }
    }
}

/// The coordinate of one performance row.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PerformanceDimensions {
    /// `YYYY-MM-DDTHH`, UTC.
    pub hour: String,
    pub key_id: String,
    pub model: String,
    pub upstream: String,
    pub operation: PerformanceOperation,
    pub runtime_location: String,
}

/// A request that produced output. `success` tells a healthy sample from a
/// failure after partial output, so the counters stay disjoint.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PerformanceSample {
    #[serde(flatten)]
    pub dimensions: PerformanceDimensions,
    pub ttft_ms: f64,
    /// Absent when fewer than two output tokens were reported.
    pub tpot_us: Option<f64>,
    pub success: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PerformanceBucketRow {
    pub metric: PerformanceMetric,
    pub lower: i64,
    /// `None`: the open-ended last bucket.
    pub upper: Option<i64>,
    pub count: i64,
}

/// Exactly one of `ttft_samples_ok`, `errors_with_output`, `errors_no_output`
/// and `neutral` counts each request, so they sum to `requests`.
/// `tpot_samples` counts a subset of the first two.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PerformanceMetricsRecord {
    #[serde(flatten)]
    pub dimensions: PerformanceDimensions,
    pub requests: i64,
    pub ttft_samples_ok: i64,
    pub errors_with_output: i64,
    pub errors_no_output: i64,
    pub neutral: i64,
    pub tpot_samples: i64,
    #[serde(serialize_with = "js_number")]
    pub ttft_ms_sum: f64,
    #[serde(serialize_with = "js_number")]
    pub tpot_us_sum: f64,
    pub buckets: Vec<PerformanceBucketRow>,
}

/// `PerformanceGroupBy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PerformanceGroupBy {
    None,
    KeyId,
    UserId,
    Model,
    Upstream,
    Operation,
    RuntimeLocation,
}

impl PerformanceGroupBy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::KeyId => "keyId",
            Self::UserId => "userId",
            Self::Model => "model",
            Self::Upstream => "upstream",
            Self::Operation => "operation",
            Self::RuntimeLocation => "runtimeLocation",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PerformanceDisplayRecord {
    pub bucket: String,
    pub group: String,
    pub requests: i64,
    pub errors: i64,
    pub ttft_samples: i64,
    pub tpot_samples: i64,
    pub neutral: i64,
    #[serde(serialize_with = "js_number_or_null")]
    pub ttft_ms_p50: Option<f64>,
    #[serde(serialize_with = "js_number_or_null")]
    pub ttft_ms_p95: Option<f64>,
    #[serde(serialize_with = "js_number_or_null")]
    pub ttft_ms_p99: Option<f64>,
    #[serde(serialize_with = "js_number_or_null")]
    pub tpot_us_p50: Option<f64>,
    #[serde(serialize_with = "js_number_or_null")]
    pub tpot_us_p95: Option<f64>,
    #[serde(serialize_with = "js_number_or_null")]
    pub tpot_us_p99: Option<f64>,
}

/// Empty lists do not filter.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PerformanceOverviewFilters {
    pub key_ids: Vec<String>,
    pub user_ids: Vec<i64>,
    pub models: Vec<String>,
    pub upstreams: Vec<String>,
    pub operations: Vec<String>,
    pub runtime_locations: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PerformanceOverviewAxes {
    pub none: Vec<PerformanceDisplayRecord>,
    pub key_id: Vec<PerformanceDisplayRecord>,
    pub user_id: Vec<PerformanceDisplayRecord>,
    pub model: Vec<PerformanceDisplayRecord>,
    pub upstream: Vec<PerformanceDisplayRecord>,
    pub operation: Vec<PerformanceDisplayRecord>,
    pub runtime_location: Vec<PerformanceDisplayRecord>,
}

/// The values each filter offers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PerformanceDimensionValues {
    pub models: Vec<String>,
    pub upstreams: Vec<String>,
    pub operations: Vec<String>,
    pub runtime_locations: Vec<String>,
    pub user_ids: Vec<i64>,
    pub key_ids: Vec<String>,
}

/// The TypeScript overview builds this object keys and users first, unlike the
/// slices.
fn overview_dimension_values<S: Serializer>(
    values: &PerformanceDimensionValues,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let mut map = serializer.serialize_map(Some(6))?;
    map.serialize_entry("keyIds", &values.key_ids)?;
    map.serialize_entry("userIds", &values.user_ids)?;
    map.serialize_entry("models", &values.models)?;
    map.serialize_entry("upstreams", &values.upstreams)?;
    map.serialize_entry("operations", &values.operations)?;
    map.serialize_entry("runtimeLocations", &values.runtime_locations)?;
    map.end()
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PerformanceOverviewResult {
    pub series: Vec<PerformanceDisplayRecord>,
    pub axes: PerformanceOverviewAxes,
    #[serde(serialize_with = "overview_dimension_values")]
    pub dimension_values: PerformanceDimensionValues,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PerformanceSliceRecord {
    pub group: String,
    pub requests: i64,
    pub errors: i64,
    pub ttft_samples: i64,
    pub tpot_samples: i64,
    pub neutral: i64,
    pub buckets: Vec<PerformanceBucketRow>,
}

/// One time bucket of performance slices.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PerformanceQuerySlice {
    pub first_hour: String,
    pub last_hour: String,
    pub rows: Vec<PerformanceSliceRecord>,
    pub dimension_values: PerformanceDimensionValues,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<PerformanceSliceRecord>,
}

/// `percentileFromBuckets`: interpolated within the bucket of the nearest rank.
pub fn percentile_from_buckets<'b>(
    buckets: impl IntoIterator<Item = &'b PerformanceBucketRow>,
    percentile: f64,
) -> Option<f64> {
    let mut buckets: Vec<_> = buckets.into_iter().collect();
    let total = buckets.iter().map(|bucket| bucket.count).sum::<i64>() as f64;
    if total <= 0.0 {
        return None;
    }
    // An integral rank is not rounded up because of a floating-point error.
    let rank = (total * percentile - 1e-9).ceil().min(total).max(1.0);
    buckets.sort_by_key(|bucket| (bucket.upper.is_none(), bucket.upper));
    let mut seen = 0.0;
    for bucket in buckets {
        let count = bucket.count as f64;
        if seen + count >= rank {
            let lower = bucket.lower as f64;
            let width = |upper: i64| (upper - bucket.lower) as f64;
            return Some(match bucket.upper {
                None => lower,
                Some(upper) => lower + width(upper) * (rank - seen) / (count + 1.0),
            });
        }
        seen += count;
    }
    unreachable!("the rank is at most the total")
}
