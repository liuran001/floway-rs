//! Port of `stream.ts`, `terminal-event.ts`, `reassemble.ts`, `to-result.ts`
//! and `to-sse.ts`.

use std::collections::BTreeMap;

use floway_json::{Json, ObjectExt as _, SpilledTextError};

use super::events::result_to_events;
use crate::common::{
    Decoded, Frame, ProtocolStreamError, SseFrame, SseReadable, StreamDecoder, TargetFrame, TargetFrames, interpolate,
};

fn type_of(event: &Json) -> Option<&str> {
    event.get("type").and_then(Json::as_str)
}

/// Whether the event carries the finished response, which also follows a
/// streamed error.
/// <https://github.com/openresponses/openresponses/blob/92c12d96d7b61d6d15e2214daa5e9c6000ab6e1c/src/specifications/2026-04-24.mdx#L419-L444>
pub fn is_terminal_event(event: &Json) -> bool {
    matches!(
        type_of(event),
        Some("response.completed" | "response.incomplete" | "response.failed")
    )
}

pub fn is_stream_event(value: &Json) -> bool {
    type_of(value).is_some_and(|kind| !kind.is_empty())
}

/// The message of an error event, which states it at the top or in `error`.
fn error_message(event: &Json) -> Option<&str> {
    let nested = || event.get("error")?.get("message")?.as_str();
    event.get("message").and_then(Json::as_str).or_else(nested)
}

pub fn is_error_event(event: &Json) -> bool {
    type_of(event) == Some("error") && error_message(event).is_some()
}

/// Events around the output, which say nothing of it themselves. An unknown
/// event may be output, and expanding the response after it would repeat it.
fn lifecycle_event(event: &Json) -> Option<&'static str> {
    ["response.queued", "response.created", "response.in_progress"]
        .into_iter()
        .find(|kind| type_of(event) == Some(kind))
}

/// `normalizeOpenAIResponsesStreamEvents`: one canonical sequence of events
/// out of what upstreams send, over SSE or a WebSocket.
///
/// Some upstreams (notably Copilot for short prompts) send the finished
/// response without any of the events it is made of, so it is expanded into
/// them. Events without the `sequence_number` the specification requires get
/// one that continues the upstream's own.
#[derive(Debug, Default)]
pub struct EventNormalizer {
    saw_output: bool,
    sent_lifecycle: Vec<&'static str>,
    next_number: f64,
}

impl EventNormalizer {
    /// Reads an event; `raw` is its text, for errors.
    pub fn accept(&mut self, mut event: Json, raw: &str) -> Result<Decoded, ProtocolStreamError> {
        // The event union admits no keep-alive event.
        // https://github.com/openresponses/openresponses/blob/92c12d96d7b61d6d15e2214daa5e9c6000ab6e1c/src/specifications/2026-04-24.mdx#L459
        if type_of(&event) == Some("ping") {
            return Ok(Decoded::Skip);
        }
        let terminal = is_terminal_event(&event);
        if !self.saw_output {
            if let Some(response) = event.get("response").filter(|_| terminal) {
                let events = result_to_events(response).map_err(|error| ProtocolStreamError::Parse {
                    message: error.to_string(),
                    raw: raw.to_owned(),
                    source: None,
                })?;
                let unsent =
                    |event: &Json| lifecycle_event(event).is_none_or(|kind| !self.sent_lifecycle.contains(&kind));
                let mut events: Vec<_> = events.into_iter().filter(unsent).collect();
                for event in &mut events {
                    self.number(event);
                }
                return Ok(Decoded::Rest(events));
            }
            match lifecycle_event(&event) {
                Some(kind) => self.sent_lifecycle.push(kind),
                None => self.saw_output = !terminal && type_of(&event) != Some("error"),
            }
        }
        match event.get("sequence_number") {
            None => self.number(&mut event),
            Some(number) => {
                if let Some(number) = number.as_f64().filter(|number| *number >= self.next_number) {
                    self.next_number = number + 1.0;
                }
            }
        }
        Ok(if terminal {
            Decoded::Last(event)
        } else {
            Decoded::Event(event)
        })
    }

    fn number(&mut self, event: &mut Json) {
        if let Some(event) = event.as_object_mut() {
            event.set("sequence_number", self.next_number);
            self.next_number += 1.0;
        }
    }
}

/// `decodeOpenAIResponsesStream`.
#[derive(Debug, Default)]
pub struct ResponsesDecoder(EventNormalizer);

