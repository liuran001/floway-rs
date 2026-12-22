//! Reading token counts and recording what they cost. Port of
//! `gateway/data-plane/src/shared/metering/usage.ts`.

use anyhow::Result;
use floway_gateway_contracts::usage_metrics::{
    TokenUsage, UsageMetricRecord, UsageQuantities, UsageRecord, sum_input_token_quantities, usage_metrics,
};
use floway_gateway_repo::Ctx;
use floway_json::{Json, js_number_string};
use floway_pricing::{ModelPricing, PricingContext, PricingSelector, price_request};

/// A number however it is spelled, `7` or `7.0`.
pub fn number(value: Option<&Json>) -> Option<f64> {
    value?.as_number()?.as_finite()
}

/// A count worth recording. Upstreams that report parts of a token have
/// whole ones recorded.
pub fn count(value: f64) -> Option<u64> {
    (value >= 1.0).then_some(value as u64)
}

/// `tokenUsage`: without the categories nothing was used of.
pub fn token_usage(counts: TokenUsage) -> TokenUsage {
    let used = |count: Option<u64>| count.filter(|count| *count > 0);
    TokenUsage {
        input: used(counts.input),
        input_cache_read: used(counts.input_cache_read),
        input_cache_write: used(counts.input_cache_write),
        input_cache_write_1h: used(counts.input_cache_write_1h),
        input_image: used(counts.input_image),
        output: used(counts.output),
        output_image: used(counts.output_image),
        tier: counts.tier,
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CacheTokens {
    pub read: f64,
    pub write: f64,
}

/// `openAICacheTokensFromUsage`: the cached tokens of an OpenAI-shaped
/// `usage`. The field name and nesting depth vary by upstream.
///
/// Cache reads, in order of preference:
///   - `prompt_tokens_details.cached_tokens` — OpenAI canonical (vLLM,
///     llama.cpp, SGLang, Gemini OpenAI-compat, xAI, Mistral, OpenRouter,
///     Groq, Cerebras, Zhipu, Doubao, Qwen main, …).
///   - `prompt_cache_hit_tokens` — DeepSeek (paired with
///     `prompt_cache_miss_tokens`; `prompt_tokens` is `hit + miss`).
///   - `cached_tokens` — Moonshot / Kimi, Cohere v2 native, Qwen Singapore
///     legacy (top-level, no wrapper).
///
/// Cache writes, in order of preference:
///   - `prompt_tokens_details.cache_creation_input_tokens` — the native
///     Anthropic field name under OpenAI's wrapper.
///   - `prompt_tokens_details.cache_write_tokens` — OpenRouter
///     (Anthropic / Gemini-explicit / Alibaba-routed).
///
/// Each count is a part of `prompt_tokens`.
pub fn openai_cache_tokens(usage: &Json) -> CacheTokens {
    let details = usage.get("prompt_tokens_details");
    let detail = |name| details.and_then(|details| details.get(name));
    let first = |candidates: &[Option<&Json>]| {
        candidates
            .iter()
            .find_map(|candidate| number(*candidate))
            .unwrap_or(0.0)
    };
    CacheTokens {
        read: first(&[
            detail("cached_tokens"),
            usage.get("prompt_cache_hit_tokens"),
            usage.get("cached_tokens"),
        ]),
        write: first(&[detail("cache_creation_input_tokens"), detail("cache_write_tokens")]),
    }
}

#[derive(Debug, Clone, Copy)]
pub struct CachedTokenCounts {
    pub input: f64,
    pub output: f64,
    pub total: Option<f64>,
    pub cache: CacheTokens,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CachedTokenConvention {
    Inclusive,
    Exclusive,
}

/// `cachedTokenConventionFromTotals`: whether the upstream's `total_tokens`
/// shows that it counts the cached tokens inside or next to the input, if it
/// shows either.
///
/// OpenAI counts the cache buckets inside the input total; Anthropic counts
/// them alongside it, and a gateway projecting an Anthropic-shaped upstream
/// onto an OpenAI-shaped wire can carry that convention across. `total_tokens`
/// is the one field that witnesses which one the rest of the payload was
/// computed under: with a non-zero cache count the two sums differ by exactly
/// that count, so at most one matches. With no cache count the two
/// conventions coincide and there is nothing to decide. Neither sum reaching
/// the total means the upstream computes it on some third basis.
pub fn cached_token_convention(counts: &CachedTokenCounts) -> Option<CachedTokenConvention> {
    let cached = counts.cache.read + counts.cache.write;
    let total = counts.total?;
    if cached == 0.0 {
        return None;
    }
    let inclusive = counts.input + counts.output == total;
    let exclusive = counts.input + cached + counts.output == total;
    match (inclusive, exclusive) {
        (true, false) => Some(CachedTokenConvention::Inclusive),
        (false, true) => Some(CachedTokenConvention::Exclusive),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CachedTokenError {
    #[error(
        "usageCachedTokensAccounting is set to exclusive, but total_tokens says this upstream already counts the cache buckets inside the input total; folding would over-charge input by {cached} tokens — set usageCachedTokensAccounting to auto for {figures}"
    )]
    AlreadyInclusive { cached: String, figures: String },
    #[error(
        "cache counts exceed the input total and total_tokens does not say the cache buckets are reported outside it; if they are, set usageCachedTokensAccounting to exclusive for {figures}"
    )]
    MoreThanInput { figures: String },
}

/// `foldsExclusiveCacheTokens`: whether the cached tokens have to be added to
/// the input to make it a total.
///
/// Positive evidence folds on its own, whether or not anyone flagged the
/// upstream, because the alternative is either a torn stream or an input count
/// silently short by the cached prefix. The option settles the responses whose
/// totals witness nothing.
///
/// Evidence that contradicts the option means it is set on an upstream that
/// does not want it, and folding there over-charges the operator for cached
/// input at the full input rate. A cache count larger than the input total
/// with nothing to explain it underflows the split downstream regardless;
/// raising it here names the option.
///
/// An upstream that reported the input total exclusively and recomputed
/// `total_tokens` to match would read as inclusive here. No such upstream has
/// been observed: the two producers of the exclusive shape both leave a total
/// that witnesses it — Portkey sums all four buckets
/// (<https://github.com/Portkey-AI/gateway/blob/669825cbe89ee51569918b8f78a9db486fd69dd4/src/providers/anthropic/chatComplete.ts#L612-L627>),
/// and Charm Hyper passes the upstream's own total through untouched.
pub fn folds_exclusive_cache_tokens(
    declared_exclusive: bool,
    counts: &CachedTokenCounts,
    identity: &str,
) -> Result<bool, CachedTokenError> {
    let verdict = cached_token_convention(counts);
    let cached = counts.cache.read + counts.cache.write;
    let text = |number: f64| js_number_string(number).unwrap_or_else(|| number.to_string());
    let figures = || {
        format!(
            "{identity}: input={} cached={} output={} total={}",
            text(counts.input),
            text(cached),
            text(counts.output),
            counts.total.map_or_else(|| "absent".to_owned(), text),
        )
    };
    if declared_exclusive && verdict == Some(CachedTokenConvention::Inclusive) {
        return Err(CachedTokenError::AlreadyInclusive {
            cached: text(cached),
            figures: figures(),
        });
    }
    if declared_exclusive || verdict == Some(CachedTokenConvention::Exclusive) {
        return Ok(true);
    }
    if cached > counts.input {
        return Err(CachedTokenError::MoreThanInput { figures: figures() });
    }
    Ok(false)
}

/// `BillableUsage`: what an upstream turn cost, read from that upstream's own
/// usage in its own protocol. Pricing never reads the usage clients are sent,
/// whose protocol may have no field for a bucket Floway is billed for: an
/// Anthropic 1-hour cache write reaching an OpenAI Responses client, or a
/// cache-write count reaching Gemini, which has none.
///
/// Counts are exclusive — `input` excludes the cache buckets — because that is
/// how the buckets are priced.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BillableUsage {
    pub input: u64,
    pub input_image: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub cache_write_1h: u64,
    pub output: u64,
    pub output_image: u64,
    pub tier: Option<String>,
}

