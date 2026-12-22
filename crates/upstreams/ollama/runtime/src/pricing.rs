//! What Ollama's models cost. Port of `upstreams/ollama/runtime/src/pricing.ts`.

use floway_pricing::{BillingMetric, ModelPricing, token_base_pricing};

/// Model ids, and what a million of their input tokens, of those read from a
/// cache and of output tokens cost.
type PricingRule = (
    &'static [&'static str],
    &'static str,
    Option<&'static str>,
    Option<&'static str>,
);

/// `STANDARD_PRICING`: requests are valued at the rates Ollama publishes. What
/// an account really uses, by `/api/usage`, may differ: there are discounts at
/// quiet hours, and billing has bounds of its own.
/// <https://ollama.com/pricing>
#[rustfmt::skip]
const STANDARD_PRICING: &[PricingRule] = &[
    // Cloud aliases are published under each family's tags page.
    // https://ollama.com/library/deepseek-v4.1-flash/tags
    (&["deepseek-v4.1-flash", "deepseek-v4.1-flash:cloud"], "0.30", Some("0.006"), Some("1.20")),
    // Cloudflare Clef is a decision model: it answers a state plus typed
    // questions and bills input only, so the vector carries no output rate.
    // https://ollama.com/pricing
    // https://ollama.com/library/clef/tags
    (&["clef", "clef:cloud", "clef:27b", "clef:27b-cloud"], "0.24", None, None),
    // https://ollama.com/library/kimi-k3.1-pro/tags
    (&["kimi-k3.1-pro", "kimi-k3.1-pro:cloud"], "2.00", Some("0.20"), Some("10.00")),
    // https://ollama.com/library/mimo-v2.6-flash/tags
    (&["mimo-v2.6-flash", "mimo-v2.6-flash:cloud"], "0.14", Some("0.0028"), Some("0.28")),
    // https://ollama.com/library/mimo-v2.6-pro/tags
    (&["mimo-v2.6-pro", "mimo-v2.6-pro:cloud"], "0.435", Some("0.0036"), Some("0.87")),
    // https://ollama.com/library/minimax-m3.1-flash/tags
    (&["minimax-m3.1-flash", "minimax-m3.1-flash:cloud"], "0.15", Some("0.015"), Some("0.60")),
    // https://ollama.com/library/muse-spark-open/tags
    (&["muse-spark-open", "muse-spark-open:cloud"], "1.25", Some("0.15"), Some("4.25")),
    // https://ollama.com/library/deepseek-v4-pro/tags
    (&["deepseek-v4-pro", "deepseek-v4-pro:0813", "deepseek-v4-pro:cloud", "deepseek-v4-pro:0813-cloud"], "1.32", Some("0.044"), Some("3.96")),
    // https://ollama.com/library/gemma4/tags
    (&["gemma4", "gemma4:31b", "gemma4:cloud", "gemma4:31b-cloud"], "0.14", Some("0.05"), Some("0.40")),
    // https://ollama.com/library/glm-5.2/tags
    (&["glm-5.2", "glm-5.2:cloud"], "1.40", Some("0.26"), Some("4.40")),
    // https://ollama.com/library/glm-5.3/tags
    (&["glm-5.3", "glm-5.3:cloud"], "1.40", Some("0.26"), Some("4.40")),
    // https://ollama.com/library/glm-5.3-flash/tags
    (&["glm-5.3-flash", "glm-5.3-flash:cloud"], "0.15", Some("0.03"), Some("0.50")),
    // https://ollama.com/library/gpt-oss/tags
    (&["gpt-oss:120b", "gpt-oss:120b-cloud"], "0.15", Some("0.014"), Some("0.60")),
    (&["gpt-oss:20b", "gpt-oss:20b-cloud"], "0.07", Some("0.035"), Some("0.30")),
    // https://ollama.com/library/kimi-k3/tags
    (&["kimi-k3", "kimi-k3:cloud"], "3.00", Some("0.30"), Some("15.00")),
    // https://ollama.com/library/kimi-k2.7-code/tags
    (&["kimi-k2.7-code", "kimi-k2.7-code:cloud"], "0.95", Some("0.19"), Some("4.00")),
    // https://ollama.com/library/kimi-k2.6/tags
    (&["kimi-k2.6", "kimi-k2.6:cloud"], "0.95", Some("0.16"), Some("4.00")),
    // https://ollama.com/library/minimax-m3/tags
    (&["minimax-m3", "minimax-m3:cloud"], "0.60", Some("0.12"), Some("2.40")),
    // https://ollama.com/library/minimax-m2.7/tags
    (&["minimax-m2.7", "minimax-m2.7:cloud"], "0.30", Some("0.06"), Some("1.20")),
    // https://ollama.com/library/mistral-large-4/tags
    (&["mistral-large-4", "mistral-large-4:cloud"], "0.70", Some("0.07"), Some("2.10")),
    // https://ollama.com/library/mistral-large-3/tags
    (&["mistral-large-3", "mistral-large-3:675b", "mistral-large-3:675b-cloud"], "0.50", None, Some("1.50")),
    // https://ollama.com/library/nemotron-3-nano/tags
    (&["nemotron-3-nano:30b", "nemotron-3-nano:30b-cloud"], "0.06", None, Some("0.24")),
    // https://ollama.com/library/nemotron-3-super/tags
    (&["nemotron-3-super", "nemotron-3-super:cloud"], "0.015", Some("0.015"), Some("0.60")),
    // https://ollama.com/library/nemotron-3-ultra/tags
    (&["nemotron-3-ultra", "nemotron-3-ultra:cloud"], "0.10", Some("0.10"), Some("3.00")),
];

