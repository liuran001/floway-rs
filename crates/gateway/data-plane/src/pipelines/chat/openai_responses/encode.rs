//! Responses as clients get them. Port of the `encode-protocol-response` and
//! `collect-stream` stages.

use std::sync::Arc;

use anyhow::{Error, Result};
use floway_gateway_dump::DumpAccumulator;
use floway_gateway_runtime::DebugError;
use floway_json::{Json, JsonObject, ObjectExt, json, json_object};
use floway_protocols::common::{Frame, SseFrame, SseWritable};
use floway_protocols::openai_responses::{
    Outcome, ResponsesAccumulator, ResponsesStreamError, is_error_event, is_terminal_event, to_sse,
};
use floway_upstream_runtime::{OperationError, ResponseHead};

use super::{kind, text};
use crate::pipelines::common::errors::protocol_error;
use crate::pipelines::common::openai_errors::{openai_error_status, openai_internal_error};
use crate::pipelines::common::sse::default_keep_alive;
use crate::pipelines::common::{Collector, Services, SseEncoder};

/// Rust's `eventsource-stream` drops comments silently, so clients such as
/// OpenAI Codex never reset the idle timer of their stream on `: keepalive`,
/// but do on a `ping` event, which they then ignore. The stream helpers of the
/// official SDKs fail on such events (`openai-node` refuses types it does not
/// know, `openai-python` events before `response.created`), so a client's
/// settings have to ask for it.
///
/// - <https://github.com/jpopesculian/eventsource-stream/blob/3d46f1c758f9ee4681e9da0427556d24c53f9c01/src/event_stream.rs#L70>
/// - <https://github.com/openai/codex/blob/cc02805fc5bdf6690c3aae14678d5785c55909f8/codex-rs/codex-api/src/sse/responses.rs#L594-L602>
/// - <https://github.com/openai/codex/blob/cc02805fc5bdf6690c3aae14678d5785c55909f8/codex-rs/codex-api/src/sse/responses.rs#L622-L720>
pub fn keep_alive(services: &Services) -> SseWritable {
    if !services.caller.client_settings.openai_responses_ping_keep_alive.value {
        return default_keep_alive();
    }
    let mut ping = SseFrame::new(r#"{"type":"ping"}"#.to_owned());
    ping.event = Some("ping".into());
    SseWritable::Event(ping)
}

/// <https://github.com/openresponses/openresponses/blob/92c12d96d7b61d6d15e2214daa5e9c6000ab6e1c/src/specifications/2026-04-24.mdx#L82-L86>
fn done() -> SseWritable {
    SseWritable::Event(SseFrame::new("[DONE]".to_owned()))
}

/// What an error event says went wrong.
/// <https://github.com/openai/openai-node/blob/d77cf24d9f3885739c6cba76bc009abf0ab97428/src/resources/responses/responses.ts>
fn failure_of(event: &Json) -> JsonObject {
    let nested = event.get("error");
    let source = nested.unwrap_or(event);
    let stated = |name: &str| source.get(name).filter(|value| !value.is_null()).cloned();
    if nested.is_none() && event.get("message").is_none() {
        return json_object! { "code": "server_error", "message": "OpenAI Responses stream error" };
    }
    json_object! {
        "code": stated("code").unwrap_or_else(|| "server_error".into()),
        "message"?: source.get("message").cloned(),
        "type"?: nested.and_then(|error| error.get("type")).cloned(),
        "provider_specific_fields"?: source.get("provider_specific_fields").cloned(),
    }
}

/// `createOpenAIResponsesSseHandlers`.
#[derive(Default)]
pub struct Encoder {
    pub dump: Option<Arc<DumpAccumulator>>,
    /// The response as events described it last.
    announced: Option<Json>,
    upstream_failure: Option<JsonObject>,
    next_sequence: u64,
    has_ended: bool,
    accumulator: ResponsesAccumulator,
}

impl Encoder {
    pub fn new(dump: Option<Arc<DumpAccumulator>>) -> Self {
        Self {
            dump,
            ..Self::default()
        }
    }

    fn failed(&self, message: &str) {
        if let Some(dump) = &self.dump {
            dump.failed(message);
        }
    }

    fn encode(&self, event: Json) -> Result<SseWritable> {
        let frame = Frame::Event(event);
        if let Some(dump) = &self.dump {
            dump.frame(&frame);
        }
        Ok(SseWritable::Event(to_sse(&frame)?))
    }

    fn sequence(&mut self) -> u64 {
        self.next_sequence += 1;
        self.next_sequence - 1
    }

    /// `buildFailedTrailer`: the response fails for good.
    /// <https://github.com/openresponses/openresponses/blob/92c12d96d7b61d6d15e2214daa5e9c6000ab6e1c/src/specifications/2026-04-24.mdx#L419-L444>
    fn trailer(&mut self, failure: JsonObject, out: &mut Vec<SseWritable>) -> Result<()> {
        if let Some(announced) = self.announced.take() {
            let announced = announced.as_object().cloned().unwrap_or_default();
            let output: Vec<Json> = self.accumulator.output_items().cloned().collect();
            let event = json!({
                "type": "response.failed",
                "sequence_number": self.sequence(),
                "response": json!({
                    ..&announced,
                    "status": "failed",
                    "output": output,
                    "incomplete_details": Json::Null,
                    "error": failure,
                }),
            });
            out.push(self.encode(event)?);
        }
        out.push(done());
        Ok(())
    }

    fn broke_off(&mut self, error: &Error, out: &mut Vec<SseWritable>) -> Result<()> {
        if let Some(failure) = self.upstream_failure.take() {
            return self.trailer(failure, out);
        }
        let body = openai_internal_error(error);
        let details = body
            .get("error")
            .and_then(|error| error.get("provider_specific_fields"));
        let debug = DebugError::new(error);
        let failure = json_object! {
            "code": "internal_error",
            "message": debug.message,
            "provider_specific_fields"?: details.cloned(),
        };
        // SDKs throw the nested error; the event has members of its own too.
        // https://github.com/openai/openai-node/blob/d77cf24d9f3885739c6cba76bc009abf0ab97428/src/core/streaming.ts#L69-L71
        let event = json!({
            "type": "error",
            "sequence_number": self.sequence(),
            "code": "internal_error",
            "message"?: failure.get("message").cloned(),
            "param": Json::Null,
            "error": failure.clone(),
        });
        out.push(self.encode(event)?);
        self.trailer(failure, out)
    }
}

impl SseEncoder for Encoder {
    fn event(&mut self, mut event: Json, out: &mut Vec<SseWritable>) -> Result<()> {
        if self.has_ended {
            return Ok(());
        }
        if event.get("sequence_number").is_none()
            && let Some(event) = event.as_object_mut()
        {
            event.set("sequence_number", self.next_sequence);
        }
        let sequence = event.get("sequence_number").and_then(Json::as_index).unwrap_or(0);
        self.next_sequence = self.next_sequence.max(sequence + 1);
        if let Some(response) = event.get("response") {
            self.announced = Some(response.clone());
        }
        self.accumulator.accept(&event);
        if is_error_event(&event) {
            let failure = failure_of(&event);
            self.failed(failure.get("message").and_then(Json::as_str).unwrap_or_default());
            self.upstream_failure = Some(failure);
        }
        let is_last = is_terminal_event(&event);
        if is_last && kind(&event) == "response.failed" {
            let error = event.get("response").and_then(|response| response.get("error"));
            match error.and_then(|error| error.get("message")) {
                None | Some(Json::Null) => self.failed(RESPONSE_FAILED),
                Some(message) => match message.as_str() {
                    Some(message) => self.failed(message),
                    None => self.failed(&message.stringify()?),
                },
            }
        }
        out.push(self.encode(event)?);
        if is_last {
            self.has_ended = true;
            out.push(done());
        }
        Ok(())
    }

    fn end(&mut self, out: &mut Vec<SseWritable>) -> Result<()> {
        match self.upstream_failure.take() {
            Some(failure) if !self.has_ended => self.trailer(failure, out),
            _ => Ok(()),
        }
    }

    fn error(&mut self, error: &Error, out: &mut Vec<SseWritable>) {
        if let Err(error) = self.broke_off(error, out) {
            tracing::error!("encoding the failure of a response failed: {error:#}");
        }
    }
}

const RESPONSE_FAILED: &str = "OpenAI Responses response.failed";

/// `createOpenAIResponsesCollector`.
#[derive(Default)]
pub struct Body {
    accumulator: ResponsesAccumulator,
    /// `/responses/compact` is recorded as the body it answers with.
    pub is_unary: bool,
}

pub fn stream_failure(error: &Error) -> OperationError {
    protocol_error(502, openai_internal_error(error))
}

/// `event` without some of its members.
fn without(event: &Json, names: &[&str]) -> Json {
    let members = event.as_object().into_iter().flatten();
    let members = members.filter(|(name, _)| !names.contains(&name.as_str()));
    let kept: JsonObject = members.map(|(name, value)| (name.clone(), value.clone())).collect();
    kept.into()
}

impl Collector for Body {
    fn push(&mut self, event: &Json) -> Result<()> {
        self.accumulator.accept(event);
        Ok(())
    }

    fn records_frames(&self) -> bool {
        !self.is_unary
    }

    fn finish(self, services: &Services, _: &ResponseHead) -> Result<Json, OperationError> {
        let dump = services.dump.as_deref();
        match self.accumulator.outcome() {
            Outcome::Response { response, .. } => {
                if let Some(dump) = dump
                    && text(response, "status") == Some("failed")
                {
                    dump.failed(RESPONSE_FAILED);
                }
                Ok(response.clone())
            }
            Outcome::Error(event) => {
                let nested = event.get("error").filter(|error| error.as_object().is_some());
                if let Some(dump) = dump {
                    let message = text(event, "message").or_else(|| nested.and_then(|error| text(error, "message")));
                    dump.failed(message.unwrap_or_default());
                }
                let status = match nested {
                    Some(error) => openai_error_status(error),
                    None => openai_error_status(&without(event, &["type", "sequence_number"])),
                };
                Err(protocol_error(status, without(event, &["sequence_number"])))
            }
            missing => {
                let error = Error::new(match missing {
                    Outcome::MissingResponse => ResponsesStreamError::MissingResponse,
                    _ => ResponsesStreamError::MissingTerminal,
                });
                if let Some(dump) = dump {
                    dump.failed_with(&error);
                }
                Err(stream_failure(&error))
            }
        }
    }
}
