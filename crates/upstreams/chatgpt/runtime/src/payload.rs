//! Port of `pipelines/chat/openai-responses/lib/payload.ts` in
//! `upstreams/chatgpt/runtime/src`.

use floway_json::{Json, JsonObject, ObjectExt as _};
use floway_protocols::openai_responses::{to_compact_payload, websocket_body};

use crate::constants::RESPONSES_LITE_METADATA_KEY;
use crate::request::ResponsesContext;

/// Fields of Responses that ChatGPT refuses. Translated requests have some of
/// them too.
const REFUSED: [&str; 10] = [
    "max_output_tokens",
    "temperature",
    "top_p",
    "frequency_penalty",
    "presence_penalty",
    "user",
    "metadata",
    "prompt_cache_retention",
    "safety_identifier",
    "stream_options",
];

/// Fields that ChatGPT takes for a compaction beside those of the public
/// endpoint.
/// <https://github.com/openai/codex/blob/3d2ee51ca2d5db578f328aa75e20aa22c0197c9a/codex-rs/core/src/client.rs#L651-L678>
const COMPACT_EXTENSIONS: [&str; 4] = ["tools", "parallel_tool_calls", "reasoning", "text"];

/// `stripChatGPTUnsupportedFields` and `injectChatGPTDefaultInstructions`.
/// Requests that are not of Responses Lite need instructions.
/// <https://github.com/im4codes/imcodes/blob/5f769d933dfd679e3a4d670183b0384a1baf62cd/src/agent/providers/codex-sdk.ts#L560-L579>
/// <https://github.com/openai/codex/blob/0462dcc062b822bb8fff16cc31ce6eeab69823b9/codex-rs/core/src/client.rs#L902-L938>
pub fn shape(payload: &JsonObject, is_lite: bool) -> JsonObject {
    let mut payload = payload.clone();
    payload.retain(|key, _| !REFUSED.contains(&key.as_str()));
    let instructions = payload.get("instructions").and_then(Json::as_text);
    if !is_lite && instructions.is_none_or(|text| text.is_empty()) {
        payload.set("instructions", "You're a helpful assistant.");
    }
    payload
}

fn with_cache_key(mut body: JsonObject, context: &ResponsesContext) -> Json {
    if !body.contains_key("prompt_cache_key") {
        body.set("prompt_cache_key", context.identity.thread_id.as_str());
    }
    body.into()
}

/// `buildChatGPTOpenAIResponsesBody`.
pub fn http_body(payload: &JsonObject, model: &str, context: &ResponsesContext) -> Json {
    let mut body = payload.clone();
    body.set("model", model);
    body.set("store", false);
    body.set("stream", true);
    body.set("client_metadata", context.client_metadata());
    with_cache_key(body, context)
}

/// `buildChatGPTOpenAIResponsesWebSocketBody`. The headers of a connection are
/// not those of every turn, so each says itself whether it is one of Responses
/// Lite.
/// <https://github.com/openai/codex/blob/bdf9511ddee7a8c9eeaa70f4510b1773ad9f33bd/codex-rs/core/src/client.rs#L1286-L1291>
pub fn web_socket_message(payload: &JsonObject, model: &str, context: &ResponsesContext) -> Json {
    let mut metadata = context.client_metadata();
    if context.is_lite {
        metadata.set(RESPONSES_LITE_METADATA_KEY, "true");
    }
    let mut body = websocket_body(payload, model);
    body.set("store", false);
    body.set("client_metadata", metadata);
    with_cache_key(body, context)
}

/// `buildChatGPTOpenAIResponsesCompactBody`.
pub fn compact_body(payload: &JsonObject, model: &str) -> Json {
    let mut body = to_compact_payload(payload);
    body.set("model", model);
    for key in COMPACT_EXTENSIONS {
        if let Some(value) = payload.get(key) {
            body.set(key, value.clone());
        }
    }
    body.into()
}
