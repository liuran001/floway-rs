//! Port of `anthropic-messages`.

mod reassemble;
mod usage;

use floway_json::{Json, SpilledTextError, encode_hex, json, string};

use crate::common::{
    BufferedHttpBody, Decoded, Frame, ProtocolStreamError, SseFrame, SseReadable, StreamDecoder, TargetFrame,
    TargetFrames,
};
pub use reassemble::{MessagesAccumulator, MessagesStreamError, collect_to_result};
pub use usage::{
    CacheCreationTokens, create_usage, merge_usage_snapshot, split_cache_creation_tokens, to_usage_delta,
    to_usage_delta_ex, usage_snapshot,
};

/// `ANTHROPIC_MESSAGES_FALLBACK_MAX_TOKENS`. Anthropic Messages requires
/// `max_tokens`, which translated protocols and clients like Claude Code may
/// leave out. The gateway then takes the model's advertised output cap, and
/// this when the model has none.
///
/// It is a policy of the gateway: there is no common default. New API uses
/// 8192, One API and LiteLLM 4096, which can cut modern Claude models short.
/// <https://github.com/BerriAI/litellm/blob/e9e86ed956ba53d5192e10b75634fe0246e836a7/litellm/llms/anthropic/chat/transformation.py>
/// <https://github.com/QuantumNous/new-api/blob/65b16547329625f619cf797ae1eb9b748525056c/setting/model_setting/claude.go>
/// <https://github.com/songquanpeng/one-api/blob/8df4a2670b98266bd287c698243fff327d9748cf/relay/adaptor/anthropic/main.go>
pub const FALLBACK_MAX_TOKENS: u32 = 32768;

/// <https://github.com/anthropics/anthropic-sdk-typescript/blob/d49bdab458000bcdffe77bd84b03293f31824fb3/src/resources/messages/messages.ts>
pub const WEB_SEARCH_ERROR_CODES: [&str; 6] = [
    "too_many_requests",
    "invalid_tool_input",
    "max_uses_exceeded",
    "query_too_long",
    "request_too_large",
    "unavailable",
];

/// The message of an exceeded context window. Claude Code compacts the
/// conversation when an error's message contains `prompt is too long`, in any
/// case, and looks at neither the error's type nor the status (shown by its
/// 2.1.207 bundle).
/// <https://docs.claude.com/en/docs/claude-code/common-workflows#prompt-too-long>
pub const PROMPT_TOO_LONG_MESSAGE: &str = "prompt is too long: your prompt is too long. Please reduce the number of messages or use a model with a larger context window.";

/// `buildPromptTooLongBody`, as Anthropic's own endpoint shapes it.
pub fn prompt_too_long_body() -> Json {
    json!({
        "type": "error",
        "error": json!({ "type": "invalid_request_error", "message": PROMPT_TOO_LONG_MESSAGE }),
    })
}

/// The names in an `anthropic-beta` header.
pub fn parse_beta_header(header: &str) -> impl Iterator<Item = &str> {
    header.split(',').map(string::trim).filter(|name| !name.is_empty())
}

/// What an Anthropic id is of. Its 24 digits are as long as Anthropic's token.
/// <https://platform.claude.com/docs/en/api/messages>
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnthropicId {
    Message,
    Request,
}

impl AnthropicId {
    pub fn id(self, random: [u8; 12]) -> String {
        let prefix = match self {
            Self::Message => "msg",
            Self::Request => "req",
        };
        format!("{prefix}_{}", encode_hex(&random))
    }
}

/// Whether the value is an error, which bodies and events shape alike.
pub fn is_error(value: &Json) -> bool {
    let is_text = |key: &str| value.get("error").and_then(|error| error.get(key)?.as_str()).is_some();
    type_of(value) == Some("error") && is_text("type") && is_text("message")
}

pub fn decode_error(body: &BufferedHttpBody) -> Option<&Json> {
    match body {
        BufferedHttpBody::Json(value) if is_error(value) => Some(value),
        _ => None,
    }
}

fn type_of(event: &Json) -> Option<&str> {
    event.get("type").and_then(Json::as_str)
}

fn is_last(event: &Json) -> bool {
    matches!(type_of(event), Some("message_stop" | "error"))
}

/// `decodeAnthropicMessagesStream`. A stream that ends early is for its
/// readers to notice.
#[derive(Debug, Default)]
pub struct MessagesDecoder;

impl StreamDecoder for MessagesDecoder {
    fn frame(&mut self, frame: &SseReadable) -> Result<Decoded, ProtocolStreamError> {
        const FRAMES: TargetFrames = TargetFrames {
            default_event_name: Some("message"),
            ..TargetFrames::new("Anthropic Messages")
        };
        Ok(match FRAMES.read(frame)? {
            TargetFrame::Skip => Decoded::Skip,
            TargetFrame::Done => Decoded::End,
            TargetFrame::Json(event) if is_last(&event) => Decoded::Last(event),
            TargetFrame::Json(event) => Decoded::Event(event),
        })
    }

    fn finish(&mut self) -> Result<(), ProtocolStreamError> {
        Ok(())
    }
}

pub const MISSING_TERMINAL_MESSAGE: &str = "Anthropic Messages stream ended without a message_stop event.";

/// The frame for the client; `None` for the end, which has no frame.
pub fn to_sse(frame: &Frame) -> Result<Option<SseFrame>, SpilledTextError> {
    let Frame::Event(event) = frame else { return Ok(None) };
    Ok(Some(SseFrame {
        event: type_of(event).map(str::to_owned),
        data: event.stringify()?,
    }))
}
