//! For clients that lose track of blocks that come interleaved: one after
//! another. Port of `pipelines/chat/common/lib/stream-compatibility.ts` and of
//! the `serialize-stream-items` stage.

use std::collections::VecDeque;

use anyhow::anyhow;
use floway_json::{Json, ObjectExt};
use floway_upstream_runtime::StreamFailure;
use floway_upstream_runtime::ops::EventStream;

use crate::pipelines::common::transform::{Transform, transform};

fn kind(event: &Json) -> &str {
    event.get("type").and_then(Json::as_str).unwrap_or_default()
}

/// Whether `agent` names `product` as a word of its own.
fn names(agent: &str, product: &str) -> bool {
    agent.match_indices(product).any(|(at, _)| {
        let is_free = |edge: Option<char>| edge.is_none_or(floway_json::string::is_js_whitespace);
        is_free(agent[..at].chars().next_back()) && is_free(agent[at + product.len()..].chars().next())
    })
}

/// These versions keep the state of their convenience events on the latest
/// block rather than on the one a delta belongs to.
///
/// - <https://github.com/vercel/ai/blob/2136151c3c249b86191bbbb7e7655d23df8947a2/packages/anthropic/src/anthropic-language-model.ts#L2732-L2747>
/// - <https://github.com/vercel/ai/blob/2136151c3c249b86191bbbb7e7655d23df8947a2/packages/anthropic/src/anthropic-provider.ts#L161-L168>
/// - <https://github.com/anthropics/anthropic-sdk-typescript/blob/d49bdab458000bcdffe77bd84b03293f31824fb3/src/lib/MessageStream.ts#L459-L509>
/// - <https://github.com/anthropics/anthropic-sdk-typescript/blob/d49bdab458000bcdffe77bd84b03293f31824fb3/src/client.ts#L978-L980>
pub fn needs_serial_anthropic_messages(user_agent: Option<&str>) -> bool {
    user_agent.is_some_and(|agent| names(agent, "ai-sdk-anthropic/4.0.71") || names(agent, "Anthropic/JS 0.131.0"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Start,
    Delta,
    End,
}

/// Which item an event is about, and what it does to it.
type Describe = fn(&Json) -> Option<(u64, Step)>;

struct Serial {
    describe: Describe,
    is_error: fn(&Json) -> bool,
    /// Events state their place in the stream.
    has_sequence_numbers: bool,
    current: Option<u64>,
    waiting: Vec<Json>,
    sequence: u64,
    has_failed: bool,
}

impl Serial {
    fn emit(&mut self, mut event: Json, out: &mut Vec<Json>) {
        if self.has_sequence_numbers
            && event.get("sequence_number").and_then(Json::as_index) != Some(self.sequence)
            && let Some(event) = event.as_object_mut()
        {
            event.set("sequence_number", self.sequence);
        }
        self.sequence += 1;
        out.push(event);
    }
}

impl Transform for Serial {
    fn event(&mut self, event: Json, out: &mut Vec<Json>) -> Result<(), StreamFailure> {
        // What waited goes before what waited behind it.
        let mut work: Vec<VecDeque<Json>> = vec![VecDeque::from([event])];
        while let Some(batch) = work.last_mut() {
            let Some(next) = batch.pop_front() else {
                work.pop();
                continue;
            };
            if (self.is_error)(&next) {
                self.waiting.clear();
                self.has_failed = true;
                self.emit(next, out);
                break;
            }
            let described = (self.describe)(&next);
            let waits = self.current.is_some_and(|current| match described {
                Some((index, _)) => index != current,
                None => !self.waiting.is_empty(),
            });
            if waits {
                self.waiting.push(next);
                continue;
            }
            if let Some((index, Step::Start)) = described {
                self.current = Some(index);
            }
            self.emit(next, out);
            if let Some((_, Step::End)) = described {
                self.current = None;
                if !self.waiting.is_empty() {
                    work.push(std::mem::take(&mut self.waiting).into());
                }
            }
        }
        Ok(())
    }

    fn end(&mut self, _: &mut Vec<Json>) -> Result<(), StreamFailure> {
        if self.waiting.is_empty() {
            return Ok(());
        }
        Err(StreamFailure::Internal(anyhow!(
            "Cannot serialize an interleaved stream whose active item never closed"
        )))
    }

    fn is_finished(&self) -> bool {
        self.has_failed
    }
}

fn serialize(
    events: EventStream,
    describe: Describe,
    is_error: fn(&Json) -> bool,
    has_sequence_numbers: bool,
) -> EventStream {
    transform(
        events,
        Serial {
            describe,
            is_error,
            has_sequence_numbers,
            current: None,
            waiting: Vec::new(),
            sequence: 0,
            has_failed: false,
        },
    )
}

/// `serializeAnthropicMessagesStream`.
pub fn serialize_anthropic_messages(events: EventStream) -> EventStream {
    let describe = |event: &Json| {
        let step = match kind(event) {
            "content_block_start" => Step::Start,
            "content_block_delta" => Step::Delta,
            "content_block_stop" => Step::End,
            _ => return None,
        };
        Some((event.get("index")?.as_index()?, step))
    };
    serialize(events, describe, |event| kind(event) == "error", false)
}

/// `serializeOpenAIResponsesStream`.
pub fn serialize_openai_responses(events: EventStream) -> EventStream {
    let describe = |event: &Json| {
        let step = match kind(event) {
            "response.output_item.added" => Step::Start,
            "response.output_item.done" => Step::End,
            _ => Step::Delta,
        };
        Some((event.get("output_index")?.as_index()?, step))
    };
    let is_error = |event: &Json| matches!(kind(event), "error" | "response.failed");
    serialize(events, describe, is_error, true)
}

#[cfg(test)]
mod tests {
    use floway_json::json;
    use futures_util::{StreamExt, stream};

    use super::*;

    #[test]
    fn knows_the_clients_that_need_it() {
        for agent in ["Anthropic/JS 0.131.0", "ai/7.0 ai-sdk-anthropic/4.0.71 runtime/node"] {
            assert!(needs_serial_anthropic_messages(Some(agent)));
        }
        for agent in ["Anthropic/JS 0.131.01", "xAnthropic/JS 0.131.0", ""] {
            assert!(!needs_serial_anthropic_messages(Some(agent)));
        }
    }

    #[tokio::test]
    async fn brings_items_one_after_another() {
        let step = |kind: &str, index: f64| json!({ "type": format!("content_block_{kind}"), "index": index });
        let ping = json!({ "type": "ping" });
        let events = vec![
            step("start", 0.0),
            step("start", 1.0),
            ping.clone(),
            step("delta", 0.0),
            step("start", 2.0),
            step("delta", 1.0),
            step("stop", 0.0),
            step("delta", 2.0),
            step("stop", 1.0),
            step("stop", 2.0),
        ];
        let events = serialize_anthropic_messages(Box::pin(stream::iter(events).map(Ok)));
        let events: Vec<Json> = events.map(Result::unwrap).collect().await;
        assert_eq!(
            events,
            [
                step("start", 0.0),
                step("delta", 0.0),
                step("stop", 0.0),
                step("start", 1.0),
                ping,
                step("delta", 1.0),
                step("stop", 1.0),
                step("start", 2.0),
                step("delta", 2.0),
                step("stop", 2.0),
            ]
        );
    }
}
