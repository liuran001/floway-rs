//! Port of `gateway/data-plane/src/shared/metering/performance.ts`.

use std::time::Duration;

use anyhow::Result;
use floway_gateway_contracts::metrics::PerformanceOperation;
use floway_gateway_contracts::performance::{PerformanceDimensions, PerformanceSample};
use floway_gateway_repo::Ctx;

use super::usage::count;

/// `PerformanceMetricsContext`.
#[derive(Debug, Clone)]
pub struct PerformanceContext {
    pub key_id: String,
    pub model: String,
    pub upstream: String,
    pub operation: PerformanceOperation,
    pub runtime_location: String,
}

/// How fast the output came.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OutputTiming {
    pub ttft_ms: f64,
    /// From the first token to the end of the response.
    pub decoding: Duration,
}

/// `Math.round`.
pub fn round(value: f64) -> f64 {
    (value + 0.5).floor()
}

/// Microseconds per output token after the first, of two or more.
///
/// The first observed decode signal approximates the first sampled token,
/// including private reasoning without visible text. The following interval is
/// estimated with one token less, as OpenTelemetry's
/// `gen_ai.server.time_per_output_token`
/// (<https://github.com/open-telemetry/semantic-conventions-genai/blob/953dd22e3cecd3a397d742c349d2435d59c8b771/docs/gen-ai/gen-ai-metrics.md#metric-gen_aiservertime_per_output_token>)
/// and Envoy AI Gateway
/// (<https://aigateway.envoyproxy.io/docs/capabilities/observability/metrics/>)
/// do.
pub fn tpot_us(decoding: Duration, output_tokens: f64) -> Option<f64> {
    (output_tokens >= 2.0).then(|| round(decoding.as_secs_f64() * 1e6 / (output_tokens - 1.0)))
}

/// `persistPerformanceSample`.
pub fn persist_performance_sample(
    repo: Ctx<'_>,
    context: PerformanceContext,
    failed: bool,
    timing: Option<OutputTiming>,
    output_tokens: f64,
) -> Result<()> {
    let dimensions = PerformanceDimensions {
        hour: repo.now_iso()[..13].to_owned(),
        key_id: context.key_id,
        model: context.model,
        upstream: context.upstream,
        operation: context.operation,
        runtime_location: context.runtime_location,
    };
    let measured = context.operation == PerformanceOperation::Chat && !(failed && count(output_tokens).is_none());
    match timing.filter(|_| measured) {
        None if failed => repo.performance().record_zero_output_error(&dimensions),
        None => repo.performance().record_neutral(&dimensions),
        Some(timing) => repo.performance().record_sample(&PerformanceSample {
            dimensions,
            ttft_ms: timing.ttft_ms,
            tpot_us: tpot_us(timing.decoding, output_tokens),
            success: !failed,
        }),
    }
}
