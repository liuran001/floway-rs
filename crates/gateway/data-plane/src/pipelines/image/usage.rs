//! Port of `pipelines/image/openai-images/lib/usage.ts`.

use anyhow::Result;
use floway_gateway_contracts::usage_metrics::TokenUsage;
use floway_json::Json;
use floway_protocols::openai_images::{is_completed_event, is_error_event};
use floway_upstream_runtime::ops::FramedEvent;

use crate::pipelines::common::{Ending, Measured, StreamMeter};
use crate::shared::usage::{count, number, token_usage};

/// The number at `name`, if it is stated. The error is one that is no number.
fn stated(usage: &Json, name: &str) -> Result<Option<f64>, ()> {
    match usage.get(name) {
        None => Ok(None),
        value => number(value).map(Some).ok_or(()),
    }
}

/// `splitModalityCounts`: a total as text and images. Without a split all of
/// it is text.
fn split(usage: &Json, total: &str, details: &str) -> Result<[Option<f64>; 2], ()> {
    let Some(total) = stated(usage, total)? else {
        return Ok([None, None]);
    };
    let (text, image) = match usage.get(details) {
        None => (None, None),
        Some(details @ (Json::Object(_) | Json::Array(_))) => {
            (stated(details, "text_tokens")?, stated(details, "image_tokens")?)
        }
        Some(_) => return Err(()),
    };
    Ok(match (text, image) {
        (None, None) => [Some(total), None],
        split => [split.0, split.1],
    })
}

/// `tokenUsageFromOpenAIImagesBody`. The usage is what an upstream states
/// well or nothing.
fn read(body: &Json) -> Option<TokenUsage> {
    let usage = body.get("usage")?;
    let input = split(usage, "input_tokens", "input_tokens_details").ok()?;
    let output = split(usage, "output_tokens", "output_tokens_details").ok()?;
    let of = |tokens: Option<f64>| tokens.and_then(count);
    Some(token_usage(TokenUsage {
        input: of(input[0]),
        input_image: of(input[1]),
        output: of(output[0]),
        output_image: of(output[1]),
        ..TokenUsage::default()
    }))
}

#[expect(clippy::unnecessary_wraps, reason = "other usages cannot always be read")]
pub fn measure(body: &Json) -> Result<Vec<Measured>> {
    Ok(vec![read(body).map(Measured::from).unwrap_or_default()])
}

/// `createOpenAIImagesStreamUsageAccumulator`.
#[derive(Default)]
pub struct Meter {
    completed: Option<Measured>,
}

impl StreamMeter<FramedEvent> for Meter {
    fn is_error(&self, event: &FramedEvent) -> bool {
        is_error_event(&event.event)
    }

    fn observe(&mut self, event: &FramedEvent) -> Result<()> {
        if is_completed_event(&event.event) {
            self.completed = Some(read(&event.event).map(Measured::from).unwrap_or_default());
        }
        Ok(())
    }

    fn finish(&mut self, _ending: Ending) -> Result<Vec<Measured>> {
        Ok(self.completed.take().into_iter().collect())
    }
}
