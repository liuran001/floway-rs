//! Port of `openai-responses/lib/usage.ts` and of the `normalize-usage` stage.

use anyhow::Result;
use floway_gateway_contracts::usage_metrics::TokenUsage;
use floway_json::{Json, JsonObject, ObjectExt, json_object};
use floway_pricing::billable_service_tier;
use floway_protocols::common::split_inclusive_input_tokens;
use floway_protocols::openai_responses::{is_error_event, is_terminal_event};
use floway_upstream_runtime::StreamFailure;
use floway_upstream_runtime::ops::ResponsesAction;
use floway_upstream_shared::model::UpstreamModel;
use floway_upstream_shared::options::CachedTokensAccounting;
use floway_upstream_shared::record::UpstreamSnapshot;

use super::kind;
use crate::pipelines::chat::completeness::Completeness;
use crate::pipelines::chat::first_output::is_openai_responses_output;
use crate::pipelines::common::{Ending, Measured, StreamMeter, Transform};
use crate::shared::usage::{
    BillableUsage, CacheTokens, CachedTokenCounts, count, folds_exclusive_cache_tokens, number,
};

/// `sumTokenDetails`: the counts of both, however deep.
fn sum_details(left: Option<&JsonObject>, right: Option<&JsonObject>) -> JsonObject {
    let mut sum = JsonObject::new();
    let names = left.into_iter().chain(right).flat_map(|details| details.keys());
    for name in names {
        if sum.contains_key(name) {
            continue;
        }
        let (left, right) = (
            left.and_then(|left| left.get(name)),
            right.and_then(|right| right.get(name)),
        );
        let (left_count, right_count) = (number(left), number(right));
        let (left, right) = (left.and_then(Json::as_object), right.and_then(Json::as_object));
        if left_count.is_some() || right_count.is_some() {
            sum.set(name, left_count.unwrap_or(0.0) + right_count.unwrap_or(0.0));
        } else if left.is_some() || right.is_some() {
            sum.set(name, sum_details(left, right));
        }
    }
    sum
}

/// `sumOpenAIResponsesUsage`: the usage of a response that took several turns.
/// That of a single one stays as it is.
pub fn sum_usage(left: Option<&Json>, right: Option<&Json>) -> Option<Json> {
    let stated = |usage: Option<&'_ Json>| usage.filter(|usage| !usage.is_null()).cloned();
    let (left, right) = match (stated(left), stated(right)) {
        (Some(left), Some(right)) => (left, right),
        (left, right) => return left.or(right),
    };
    let total = |name: &str| number(left.get(name)).unwrap_or(0.0) + number(right.get(name)).unwrap_or(0.0);
    // A sum of only some turns would be taken for that of all.
    let stated_total = number(left.get("total_tokens")).zip(number(right.get("total_tokens")));
    let details = |name: &str, always: &str| {
        let left = left.get(name).and_then(Json::as_object);
        let right = right.get(name).and_then(Json::as_object);
        (left.is_some() || right.is_some()).then(|| {
            let mut details = sum_details(left, right);
            details.entry(always.to_owned()).or_insert_with(|| 0_u64.into());
            details
        })
    };
    Some(Json::from(json_object! {
        "input_tokens": total("input_tokens"),
        "output_tokens": total("output_tokens"),
        "total_tokens"?: stated_total.map(|(left, right)| left + right),
        "input_tokens_details"?: details("input_tokens_details", "cached_tokens"),
        "output_tokens_details"?: details("output_tokens_details", "reasoning_tokens"),
    }))
}

/// Repairs two shapes of usage that upstreams have beside OpenAI's, before it
/// is billed, translated or passed on:
///
/// 1. `cache_creation_input_tokens` instead of `cache_write_tokens`.
///    <https://github.com/openai/openai-node/blob/d77cf24d9f3885739c6cba76bc009abf0ab97428/src/resources/responses/responses.ts#L7266-L7271>
///    <https://github.com/QuantumNous/new-api/blob/04dfcbb7128982d78b63a2ecb15f6d20c7305f44/relaykit/dto/openai_response.go#L262-L280>
/// 2. Cached tokens that are not part of `input_tokens`.
///    <https://github.com/openai/openai-openapi/blob/d4fb706e6e05d4cc9f1b33ca59b6e4f3e8edd439/openapi.yaml#L51043-L51049>
///    <https://platform.claude.com/docs/en/docs/build-with-claude/prompt-caching>
pub struct Normalize {
    declared_exclusive: bool,
    identity: String,
}

impl Normalize {
    pub fn new(upstream: &UpstreamSnapshot, model: &UpstreamModel) -> Self {
        Self {
            declared_exclusive: model.options.usage_cached_tokens_accounting == CachedTokensAccounting::Exclusive,
            identity: format!("{}/{}", upstream.id, model.id),
        }
    }

    /// `normalizeOpenAIResponsesUsageObject`.
    fn usage(&self, usage: &mut JsonObject) -> Result<()> {
        let details = usage.get_mut("input_tokens_details");
        if let Some(details) = details
            && details.get("cache_creation_input_tokens").is_some()
            && let Some(details) = details.as_object_mut()
        {
            let written = details.shift_remove("cache_creation_input_tokens");
            if let Some(written) = number(written.as_ref())
                && number(details.get("cache_write_tokens")).is_none()
            {
                details.set("cache_write_tokens", written);
            }
        }
        let count_of = |name| number(usage.get(name));
        let (Some(input), Some(output)) = (count_of("input_tokens"), count_of("output_tokens")) else {
            return Ok(());
        };
        let cache = cache_tokens(usage.get("input_tokens_details"));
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
            usage.set("input_tokens", input + cache.read + cache.write);
        }
        Ok(())
    }
}

