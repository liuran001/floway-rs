//! Port of `anthropic-messages/lib/usage.ts`.

use anyhow::Result;
use floway_gateway_contracts::usage_metrics::TokenUsage;
use floway_json::{Json, JsonObject};
use floway_pricing::billable_service_tier;
use floway_protocols::anthropic_messages::{
    is_error, merge_usage_snapshot, split_cache_creation_tokens, usage_snapshot,
};

use super::kind;
use crate::pipelines::chat::completeness::Completeness;
use crate::pipelines::chat::first_output::is_anthropic_messages_output;
use crate::pipelines::common::{Ending, Measured, StreamMeter};
use crate::shared::usage::{BillableUsage, count, number};

/// Anthropic already counts the input without both kinds of cached tokens, and
/// tells the lifetimes of what it cached apart, which have prices of their own.
fn measure(usage: &JsonObject) -> Result<Option<Measured>> {
    let stated = |name| number(usage.get(name));
    let (input, output) = (stated("input_tokens"), stated("output_tokens"));
    if input.is_none() && output.is_none() {
        return Ok(None);
    }
    let written = |name| number(usage.get("cache_creation").and_then(|written| written.get(name)));
    let cached = split_cache_creation_tokens(
        stated("cache_creation_input_tokens"),
        written("ephemeral_5m_input_tokens"),
        written("ephemeral_1h_input_tokens"),
    )?;
    let tier = |name| billable_service_tier(usage.get(name).and_then(Json::as_str));
    let whole = |tokens: Option<f64>| tokens.and_then(count).unwrap_or(0);
    let billable = BillableUsage {
        input: whole(input),
        cache_read: whole(stated("cache_read_input_tokens")),
        cache_write: cached.five_minutes,
        cache_write_1h: cached.one_hour,
        output: whole(output),
        tier: tier("speed").or_else(|| tier("service_tier")).map(str::to_owned),
        ..BillableUsage::default()
    };
    Ok(Some(TokenUsage::from(billable).into()))
}

/// `anthropicMessagesUsageOptions`.
pub struct Meter {
    usage: JsonObject,
    measured: Option<Measured>,
}

impl Default for Meter {
    fn default() -> Self {
        Self {
            usage: usage_snapshot(None),
            measured: None,
        }
    }
}

impl StreamMeter for Meter {
    fn is_output(&self, event: &Json) -> bool {
        is_anthropic_messages_output(event)
    }

    fn is_error(&self, event: &Json) -> bool {
        is_error(event)
    }

    fn observe(&mut self, event: &Json) -> Result<()> {
        let usage = |holder: Option<&Json>| holder?.get("usage")?.as_object().cloned();
        self.usage = match kind(event) {
            "message_start" => usage_snapshot(usage(event.get("message")).as_ref()),
            "message_delta" => match usage(Some(event)) {
                Some(delta) => merge_usage_snapshot(&self.usage, &delta),
                None => return Ok(()),
            },
            _ => return Ok(()),
        };
        if let Some(measured) = measure(&self.usage)? {
            self.measured = Some(measured);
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

/// `createAnthropicMessagesStreamCompletenessTracker`.
#[derive(Default)]
pub struct Tracker(bool);

impl Completeness for Tracker {
    fn observe(&mut self, event: &Json) {
        self.0 |= matches!(kind(event), "message_stop" | "error");
    }

    fn is_complete(&self) -> bool {
        self.0
    }
}
