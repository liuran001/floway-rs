//! Port of `openai-chat-completions/lib/usage.ts` and of the
//! `normalize-stream` stage.

use anyhow::Result;
use floway_gateway_contracts::usage_metrics::TokenUsage;
use floway_json::{Json, JsonObject, ObjectExt};
use floway_pricing::billable_service_tier;
use floway_protocols::common::split_inclusive_input_tokens;
use floway_protocols::openai_chat_completions::is_error_event;
use floway_upstream_runtime::StreamFailure;
use floway_upstream_shared::model::UpstreamModel;
use floway_upstream_shared::options::{CachedTokensAccounting, VendorDialect};
use floway_upstream_shared::record::UpstreamSnapshot;

use super::shape::from_deepseek;
use crate::pipelines::chat::first_output::is_openai_chat_completions_output;
use crate::pipelines::common::{Ending, Measured, StreamMeter, Transform};
use crate::shared::usage::{
    BillableUsage, CacheTokens, CachedTokenCounts, count, folds_exclusive_cache_tokens, number, openai_cache_tokens,
};

/// Brings the usage of every upstream into OpenAI's shape and into a chunk of
/// its own, so that billing, translation and clients all see the same.
pub struct Normalize {
    is_deepseek: bool,
    declared_exclusive: bool,
    identity: String,
}

/// Some OpenAI-compatible streaming endpoints (such as Cloudflare Workers AI:
/// <https://developers.cloudflare.com/workers-ai/configuration/open-ai-compatibility/>)
/// emit an intermediate placeholder `usage` object whose prompt, completion,
/// and total counts are all zero while `prompt_tokens_details.cached_tokens`
/// is already populated, immediately before the final cumulative summary
/// chunk.
fn is_placeholder(usage: &JsonObject) -> bool {
    ["prompt_tokens", "completion_tokens", "total_tokens"]
        .iter()
        .all(|name| number(usage.get(*name)) == Some(0.0))
}

/// Moves a count that stands next to the others into `details`, unless that
/// has one.
fn nest(usage: &mut JsonObject, count: Option<f64>, details: &str, name: &str) {
    let stated = usage.get(details);
    if let Some(count) = count
        && number(stated.and_then(|stated| stated.get(name))).is_none()
    {
        let mut stated = stated.and_then(Json::as_object).cloned().unwrap_or_default();
        stated.set(name, count);
        usage.set(details, stated);
    }
}

impl Normalize {
    pub fn new(upstream: &UpstreamSnapshot, model: &UpstreamModel) -> Self {
        Self {
            is_deepseek: model.options.vendor_dialect == VendorDialect::Deepseek,
            declared_exclusive: model.options.usage_cached_tokens_accounting == CachedTokensAccounting::Exclusive,
            identity: format!("{}/{}", upstream.id, model.id),
        }
    }

    /// `normalizeOpenAIChatUsageObject`.
    fn usage(&self, usage: &mut JsonObject) -> Result<()> {
        let hits = usage.shift_remove("prompt_cache_hit_tokens");
        usage.shift_remove("prompt_cache_miss_tokens");
        let cached = usage.shift_remove("cached_tokens");
        let cached = number(hits.as_ref()).or_else(|| number(cached.as_ref()));
        nest(usage, cached, "prompt_tokens_details", "cached_tokens");
        let reasoning = usage.shift_remove("reasoning_tokens");
        let reasoning = number(reasoning.as_ref());
        nest(usage, reasoning, "completion_tokens_details", "reasoning_tokens");

        let count_of = |name| number(usage.get(name));
        let (Some(input), Some(output)) = (count_of("prompt_tokens"), count_of("completion_tokens")) else {
            return Ok(());
        };
        let cache = openai_cache_tokens(&Json::from(usage.clone()));
        if cache.read == 0.0 && cache.write == 0.0 {
            return Ok(());
        }
        let counts = CachedTokenCounts {
            input,
            output,
            total: count_of("total_tokens"),
            cache,
        };
        if folds_exclusive_cache_tokens(self.declared_exclusive, &counts, &self.identity)? {
            usage.set("prompt_tokens", input + cache.read + cache.write);
        }
        Ok(())
    }