/// `NOTIONAL_PRICING`: models Ollama publishes no rate for, those served
/// locally among them, are worth what an API equivalent costs. Unknown models
/// have no price.
#[rustfmt::skip]
const NOTIONAL_PRICING: &[PricingRule] = &[
    // https://deepinfra.com/Qwen/Qwen3-Coder-480B-A35B-Instruct
    (&["qwen3-coder:480b"], "0.3", None, Some("1.0")),
    // https://www.qwencloud.com/models/qwen3-coder-next
    (&["qwen3-coder-next"], "0.3", None, Some("1.5")),
    // https://www.qwencloud.com/models/qwen3.5-397b-a17b
    (&["qwen3.5:397b"], "0.6", None, Some("3.6")),
    // Historical first-party rates for retired DeepSeek releases.
    // https://api-docs.deepseek.com/quick_start/pricing
    (&["deepseek-v3.1:671b"], "0.56", Some("0.07"), Some("1.68")),
    (&["deepseek-v3.2"], "0.28", Some("0.028"), Some("0.42")),
    (&["deepseek-v4-flash", "deepseek-v4-flash:0731"], "0.14", Some("0.0028"), Some("0.28")),
    // https://docs.z.ai/guides/overview/pricing
    (&["glm-4.7"], "0.6", Some("0.11"), Some("2.2")),
    (&["glm-5"], "1.0", Some("0.2"), Some("3.2")),
    (&["glm-5.1"], "1.4", Some("0.26"), Some("4.4")),
    // https://platform.kimi.ai/docs/pricing/chat
    (&["kimi-k2.5"], "0.55", Some("0.1"), Some("2.9")),
    // https://platform.minimax.io/docs/guides/pricing-paygo
    (&["minimax-m2", "minimax-m2.1", "minimax-m2.5"], "0.3", Some("0.03"), Some("1.2")),
    // https://mistral.ai/pricing
    // https://openrouter.ai/mistralai/devstral-2512
    (&["devstral-2:123b"], "0.4", Some("0.04"), Some("2.0")),
    // https://openrouter.ai/mistralai/ministral-14b-2512
    (&["ministral-3:3b"], "0.1", Some("0.01"), Some("0.1")),
    (&["ministral-3:8b"], "0.15", Some("0.015"), Some("0.15")),
    (&["ministral-3:14b"], "0.2", Some("0.02"), Some("0.2")),
    // https://together.ai/models/essentialai/Rnj-1-Instruct
    (&["rnj-1:8b"], "0.15", None, Some("0.15")),
    // https://ai.google.dev/gemini-api/docs/pricing
    (&["gemini-3-flash-preview"], "0.5", Some("0.05"), Some("3.0")),
];

/// `pricingForOllamaModelId`.
pub fn pricing_for_model(id: &str) -> Option<ModelPricing> {
    // Of two rules for a model, a map keeps the later one.
    let mut rules = NOTIONAL_PRICING.iter().rev().chain(STANDARD_PRICING.iter().rev());
    let (_, input, cache_read, output) = rules.find(|(ids, ..)| ids.contains(&id))?;
    let rates = [
        (BillingMetric::InputTokens, Some(*input)),
        (BillingMetric::InputCacheReadTokens, *cache_read),
        (BillingMetric::OutputTokens, *output),
    ];
    let rates: Vec<_> = rates
        .into_iter()
        .filter_map(|(metric, rate)| Some((metric, rate?)))
        .collect();
    Some(token_base_pricing(&rates).expect("published rates are well formed"))
}
