//! Port of `openai-responses`.

pub mod canonical_history;
pub mod content_hash;
mod events;
pub mod hash_framing;
mod request;
mod stream;

use floway_json::{Json, encode_hex};

use crate::common::{BufferedHttpBody, is_openai_error_body};
pub use events::{
    CallLifecycle, ExpandError, compaction_to_events, image_generation_call_lifecycle, opaque_result_to_events,
    result_to_events, web_search_call_lifecycle,
};
pub use request::{
    InvalidPayload, ToolPath, WEB_SEARCH_HOSTED_TYPE_NAMES, canonicalize_payload, change_tools,
    fill_empty_namespace_descriptions, is_assistant_input_item, is_codex_audio_reference, is_compaction_item,
    is_output_boundary_item, to_compact_payload, to_input_item, tool_entries, websocket_body,
};
pub use stream::{
    EventNormalizer, MISSING_TERMINAL_MESSAGE, Outcome, ResponsesAccumulator, ResponsesDecoder, ResponsesStreamError,
    collect_to_result, is_error_event, is_stream_event, is_terminal_event, to_sse,
};

/// Whether the body is an OpenAI error, in its usual envelope or flat.
pub fn is_error_body(value: &Json) -> bool {
    let is_text = |key: &str| value.get(key).is_some_and(|value| value.as_str().is_some());
    is_openai_error_body(value) || value.get("type").and_then(Json::as_str) == Some("error") && is_text("message")
}

pub fn decode_error(body: &BufferedHttpBody) -> Option<&Json> {
    match body {
        BufferedHttpBody::Json(value) if is_error_body(value) => Some(value),
        _ => None,
    }
}

/// The items Floway itself creates, whose ids have the prefixes of OpenAI's.
/// <https://github.com/openai/openai-openapi/blob/db3e53198a66732cfe161339ea63bf36fc0137ad/openapi.yaml#L57042-L59599>
/// <https://github.com/openai/openai-openapi/blob/db3e53198a66732cfe161339ea63bf36fc0137ad/openapi.yaml#L68023-L68281>
/// <https://github.com/openai/codex/blob/8c41ed33ce3e39460e7b13b14c35e0c39bb5980d/codex-rs/protocol/src/models.rs#L1076-L1094>
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeneratedItem {
    Message,
    Reasoning,
    WebSearchCall,
    FunctionCall,
    CustomToolCall,
    Compaction,
    ImageGenerationCall,
}

impl GeneratedItem {
    pub fn id(self, random: [u8; 16]) -> String {
        let prefix = match self {
            Self::Message => "msg",
            Self::Reasoning => "rs",
            Self::WebSearchCall => "ws",
            Self::FunctionCall => "fc",
            Self::CustomToolCall => "ctc",
            Self::Compaction => "cmp",
            Self::ImageGenerationCall => "ig",
        };
        format!("{prefix}_{}", encode_hex(&random))
    }
}