    fn normalize(&self, mut event: Json, out: &mut Vec<Json>) -> Result<()> {
        if self.is_deepseek {
            from_deepseek(&mut event);
        }
        let has_choices = event
            .get("choices")
            .and_then(Json::as_array)
            .is_some_and(|choices| !choices.is_empty());
        let has_usage = event.get("usage").is_some_and(|usage| usage.as_object().is_some());
        let Some(chunk) = event.as_object_mut().filter(|_| has_usage) else {
            out.push(event);
            return Ok(());
        };
        let Some(usage) = chunk.get_mut("usage").and_then(Json::as_object_mut) else {
            unreachable!("a usage that was there")
        };
        let is_placeholder = is_placeholder(usage);
        if !is_placeholder {
            self.usage(usage)?;
        }
        if has_choices {
            let usage = chunk.shift_remove("usage");
            let summary = (!is_placeholder).then(|| {
                let mut summary = chunk.clone();
                summary.set("choices", Vec::new());
                summary.extend(usage.map(|usage| ("usage".to_owned(), usage)));
                Json::from(summary)
            });
            out.push(event);
            out.extend(summary);
        } else if !is_placeholder {
            out.push(event);
        }
        Ok(())
    }
}

impl Transform for Normalize {
    fn event(&mut self, event: Json, out: &mut Vec<Json>) -> Result<(), StreamFailure> {
        if is_error_event(&event) {
            out.push(event);
            return Ok(());
        }
        self.normalize(event, out).map_err(StreamFailure::Internal)
    }
}

/// `openaiChatCompletionsUsageOptions`.
#[derive(Default)]
pub struct Meter(Option<Measured>);

fn measure(usage: &Json, service_tier: Option<&str>) -> Result<Measured> {
    let details = usage.get("prompt_tokens_details");
    let detail = |name| number(details.and_then(|details| details.get(name)));
    let cache = CacheTokens {
        read: detail("cached_tokens").unwrap_or(0.0),
        write: detail("cache_creation_input_tokens")
            .or_else(|| detail("cache_write_tokens"))
            .unwrap_or(0.0),
    };
    let input = number(usage.get("prompt_tokens")).unwrap_or(0.0);
    let split = split_inclusive_input_tokens(input, Some(cache.read), Some(cache.write))?;
    let billable = BillableUsage {
        input: split.input,
        cache_read: split.cache_read,
        cache_write: split.cache_write,
        output: number(usage.get("completion_tokens")).and_then(count).unwrap_or(0),
        tier: billable_service_tier(service_tier).map(str::to_owned),
        ..BillableUsage::default()
    };
    Ok(TokenUsage::from(billable).into())
}

impl StreamMeter for Meter {
    fn is_output(&self, event: &Json) -> bool {
        is_openai_chat_completions_output(event)
    }

    fn is_error(&self, event: &Json) -> bool {
        is_error_event(event)
    }

    fn observe(&mut self, event: &Json) -> Result<()> {
        if let Some(usage) = event.get("usage").filter(|usage| usage.is_truthy())
            && !is_error_event(event)
        {
            let tier = event.get("service_tier").and_then(Json::as_str);
            self.0 = Some(measure(usage, tier)?);
        }
        Ok(())
    }

    fn finish(&mut self, ending: Ending) -> Result<Vec<Measured>> {
        Ok(match self.0.take() {
            Some(measured) => vec![measured],
            None if ending == Ending::Completed => vec![Measured::default()],
            None => Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use floway_json::{Json, json};

    use super::{Ending, Meter, StreamMeter};

    /// The answer is there already: a count that its usage lacks is none.
    #[test]
    fn a_usage_without_its_counts_fails_no_answer() {
        for usage in [
            json!({}),
            json!({ "prompt_tokens": Json::Null, "completion_tokens": "7" }),
            json!({ "prompt_tokens_details": json!({ "cached_tokens": Json::Null }) }),
        ] {
            let mut meter = Meter::default();
            meter
                .observe(&json!({ "usage": usage }))
                .expect("a usage that is taken as it is");
            assert_eq!(meter.finish(Ending::Completed).expect("what was measured").len(), 1);
        }
    }
}