impl From<BillableUsage> for TokenUsage {
    fn from(usage: BillableUsage) -> Self {
        token_usage(Self {
            input: Some(usage.input),
            input_cache_read: Some(usage.cache_read),
            input_cache_write: Some(usage.cache_write),
            input_cache_write_1h: Some(usage.cache_write_1h),
            input_image: Some(usage.input_image),
            output: Some(usage.output),
            output_image: Some(usage.output_image),
            tier: usage.tier,
        })
    }
}

/// Quantities at the prices of the coordinate they fall on.
#[derive(Debug, Clone)]
pub struct PricedUsage {
    pub metrics: Vec<UsageMetricRecord>,
    pub selector: PricingSelector,
}

/// `priceRequest` over `pricingContextFromUsage`.
pub fn price_usage(
    pricing: Option<&ModelPricing>,
    quantities: &UsageQuantities,
    service_tier: Option<&str>,
) -> Result<PricedUsage> {
    let pricing = pricing.map(ModelPricing::compile).transpose()?;
    let context = PricingContext {
        service_tier,
        input_tokens: sum_input_token_quantities(quantities)?.map(|tokens| tokens as u64),
    };
    let priced = price_request(pricing.as_ref(), &context)?;
    Ok(PricedUsage {
        metrics: usage_metrics(quantities, priced.rates.as_ref()),
        selector: priced.selector,
    })
}

