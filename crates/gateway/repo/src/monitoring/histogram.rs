//! Latency histogram edges. Port of
//! `gateway/repo/src/monitoring/performance-histogram.ts`.
//!
//! The edges are fitted to 30k+ real per-model, per-provider samples from
//! OpenRouter's public endpoint statistics
//! (<https://openrouter.ai/api/v1/models>) so the core of the distribution
//! lands on 8–10 buckets. TPOT edges sit exactly on the tokens-per-second
//! points people reason about (100, 50, 20, 10 tok/s).

pub(crate) const TTFT_UPPER_EDGES_MS: [i64; 19] = [
    100, 200, 300, 500, 700, 1_000, 1_400, 2_000, 2_800, 4_000, 5_500, 8_000, 12_000, 16_000, 24_000, 36_000, 60_000,
    120_000, 300_000,
];

pub(crate) const TPOT_UPPER_EDGES_US: [i64; 24] = [
    500, 1_000, 2_000, 3_333, 5_000, 6_667, 8_333, 10_000, 12_500, 14_286, 16_667, 20_000, 25_000, 33_333, 40_000,
    50_000, 66_667, 100_000, 150_000, 250_000, 500_000, 1_000_000, 2_500_000, 10_000_000,
];

/// `bucketForValue`: the bucket's exclusive lower and inclusive upper edge,
/// the latter `None` past the last edge.
pub(crate) fn bucket_for_value(edges: &[i64], value: f64) -> anyhow::Result<(i64, Option<i64>)> {
    if !value.is_finite() || value < 0.0 {
        let shown = match value {
            _ if value.is_nan() => "NaN".to_owned(),
            f64::INFINITY => "Infinity".to_owned(),
            f64::NEG_INFINITY => "-Infinity".to_owned(),
            _ => floway_json::js_number_string(value).expect("finite"),
        };
        anyhow::bail!("bucketForValue: expected finite non-negative number, got {shown}");
    }
    let at = edges.partition_point(|upper| (*upper as f64) < value);
    let lower = if at == 0 { 0 } else { edges[at - 1] };
    Ok((lower, edges.get(at).copied()))
}
