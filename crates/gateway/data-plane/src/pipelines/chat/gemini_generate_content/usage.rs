//! Port of `gemini-generate-content/lib/usage.ts`.

use anyhow::Result;
use floway_gateway_contracts::usage_metrics::TokenUsage;
use floway_json::{Json, JsonObject, ObjectExt, json};
use floway_pricing::billable_service_tier;
use floway_protocols::common::split_inclusive_input_tokens;
use floway_protocols::gemini_generate_content::{CandidateCompletion, is_error_event, is_terminal_event};
use indexmap::IndexMap;

use crate::pipelines::chat::completeness::Completeness;
use crate::pipelines::chat::first_output::is_gemini_generate_content_output;
use crate::pipelines::common::{Ending, Measured, StreamMeter};
use crate::shared::usage::{BillableUsage, count, number};

/// `sumModalityTokenCounts`.
fn sum_details(left: Option<&[Json]>, right: Option<&[Json]>) -> Option<Json> {
    if left.is_none() && right.is_none() {
        return None;
    }
    let mut totals: IndexMap<String, Option<f64>> = IndexMap::new();
    let mut others = Vec::new();
    for entry in left.into_iter().chain(right).flatten() {
        let Some(modality) = entry.get("modality").and_then(Json::as_str) else {
            others.push(entry.clone());
            continue;
        };
        let tokens = number(entry.get("tokenCount"));
        match totals.get_mut(modality) {
            None => {
                totals.insert(modality.to_owned(), tokens);
            }
            Some(total) => *total = tokens.map_or(*total, |tokens| Some(total.unwrap_or(0.0) + tokens)),
        }
    }
    let totals = totals
        .into_iter()
        .map(|(modality, tokens)| json!({ "modality": modality, "tokenCount"?: tokens }));
    Some(totals.chain(others).collect::<Vec<_>>().into())
}

/// `sumGeminiGenerateContentUsage`: what several turns used together. Counts
/// that Floway does not know are added up too, and of what is no count the
/// latest stays.
pub fn sum(left: Option<Json>, right: Option<&Json>) -> Option<Json> {
    let right = right.filter(|usage| !usage.is_null());
    let Some(left) = left.filter(|usage| !usage.is_null()) else {
        return right.cloned();
    };
    let Some(right) = right else { return Some(left) };
    let mut merged = JsonObject::new();
    let names = [&left, right].into_iter().filter_map(Json::as_object);
    for name in names.flat_map(JsonObject::keys) {
        if merged.contains_key(name) {
            continue;
        }
        let (left, right) = (left.get(name), right.get(name));
        let is_details = matches!(
            name.as_str(),
            "promptTokensDetails" | "cacheTokensDetails" | "candidatesTokensDetails" | "toolUsePromptTokensDetails"
        );
        if is_details {
            let items = |value: Option<&Json>| value.and_then(Json::as_array).map(<[Json]>::to_vec);
            if let Some(details) = sum_details(items(left).as_deref(), items(right).as_deref()) {
                merged.set(name, details);
            }
        } else if let (left, right) = (number(left), number(right))
            && (left.is_some() || right.is_some())
        {
            merged.set(name, left.unwrap_or(0.0) + right.unwrap_or(0.0));
        } else if let Some(latest) = right.or(left) {
            merged.set(name, latest);
        }
    }
    Some(merged.into())
}

/// `billableUsageFromGeminiGenerateContentUsage`. Gemini's counts add up as
/// `totalTokenCount = promptTokenCount + candidatesTokenCount +
/// toolUsePromptTokenCount + thoughtsTokenCount`, where `promptTokenCount` has
/// the cached prefix in it. The results of tools are billed as input and
/// thoughts at the rate of text. Only generated images have a rate of their
/// own. The storage of a cache is billed apart from tokens, and no count tells
/// of it.
///
/// - <https://ai.google.dev/api/generate-content#UsageMetadata>
/// - <https://ai.google.dev/gemini-api/docs/pricing>
fn measure(usage: &Json) -> Result<Option<Measured>> {
    let stated = |name| number(usage.get(name));
    let (prompt, candidates) = (stated("promptTokenCount"), stated("candidatesTokenCount"));
    if prompt.is_none() && candidates.is_none() {
        return Ok(None);
    }
    let input = prompt.unwrap_or(0.0) + stated("toolUsePromptTokenCount").unwrap_or(0.0);
    let input = split_inclusive_input_tokens(input, stated("cachedContentTokenCount"), None)?;
    let candidates = candidates.unwrap_or(0.0);
    let details = usage.get("candidatesTokensDetails").and_then(Json::as_array);
    let images = details.unwrap_or_default().iter().filter(|entry| {
        let modality = entry.get("modality").and_then(Json::as_str);
        modality.is_some_and(|modality| modality.eq_ignore_ascii_case("image"))
    });
    let images: f64 = images
        .filter_map(|entry| number(entry.get("tokenCount")))
        .filter(|tokens| *tokens > 0.0)
        .sum();
    let images = images.min(candidates);
    let whole = |tokens: f64| count(tokens).unwrap_or(0);
    let billable = BillableUsage {
        input: input.input,
        cache_read: input.cache_read,
        output: whole(candidates - images + stated("thoughtsTokenCount").unwrap_or(0.0)),
        output_image: whole(images),
        tier: billable_service_tier(usage.get("serviceTier").and_then(Json::as_str)).map(str::to_owned),
        ..BillableUsage::default()
    };
    Ok(Some(TokenUsage::from(billable).into()))
}

/// `geminiGenerateContentUsageOptions`. The counts are of the response so far,
/// so the last ones are those of all of it.
#[derive(Default)]
pub struct Meter(Option<Measured>);

impl StreamMeter for Meter {
    fn is_output(&self, event: &Json) -> bool {
        is_gemini_generate_content_output(event)
    }

    fn is_error(&self, event: &Json) -> bool {
        is_error_event(event)
    }

    fn observe(&mut self, event: &Json) -> Result<()> {
        let usage = event.get("usageMetadata").filter(|_| !is_error_event(event));
        if let Some(usage) = usage
            && let Some(measured) = measure(usage)?
        {
            self.0 = Some(measured);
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

/// `createGeminiGenerateContentStreamCompletenessTracker`.
#[derive(Default)]
pub struct Tracker {
    candidates: CandidateCompletion,
    saw_terminal: bool,
}

impl Completeness for Tracker {
    fn observe(&mut self, event: &Json) {
        if is_terminal_event(event) {
            self.saw_terminal = true;
        } else {
            self.candidates.observe(event);
        }
    }

    fn is_complete(&self) -> bool {
        self.saw_terminal || self.candidates.is_complete()
    }
}
