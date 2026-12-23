//! Per-public-model notional USD per million tokens pricing for Claude Code
//! subscriptions at Anthropic's public API rates. Port of
//! `upstreams/claude-code/runtime/src/pricing.ts`.
//! <https://docs.claude.com/en/docs/about-claude/pricing>

use floway_pricing::{BillingMetric, ModelPricing, token_pricing_entry};
use serde_json::{Map, Value, json};

use BillingMetric::{
    InputCacheReadTokens as CacheRead, InputCacheWrite1hTokens as CacheWrite1h, InputCacheWriteTokens as CacheWrite,
    InputTokens as Input, OutputTokens as Output,
};

/// `[input, cache_read, cache_write_5m, cache_write_1h, output]`.
type Rates = [&'static str; 5];

#[derive(Clone, Copy)]
enum Selector {
    Base,
    Fast,
    Over100k,
}

type Lanes = &'static [(Selector, Rates)];

const OPUS_RATES: Rates = ["5", "0.5", "6.25", "10", "25"];
const SONNET_RATES: Rates = ["3", "0.3", "3.75", "6", "15"];
const SONNET_5_6_RATES: Rates = ["2", "0.1", "2.5", "4", "10"];
const SONNET_5_5_RATES: Rates = ["2", "0.1", "2.5", "4", "10"];
const SONNET_5_RATES: Rates = ["2", "0.2", "2.5", "4", "10"];
const OPUS_5_6_RATES: Rates = ["4", "0.2", "5", "8", "20"];
const FABLE_5_1_RATES: Rates = ["10", "0.25", "12.5", "20", "50"];
const FABLE_5_RATES: Rates = ["10", "1", "12.5", "20", "50"];

const SONNET_PRICING: Lanes = &[(Selector::Base, SONNET_RATES)];
const SONNET_5_6_PRICING: Lanes = &[(Selector::Base, SONNET_5_6_RATES)];
const SONNET_5_5_PRICING: Lanes = &[(Selector::Base, SONNET_5_5_RATES)];
const SONNET_5_PRICING: Lanes = &[(Selector::Base, SONNET_5_RATES)];
const OPUS_PRICING: Lanes = &[(Selector::Base, OPUS_RATES)];
const OPUS_FAST6X_PRICING: Lanes = &[
    (Selector::Base, OPUS_RATES),
    (Selector::Fast, ["30", "3", "37.5", "60", "150"]),
];
const OPUS_FAST2X_PRICING: Lanes = &[
    (Selector::Base, OPUS_RATES),
    (Selector::Fast, ["10", "1", "12.5", "20", "50"]),
];
const OPUS_5_6_PRICING: Lanes = &[(Selector::Base, OPUS_5_6_RATES)];
const OPUS_5_5_PRICING: Lanes = &[
    (Selector::Base, ["4", "0.2", "5", "8", "20"]),
    (Selector::Fast, ["8", "0.4", "10", "16", "40"]),
];
const HAIKU_5_5_PRICING: Lanes = &[
    (Selector::Base, ["0.1", "0.01", "0.125", "0.2", "0.5"]),
    (Selector::Over100k, ["0.5", "0.05", "0.625", "1", "2.5"]),
];
const FABLE_5_2_PRICING: Lanes = &[
    (Selector::Base, ["8", "0.2", "10", "16", "40"]),
    (Selector::Fast, ["16", "0.4", "20", "32", "80"]),
];
const FABLE_5_1_PRICING: Lanes = &[(Selector::Base, FABLE_5_1_RATES)];
const FABLE_5_PRICING: Lanes = &[(Selector::Base, FABLE_5_RATES)];

/// `CLAUDE_CODE_MODEL_PRICING`.
#[rustfmt::skip]
const PRICING: &[(&str, Lanes)] = &[
    // https://platform.claude.com/docs/en/models/opus-5-6/overview
    // https://platform.claude.com/docs/en/about-claude/pricing
    // https://github.com/anomalyco/models.dev/blob/d4b479899b1bfde691cea9a4e0fd2fc66556a85f/providers/anthropic/models/claude-opus-5-6.toml
    ("claude-opus-5-6", OPUS_5_6_PRICING),
    // https://platform.claude.com/docs/en/models/opus-5-5/overview
    // https://platform.claude.com/docs/en/about-claude/pricing
    // https://github.com/anomalyco/models.dev/blob/1ba7a9dff9a2be54e824d7211475b8d9d3b4c5de/providers/anthropic/models/claude-opus-5-5.toml
    ("claude-opus-5-5", OPUS_5_5_PRICING),
    ("claude-opus-5", OPUS_FAST2X_PRICING),
    ("claude-opus-4-8", OPUS_FAST2X_PRICING),
    ("claude-opus-4-7", OPUS_FAST6X_PRICING),
    ("claude-opus-4-6", OPUS_FAST6X_PRICING),
    // https://platform.claude.com/docs/en/models/sonnet-5-6/overview
    // https://platform.claude.com/docs/en/about-claude/pricing
    // https://github.com/anomalyco/models.dev/blob/823c1309e6884685f36acbb410d640e1a666b5c7/providers/anthropic/models/claude-sonnet-5-6.toml
    ("claude-sonnet-5-6", SONNET_5_6_PRICING),
    ("claude-sonnet-5-5", SONNET_5_5_PRICING),
    ("claude-sonnet-5", SONNET_5_PRICING),
    ("claude-sonnet-4-6", SONNET_PRICING),
    // https://platform.claude.com/docs/en/models/haiku-5-5/overview
    // https://github.com/anomalyco/models.dev/blob/bde18f10ee3da7d5eb4cc07bfd3d374a93a8f025/providers/anthropic/models/claude-haiku-5-5.toml
    ("claude-haiku-5-5", HAIKU_5_5_PRICING),
    // https://platform.claude.com/docs/en/models/fable-5-2/overview
    // https://platform.claude.com/docs/en/about-claude/pricing
    // https://platform.claude.com/docs/en/build-with-claude/fast-mode
    // https://github.com/anomalyco/models.dev/blob/a12a641a9ac6d05316962d69b8e034e93af7e650/providers/anthropic/models/claude-fable-5-2.toml
    ("claude-fable-5-2", FABLE_5_2_PRICING),
    // https://platform.claude.com/docs/en/models/fable-5-1/overview
    // https://platform.claude.com/docs/en/about-claude/pricing
    // https://github.com/anomalyco/models.dev/blob/bf06cd2a3ae2922acd435ddc441ca5874f93ee8a/providers/anthropic/models/claude-fable-5-1.toml
    ("claude-fable-5-1", FABLE_5_1_PRICING),
    ("claude-fable-5", FABLE_5_PRICING),
    // https://platform.claude.com/docs/en/models/mythos-5-2/overview
    // https://platform.claude.com/docs/en/models/mythos-5-1/overview
    // https://platform.claude.com/docs/en/models/mythos-5/overview
    ("claude-mythos-5-2", FABLE_5_2_PRICING),
    ("claude-mythos-5-1", FABLE_5_1_PRICING),
    ("claude-mythos-5", FABLE_5_PRICING),
    ("claude-sonnet-4-5", SONNET_PRICING),
    ("claude-opus-4-5", OPUS_PRICING),
    ("claude-haiku-4-5", &[(Selector::Base, ["1", "0.1", "1.25", "2", "5"])]),
    ("claude-opus-4-1", &[(Selector::Base, ["15", "1.5", "18.75", "30", "75"])]),
];

/// `pricingForClaudeCodePublicModelId`.
pub fn pricing_for_public_model(model_id: &str) -> Option<ModelPricing> {
    let (_, lanes) = PRICING.iter().find(|(id, _)| *id == model_id)?;
    let entries = lanes
        .iter()
        .map(|(selector, rates)| {
            let pairs: Vec<_> = [Input, CacheRead, CacheWrite, CacheWrite1h, Output]
                .into_iter()
                .zip(*rates)
                .collect();
            let selector = match selector {
                Selector::Base => None,
                Selector::Fast => {
                    let mut map = Map::new();
                    map.insert("serviceTier".to_owned(), Value::String("fast".to_owned()));
                    Some(Value::Object(map))
                }
                Selector::Over100k => {
                    let mut map = Map::new();
                    map.insert("inputTokens".to_owned(), json!({ "operator": "gt", "value": 100_000 }));
                    Some(Value::Object(map))
                }
            };
            token_pricing_entry(&pairs, selector).expect("published Claude Code rates are well formed")
        })
        .collect();
    Some(ModelPricing { entries })
}
