//! What the models would cost by the token, to value a subscription by. Port of
//! `upstreams/claude-code/runtime/src/pricing.ts`.
//! <https://docs.claude.com/en/docs/about-claude/pricing>
//!
//! Cache writes cost 1.25 times the input for five minutes and twice for an
//! hour. Reads mostly cost a tenth of it, on Opus 5.5 and Sonnet 5.5 half of
//! that, and on Fable 5.1 and 5.2 a quarter of a tenth.

use floway_pricing::{BillingMetric, ModelPricing, token_pricing_entry};
use serde_json::{Value, json};

use BillingMetric::{
    InputCacheReadTokens as CacheRead, InputCacheWrite1hTokens as CacheWrite1h, InputCacheWriteTokens as CacheWrite,
    InputTokens as Input, OutputTokens as Output,
};

/// Dollars per million tokens: of input, of cache reads, of writes for five
/// minutes and for an hour, and of output.
type Rates = [&'static str; 5];

/// Beside the standard rates.
#[derive(Clone, Copy)]
enum Other {
    None,
    /// Of fast mode.
    /// <https://platform.claude.com/docs/en/build-with-claude/fast-mode>
    Fast(Rates),
    /// Of the whole request once its prompt has more than 100,000 tokens.
    Long(Rates),
}

const SONNET: Rates = ["3", "0.3", "3.75", "6", "15"];
const OPUS: Rates = ["5", "0.5", "6.25", "10", "25"];
const OPUS_FAST_6X: Other = Other::Fast(["30", "3", "37.5", "60", "150"]);
const OPUS_FAST_2X: Other = Other::Fast(["10", "1", "12.5", "20", "50"]);
const FABLE_5_2: Rates = ["8", "0.2", "10", "16", "40"];
const FABLE_5_2_FAST: Other = Other::Fast(["16", "0.4", "20", "32", "80"]);
const FABLE_5_1: Rates = ["10", "0.25", "12.5", "20", "50"];
const FABLE_5: Rates = ["10", "1", "12.5", "20", "50"];

/// `CLAUDE_CODE_MODEL_PRICING`.
#[rustfmt::skip]
const PRICING: &[(&str, Rates, Other)] = &[
    // https://platform.claude.com/docs/en/models/opus-5-5/overview
    // https://platform.claude.com/docs/en/about-claude/pricing
    // https://github.com/anomalyco/models.dev/blob/1ba7a9dff9a2be54e824d7211475b8d9d3b4c5de/providers/anthropic/models/claude-opus-5-5.toml
    ("claude-opus-5-5", ["4", "0.2", "5", "8", "20"], Other::Fast(["8", "0.4", "10", "16", "40"])),
    ("claude-opus-5", OPUS, OPUS_FAST_2X),
    ("claude-opus-4-8", OPUS, OPUS_FAST_2X),
    ("claude-opus-4-7", OPUS, OPUS_FAST_6X),
    ("claude-opus-4-6", OPUS, OPUS_FAST_6X),
    // https://support.claude.com/en/articles/11940350-claude-code-model-configuration
    // https://platform.claude.com/docs/en/models/sonnet-5-5/overview
    ("claude-sonnet-5-5", ["2", "0.1", "2.5", "4", "10"], Other::None),
    // https://platform.claude.com/docs/en/models/sonnet-5/overview
    ("claude-sonnet-5", ["2", "0.2", "2.5", "4", "10"], Other::None),
    ("claude-sonnet-4-6", SONNET, Other::None),
    // https://platform.claude.com/docs/en/models/haiku-5-5/overview
    // https://github.com/anomalyco/models.dev/blob/bde18f10ee3da7d5eb4cc07bfd3d374a93a8f025/providers/anthropic/models/claude-haiku-5-5.toml
    ("claude-haiku-5-5", ["0.1", "0.01", "0.125", "0.2", "0.5"], Other::Long(["0.5", "0.05", "0.625", "1", "2.5"])),
    // https://platform.claude.com/docs/en/models/fable-5-2/overview
    // https://github.com/anomalyco/models.dev/blob/a12a641a9ac6d05316962d69b8e034e93af7e650/providers/anthropic/models/claude-fable-5-2.toml
    ("claude-fable-5-2", FABLE_5_2, FABLE_5_2_FAST),
    // https://platform.claude.com/docs/en/models/fable-5-1/overview
    // https://github.com/anomalyco/models.dev/blob/bf06cd2a3ae2922acd435ddc441ca5874f93ee8a/providers/anthropic/models/claude-fable-5-1.toml
    ("claude-fable-5-1", FABLE_5_1, Other::None),
    ("claude-fable-5", FABLE_5, Other::None),
    // Listed only for organizations of the Trusted Access program. Each release
    // costs what the Fable of its number does.
    // https://platform.claude.com/docs/en/models/mythos-5-2/overview
    // https://platform.claude.com/docs/en/models/mythos-5-1/overview
    // https://platform.claude.com/docs/en/models/mythos-5/overview
    ("claude-mythos-5-2", FABLE_5_2, FABLE_5_2_FAST),
    ("claude-mythos-5-1", FABLE_5_1, Other::None),
    ("claude-mythos-5", FABLE_5, Other::None),
    ("claude-sonnet-4-5", SONNET, Other::None),
    ("claude-opus-4-5", OPUS, Other::None),
    ("claude-haiku-4-5", ["1", "0.1", "1.25", "2", "5"], Other::None),
    ("claude-opus-4-1", ["15", "1.5", "18.75", "30", "75"], Other::None),
];

/// `pricingForClaudeCodePublicModelId`.
pub fn pricing_for_public_model(id: &str) -> Option<ModelPricing> {
    let (_, standard, other) = PRICING.iter().find(|(own, ..)| *own == id)?;
    let entry = |rates: &Rates, selector: Option<Value>| {
        let metrics = [Input, CacheRead, CacheWrite, CacheWrite1h, Output];
        let rates: Vec<_> = metrics.into_iter().zip(*rates).collect();
        token_pricing_entry(&rates, selector).expect("published rates are well formed")
    };
    let mut entries = vec![entry(standard, None)];
    match other {
        Other::None => {}
        Other::Fast(rates) => entries.push(entry(rates, Some(json!({ "serviceTier": "fast" })))),
        Other::Long(rates) => {
            let is_long = json!({ "operator": "gt", "value": 100_000 });
            entries.push(entry(rates, Some(json!({ "inputTokens": is_long }))));
        }
    }
    Some(ModelPricing { entries })
}