/// `recordUsage`.
pub fn record_usage(repo: Ctx<'_>, key_id: &str, model: &str, upstream: &str, priced: PricedUsage) -> Result<()> {
    let now = repo.now_iso();
    repo.usage().record(&UsageRecord {
        key_id: key_id.to_owned(),
        model: model.to_owned(),
        upstream: Some(upstream.to_owned()),
        hour: now[..13].to_owned(),
        pricing_selector: priced.selector,
        requests: 1,
        metrics: priced.metrics,
    })?;
    repo.api_keys().set_last_used_at(key_id, &now)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_count_however_they_are_spelled() {
        let usage = floway_json::parse(r#"{"a":7,"b":7.0,"c":7e0,"d":"7","e":null,"f":1e400}"#).unwrap();
        let read = |name| number(usage.get(name));
        assert_eq!(["a", "b", "c"].map(read), [Some(7.0); 3]);
        assert_eq!(["d", "e", "f", "g"].map(read), [None; 4]);
    }
    use floway_json::json;

    fn counts(input: f64, output: f64, total: Option<f64>, read: f64, write: f64) -> CachedTokenCounts {
        CachedTokenCounts {
            input,
            output,
            total,
            cache: CacheTokens { read, write },
        }
    }

    #[test]
    fn finds_cached_tokens_under_every_name() {
        let read = |usage: Json| openai_cache_tokens(&usage).read;
        assert_eq!(
            read(json!({ "prompt_tokens_details": json!({ "cached_tokens": 3.0 }), "cached_tokens": 9.0 })),
            3.0
        );
        assert_eq!(
            read(json!({ "prompt_cache_hit_tokens": 4.0, "cached_tokens": 9.0 })),
            4.0
        );
        assert_eq!(
            read(json!({ "prompt_tokens_details": Json::Null, "cached_tokens": 9.0 })),
            9.0
        );
        assert_eq!(read(json!({ "cached_tokens": "9" })), 0.0);
        let write = |details: Json| openai_cache_tokens(&json!({ "prompt_tokens_details": details })).write;
        assert_eq!(
            write(json!({ "cache_creation_input_tokens": 5.0, "cache_write_tokens": 6.0 })),
            5.0
        );
        assert_eq!(write(json!({ "cache_write_tokens": 6.0 })), 6.0);
    }

    #[test]
    fn totals_decide_the_convention() {
        use CachedTokenConvention::{Exclusive, Inclusive};
        let verdict = |total, read| cached_token_convention(&counts(10.0, 5.0, total, read, 0.0));
        assert_eq!(verdict(Some(15.0), 4.0), Some(Inclusive));
        assert_eq!(verdict(Some(19.0), 4.0), Some(Exclusive));
        assert_eq!(verdict(Some(99.0), 4.0), None);
        assert_eq!(verdict(Some(15.0), 0.0), None);
        assert_eq!(verdict(None, 4.0), None);
    }

    #[test]
    fn folding_follows_evidence_then_the_option() {
        let folds = |declared, counts| folds_exclusive_cache_tokens(declared, &counts, "up/m");
        assert_eq!(folds(false, counts(10.0, 5.0, Some(19.0), 4.0, 0.0)), Ok(true));
        assert_eq!(folds(false, counts(10.0, 5.0, Some(15.0), 4.0, 0.0)), Ok(false));
        assert_eq!(folds(true, counts(10.0, 5.0, None, 4.0, 0.0)), Ok(true));
        assert_eq!(folds(false, counts(10.0, 5.0, None, 4.0, 0.0)), Ok(false));
        assert_eq!(
            folds(true, counts(10.0, 5.0, Some(15.0), 3.0, 1.0))
                .unwrap_err()
                .to_string(),
            "usageCachedTokensAccounting is set to exclusive, but total_tokens says this upstream already counts the cache buckets inside the input total; folding would over-charge input by 4 tokens — set usageCachedTokensAccounting to auto for up/m: input=10 cached=4 output=5 total=15"
        );
        assert_eq!(
            folds(false, counts(1.0, 5.0, None, 3.0, 1.0)).unwrap_err().to_string(),
            "cache counts exceed the input total and total_tokens does not say the cache buckets are reported outside it; if they are, set usageCachedTokensAccounting to exclusive for up/m: input=1 cached=4 output=5 total=absent"
        );
    }
}
