//! Port of `openai-chat-completions`. Request, response and chunk shapes
//! follow the official Chat Completions wire contracts.
//! <https://github.com/openai/openai-node/blob/7423ac3e9351c46300cd094479cded5551a72eb4/src/resources/chat/completions/completions.ts>

mod reassemble;

use std::collections::BTreeSet;

use floway_json::{Json, JsonObject, ObjectExt as _, json};

pub use crate::common::openai_error_payload_message;
use crate::common::{
    Decoded, Frame, ProtocolStreamError, SseFrame, SseReadable, StreamDecoder, TargetFrame, TargetFrames,
    is_openai_usage_only_event_shape,
};
pub use reassemble::{ChatCompletionsAccumulator, ChatCompletionsStreamError, collect_to_result};

pub fn is_error_event(event: &Json) -> bool {
    openai_error_payload_message(event).is_some()
}

/// The reason when it ends its choice. OpenAI-compatible relays (e.g.
/// SenseNova) can serialize an unset `finish_reason` as `""` instead of
/// `null`; official SDKs and gateways treat only non-empty strings as terminal.
/// <https://github.com/QoderAI/qoder-community/issues/11>
/// <https://github.com/openai/openai-node/blob/1799f19552d40e49df09d6114ee77a1779bab37c/src/lib/ChatCompletionStream.ts#L1961-L1962>
/// <https://github.com/BerriAI/litellm/blob/018104fa406415f8d0a9b84634aa5a708a998aa3/litellm/litellm_core_utils/streaming_handler.py#L241-L246>
/// <https://github.com/QuantumNous/new-api/blob/080997bf237508908ceac2f95b4721daa5c06b4e/relay/channel/openai/relay-openai.go#L209>
pub fn terminal_finish_reason(choice: &Json) -> Option<&str> {
    choice
        .get("finish_reason")
        .and_then(Json::as_str)
        .filter(|reason| !reason.is_empty())
}

/// `decodeOpenAIChatCompletionsStream`.
#[derive(Debug)]
pub struct ChatCompletionsDecoder {
    expected_choices: u64,
    finished_choices: BTreeSet<u64>,
}

impl ChatCompletionsDecoder {
    pub fn new(expected_choices: u64) -> Self {
        Self {
            expected_choices,
            finished_choices: BTreeSet::new(),
        }
    }
}

impl StreamDecoder for ChatCompletionsDecoder {
    fn frame(&mut self, frame: &SseReadable) -> Result<Decoded, ProtocolStreamError> {
        let event = match TargetFrames::new("OpenAI Chat Completions").read(frame)? {
            TargetFrame::Skip => return Ok(Decoded::Skip),
            TargetFrame::Done => return Ok(Decoded::End),
            TargetFrame::Json(event) => event,
        };
        if is_error_event(&event) {
            return Ok(Decoded::Last(event));
        }
        for choice in event.get("choices").and_then(Json::as_array).unwrap_or_default() {
            if let Some(index) = choice.get("index").and_then(Json::as_index)
                && index < self.expected_choices
                && terminal_finish_reason(choice).is_some()
            {
                self.finished_choices.insert(index);
            }
        }
        Ok(Decoded::Event(event))
    }

    fn finish(&mut self) -> Result<(), ProtocolStreamError> {
        if self.finished_choices.len() as u64 == self.expected_choices {
            return Ok(());
        }
        Err(ProtocolStreamError::Incomplete(
            "OpenAI Chat Completions stream ended before all choices finished.",
        ))
    }
}

/// The frame for the client; `None` for a usage chunk it did not ask for.
pub fn to_sse(frame: &Frame, include_usage_chunk: bool) -> Result<Option<SseFrame>, floway_json::SpilledTextError> {
    let event = match frame {
        Frame::Done => return Ok(Some(SseFrame::new("[DONE]"))),
        Frame::Event(event) => event,
    };
    if !include_usage_chunk && is_openai_usage_only_event_shape(event) {
        return Ok(None);
    }
    Ok(Some(SseFrame::new(event.stringify()?)))
}

/// An assistant message of a response as a later request states it.
///
/// The SDK serializes supplied message fields directly, while prior audio is
/// an ID reference: the response object also carries its bytes, expiry and
/// transcript.
/// <https://github.com/openai/openai-node/blob/f57c9651c8d22ae82cacca27317cfa7126491011/src/resources/chat/completions/completions.ts#L195-L210>
/// <https://github.com/openai/openai-node/blob/f57c9651c8d22ae82cacca27317cfa7126491011/src/client.ts#L637-L637>
/// <https://github.com/openai/openai-node/blob/f57c9651c8d22ae82cacca27317cfa7126491011/src/internal/request-options.ts#L115-L144>
/// <https://github.com/openai/openai-node/blob/f57c9651c8d22ae82cacca27317cfa7126491011/src/resources/chat/completions/completions.ts#L884-L935>
/// <https://github.com/openai/openai-node/blob/f57c9651c8d22ae82cacca27317cfa7126491011/src/resources/chat/completions/completions.ts#L962-L984>
pub fn to_input_assistant_message(output: &JsonObject) -> JsonObject {
    let mut message = output.clone();
    if let Some(audio) = message.shift_remove("audio") {
        message.set(
            "audio",
            if audio.is_null() {
                Json::Null
            } else {
                json!({ "id"?: audio.get("id") })
            },
        );
    }
    message
}