impl StreamDecoder for ResponsesDecoder {
    fn frame(&mut self, frame: &SseReadable) -> Result<Decoded, ProtocolStreamError> {
        const FRAMES: TargetFrames = TargetFrames {
            default_event_name: Some("response"),
            ..TargetFrames::new("OpenAI Responses")
        };
        let mut event = match FRAMES.read(frame)? {
            TargetFrame::Skip => return Ok(Decoded::Skip),
            TargetFrame::Done => return Ok(Decoded::End),
            TargetFrame::Json(event) => event,
        };
        let (SseReadable::Event(SseFrame { data, .. }) | SseReadable::Raw(data)) = frame;
        // Some upstreams state the type only in the frame.
        if let SseReadable::Event(SseFrame { event: Some(name), .. }) = frame
            && !name.is_empty()
            && !event.get("type").is_some_and(Json::is_truthy)
            && let Some(event) = event.as_object_mut()
        {
            event.set("type", name.as_str());
        }
        self.0.accept(event, data)
    }

    fn finish(&mut self) -> Result<(), ProtocolStreamError> {
        Ok(())
    }
}

pub fn to_sse(frame: &Frame) -> Result<SseFrame, SpilledTextError> {
    Ok(match frame {
        Frame::Done => SseFrame::new("[DONE]"),
        Frame::Event(event) => SseFrame {
            event: type_of(event).map(str::to_owned),
            data: event.stringify()?,
        },
    })
}

pub const MISSING_TERMINAL_MESSAGE: &str = "OpenAI Responses stream ended without a terminal event.";

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ResponsesStreamError {
    #[error("{message}")]
    Upstream { message: String, event: Json },
    #[error("{MISSING_TERMINAL_MESSAGE}")]
    MissingTerminal,
    #[error("OpenAI Responses stream ended with an event that carries no response.")]
    MissingResponse,
}

/// How a stream ended.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome<'a> {
    Response {
        event: &'a Json,
        response: &'a Json,
    },
    Error(&'a Json),
    MissingTerminal,
    /// The terminal event carries no response.
    MissingResponse,
}

/// Collects a stream. The first terminal event's response stays as it came:
/// repairing a vendor's is up to its upstream package.
#[derive(Debug, Default)]
pub struct ResponsesAccumulator {
    error: Option<Json>,
    terminal: Option<Json>,
    /// Finished items by output index.
    closed: BTreeMap<u64, Json>,
}

impl ResponsesAccumulator {
    pub fn accept(&mut self, event: &Json) {
        if is_error_event(event) {
            self.error = Some(event.clone());
        } else if type_of(event) == Some("response.output_item.done") {
            let index = event.get("output_index").and_then(Json::as_index);
            if let (Some(index), Some(item)) = (index, event.get("item")) {
                self.closed.insert(index, item.clone());
            }
        } else if self.terminal.is_none() && is_terminal_event(event) {
            self.terminal = Some(event.clone());
        }
    }

    pub fn output_item(&self, index: u64) -> Option<&Json> {
        self.closed.get(&index)
    }

    pub fn output_items(&self) -> impl Iterator<Item = &Json> {
        self.closed.values()
    }

    pub fn outcome(&self) -> Outcome<'_> {
        let Some(event) = &self.terminal else {
            return self.error.as_ref().map_or(Outcome::MissingTerminal, Outcome::Error);
        };
        let response = event.get("response").filter(|response| !response.is_null());
        let failed = type_of(event) == Some("response.failed")
            || response.is_some_and(|response| response.get("status").and_then(Json::as_str) == Some("failed"));
        match &self.error {
            Some(error) if failed => Outcome::Error(error),
            _ => response.map_or(Outcome::MissingResponse, |response| Outcome::Response {
                event,
                response,
            }),
        }
    }

    pub fn result(&self) -> Result<Json, ResponsesStreamError> {
        match self.outcome() {
            Outcome::Response { response, .. } => Ok(response.clone()),
            Outcome::Error(event) => Err(ResponsesStreamError::Upstream {
                message: error_message(event).map_or_else(|| interpolate(None), str::to_owned),
                event: event.clone(),
            }),
            Outcome::MissingTerminal => Err(ResponsesStreamError::MissingTerminal),
            Outcome::MissingResponse => Err(ResponsesStreamError::MissingResponse),
        }
    }
}

pub fn collect_to_result<'f>(frames: impl IntoIterator<Item = &'f Frame>) -> Result<Json, ResponsesStreamError> {
    let mut accumulator = ResponsesAccumulator::default();
    for frame in frames {
        let Frame::Event(event) = frame else { continue };
        accumulator.accept(event);
        if is_terminal_event(event) {
            break;
        }
    }
    accumulator.result()
}
