//! Upstream persistence. Mirrors `gateway/repo/src/upstreams`.

mod json;
mod metrics;
mod models;
mod records;
mod types;

pub use json::stored_alike;
pub use metrics::{UPSTREAM_METRICS_INTERVAL_MS, UpstreamMetricRecord, UpstreamMetrics};
pub use models::UpstreamModels;
pub use records::{UPSTREAM_STATE_WRITE_ATTEMPTS, Upstreams, read_hue_column, read_kind_column};
pub use types::*;
