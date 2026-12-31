//! What Kimi's models would cost by the token, to value a subscription by. Port
//! of `upstreams/kimi-code/runtime/src/pricing.ts`; the comments tell what is
//! published and what is an estimate.
//!
//! Prices go by public ids: `kimi-for-coding` is K2.8 Preview, while
//! `kimi-for-coding-highspeed` is K2.7 Code.
//! <https://www.kimi.com/code/docs/en/kimi-code/models.html>

use floway_pricing::{BillingMetric, ModelPricing, token_pricing_entry};
use serde_json::json;

use BillingMetric::{
    InputCacheReadTokens as CacheRead, InputCacheWrite1hTokens as CacheWrite1h, InputCacheWriteTokens as CacheWrite,
    InputTokens as Input, OutputTokens as Output,
};

/// Dollars per million tokens.
type Rates = &'static [(BillingMetric, &'static str)];

/// `KIMI_CODE_MODEL_PRICING`: the rates at standard speed and, for models that
/// have or may get a fast variant, those of it.
#[rustfmt::skip]
const PRICING: &[(&str, Rates, Option<Rates>)] = &[
    // Of this server only. It has no Highspeed.
    // https://platform.kimi.ai/
    // https://www.kimi.ai/resources/kimi-k3-2-flash-pricing
    (
        "kimi-k3.2-flash",
        &[(Input, "0.3"), (CacheRead, "0.006"), (CacheWrite, "0.3"), (CacheWrite1h, "0.6"), (Output, "1.2")],
        None,
    ),
    // Highspeed doubles input, output and writes; cache reads stay at $0.20.
    // https://platform.kimi.ai/docs/pricing/chat
    // https://platform.kimi.ai/
    (
        "kimi-k3.1-pro",
        &[(Input, "2"), (CacheRead, "0.2"), (CacheWrite, "2"), (CacheWrite1h, "4"), (Output, "10")],
        Some(&[(Input, "4"), (CacheRead, "0.2"), (CacheWrite, "4"), (CacheWrite1h, "8"), (Output, "20")]),
    ),
    // There is no published card for a fast K3. The estimate doubles every
    // standard rate, for when a fast variant appears.
    // https://platform.kimi.ai/docs/pricing/chat
    // https://platform.kimi.ai/docs/pricing/batch
    (
        "kimi-k3",
        &[(Input, "3"), (CacheRead, "0.3"), (CacheWrite, "3"), (CacheWrite1h, "6"), (Output, "15")],
        Some(&[(Input, "6"), (CacheRead, "0.6"), (CacheWrite, "6"), (CacheWrite1h, "12"), (Output, "30")]),
    ),
    // Kimi Code has only the Highspeed lane of it, which takes fast mode. The
    // published standard card is the base, so that a standard lane may appear
    // under the same id. The table for K2 states no rate for cache writes.
    // https://www.kimi.com/code/docs/en/kimi-code/models.html
    // https://platform.kimi.ai/docs/pricing/chat
    // https://platform.kimi.ai/docs/pricing/batch
    (
        "kimi-k2.7-code",
        &[(Input, "0.95"), (CacheRead, "0.19"), (Output, "4")],
        Some(&[(Input, "1.9"), (CacheRead, "0.38"), (Output, "8")]),
    ),
    // K2.8 Preview has no published equivalent; the operator supplied these.
    // The estimate for fast doubles them.
    (
        "kimi-k2.8-preview",
        &[(Input, "0.95"), (CacheRead, "0.25"), (Output, "4")],
        Some(&[(Input, "1.9"), (CacheRead, "0.5"), (Output, "8")]),
    ),
];

/// `pricingForKimiCodePublicModelId`. Ids that are not published, such as those
/// of variants with a smaller context and of channels, have no price.
/// <https://platform.kimi.ai/docs/models>
/// <https://platform.kimi.ai/docs/pricing/chat>
pub fn pricing_for_public_model(id: &str) -> Option<ModelPricing> {
    let (_, standard, fast) = PRICING.iter().find(|(own, ..)| *own == id)?;
    let entry = |rates: Rates, tier: Option<&str>| {
        let selector = tier.map(|tier| json!({ "serviceTier": tier }));
        token_pricing_entry(rates, selector).expect("published rates are well formed")
    };
    let mut entries = vec![entry(standard, None)];
    if let Some(fast) = fast {
        entries.extend(["priority", "fast"].map(|tier| entry(fast, Some(tier))));
    }
    Some(ModelPricing { entries })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prices_k3_2_flash_at_its_one_speed() {
        let priced = |id| serde_json::to_value(pricing_for_public_model(id)).unwrap();
        let rates = json!({
            "input_tokens": "0.0000003",
            "input_cache_read_tokens": "0.000000006",
            "input_cache_write_tokens": "0.0000003",
            "input_cache_write_1h_tokens": "0.0000006",
            "output_tokens": "0.0000012",
        });
        assert_eq!(priced("kimi-k3.2-flash"), json!({ "entries": [{ "rates": rates }] }));
        assert_eq!(priced("kimi-k3.1-pro")["entries"].as_array().unwrap().len(), 3);
        assert_eq!(priced("kimi-k3.1-pro-256k"), json!(null));
    }
}