fn cache_tokens(details: Option<&Json>) -> CacheTokens {
    let detail = |name| number(details.and_then(|details| details.get(name))).unwrap_or(0.0);
    CacheTokens {
        read: detail("cached_tokens"),
        write: detail("cache_write_tokens"),
    }
}

impl Transform for Normalize {
    fn event(&mut self, mut event: Json, out: &mut Vec<Json>) -> Result<(), StreamFailure> {
        let usage = event.get("response").and_then(|response| response.get("usage"));
        if usage.is_some_and(|usage| usage.as_object().is_some()) {
            let usage = event
                .as_object_mut()
                .and_then(|event| event.get_mut("response")?.as_object_mut())
                .and_then(|response| response.get_mut("usage")?.as_object_mut());
            if let Some(usage) = usage {
                self.usage(usage).map_err(StreamFailure::Internal)?;
            }
        }
        out.push(event);
        Ok(())
    }
}

/// `openaiResponsesUsageOptions`.
pub struct Meter {
    /// Compactions come at once, so their timing says nothing.
    is_timed: bool,
    measured: Option<Measured>,
}

impl Meter {
    pub fn new(action: ResponsesAction) -> Self {
        Self {
            is_timed: action != ResponsesAction::Compact,
            measured: None,
        }
    }
}

/// `billableUsageFromOpenAIResponsesResult`. `service_tier` is the tier that
/// served the request, whatever was asked for. There is one rate of cache
/// writes.
/// <https://developers.openai.com/api/docs/guides/priority-processing>
fn measure(response: &Json, usage: &Json) -> Result<Measured> {
    let cache = cache_tokens(usage.get("input_tokens_details"));
    let input = number(usage.get("input_tokens")).unwrap_or(0.0);
    let split = split_inclusive_input_tokens(input, Some(cache.read), Some(cache.write))?;
    let tier = response.get("service_tier").and_then(Json::as_str);
    let billable = BillableUsage {
        input: split.input,
        cache_read: split.cache_read,
        cache_write: split.cache_write,
        output: number(usage.get("output_tokens")).and_then(count).unwrap_or(0),
        tier: billable_service_tier(tier).map(str::to_owned),
        ..BillableUsage::default()
    };
    Ok(TokenUsage::from(billable).into())
}

impl StreamMeter for Meter {
    fn is_output(&self, event: &Json) -> bool {
        self.is_timed && is_openai_responses_output(event)
    }

    fn is_error(&self, event: &Json) -> bool {
        matches!(kind(event), "error" | "response.failed")
    }

    fn observe(&mut self, event: &Json) -> Result<()> {
        if let Some(response) = event.get("response")
            && let Some(usage) = response.get("usage").filter(|usage| usage.is_truthy())
        {
            self.measured = Some(measure(response, usage)?);
        }
        Ok(())
    }

    fn finish(&mut self, ending: Ending) -> Result<Vec<Measured>> {
        Ok(match self.measured.take() {
            Some(measured) => vec![measured],
            None if ending == Ending::Completed => vec![Measured::default()],
            None => Vec::new(),
        })
    }
}

/// `createOpenAIResponsesStreamCompletenessTracker`.
#[derive(Default)]
pub struct Tracker(bool);

impl Completeness for Tracker {
    fn observe(&mut self, event: &Json) {
        self.0 |= is_terminal_event(event) || is_error_event(event);
    }

    fn is_complete(&self) -> bool {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use floway_json::{Json, json};

    use super::{measure, sum_usage};

    #[test]
    fn the_total_of_several_turns_is_stated_only_when_each_states_its_own() {
        let turn = |total: Option<f64>| {
            let mut usage = json!({ "input_tokens": 10.0, "output_tokens": 2.0 });
            if let (Some(total), Some(usage)) = (total, usage.as_object_mut()) {
                usage.insert("total_tokens".into(), total.into());
            }
            usage
        };
        let total = |left, right| {
            let sum = sum_usage(Some(&turn(left)), Some(&turn(right))).expect("two turns with usage");
            assert_eq!(sum.get("input_tokens").and_then(Json::as_f64), Some(20.0));
            sum.get("total_tokens").and_then(Json::as_f64)
        };
        assert_eq!(total(Some(12.0), Some(12.0)), Some(24.0));
        assert_eq!(total(Some(12.0), None), None);
        assert_eq!(total(None, None), None);
    }

    /// The answer is there already: a count that its usage lacks is none.
    #[test]
    fn a_usage_without_its_counts_fails_no_answer() {
        for usage in [
            json!({}),
            json!({ "input_tokens": Json::Null, "output_tokens": "7" }),
            json!({ "input_tokens": 3.0, "input_tokens_details": json!({ "cached_tokens": Json::Null }) }),
        ] {
            measure(&json!({ "usage": usage.clone() }), &usage).expect("a usage that is taken as it is");
        }
        assert!(sum_usage(Some(&json!({})), Some(&json!({ "output_tokens": 2.0 }))).is_some());
    }
}
