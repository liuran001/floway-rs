//! Port of `common/openai-stream.ts`: what the OpenAI-compatible streams of
//! `/v1/chat/completions` and `/v1/completions` have in common.

use floway_json::Json;

/// The message of an SSE error event, or `None` for any other event.
///
/// OpenAI-compatible servers (e.g. mlx-vlm, vLLM relays) can emit mid-stream
/// errors with a bare string `error` field instead of an error object.
/// <https://github.com/Neywa-Labs/mlx-vlm/blob/3c1d8394e5f7726d52d9024cd917e8909f8530aa/mlx_vlm/server/openai.py#L2750-L2759>
/// <https://github.com/openai/openai-node/blob/1799f19552d40e49df09d6114ee77a1779bab37c/src/core/streaming.ts#L162-L164>
/// <https://github.com/BerriAI/litellm/blob/018104fa406415f8d0a9b84634aa5a708a998aa3/litellm/llms/openai/chat/gpt_transformation.py#L1123-L1127>
pub fn openai_error_payload_message(event: &Json) -> Option<String> {
    let error = event.get("error")?;
    if let Some(message) = error.as_str() {
        return (!message.is_empty()).then(|| message.to_owned());
    }
    error.as_object()?;
    let message = match error.get("message").and_then(Json::as_str) {
        Some(message) => message.to_owned(),
        None => error.stringify().ok()?,
    };
    Some(match error.get("type").and_then(Json::as_str) {
        Some(kind) if !kind.is_empty() => format!("{kind}: {message}"),
        _ => message,
    })
}

/// Whether a chunk only reports usage: it carries usage and no choice in it
/// has any content.
///
/// The gateway forces `include_usage` upstream for billing and strips this
/// chunk when the client did not ask for it. OpenAI and vLLM emit
/// `choices: []`. Forks (e.g. Zhipu/GLM's) emit `choices: [{ index: 0 }]`, a
/// placeholder. Some upstreams (Ollama) repeat a zeroed usage on every content
/// chunk, leaving the real numbers for a final `choices: []` chunk. LiteLLM,
/// One API and New API use the same test.
pub fn is_openai_usage_only_event_shape(event: &Json) -> bool {
    let present = |value: Option<&Json>| value.is_some_and(|value| !value.is_null());
    let Some(choices) = event.get("choices").and_then(Json::as_array) else {
        return false;
    };
    present(event.get("usage")) && choices.iter().all(is_placeholder_choice)
}

fn is_placeholder_choice(choice: &Json) -> bool {
    if !matches!(choice, Json::Object(_) | Json::Array(_)) {
        return false;
    }
    if choice
        .get("text")
        .and_then(Json::as_str)
        .is_some_and(|text| !text.is_empty())
    {
        return false;
    }
    // Relays that serialize an unset `finish_reason` as `""` instead of `null`
    // still send placeholders. https://github.com/QoderAI/qoder-community/issues/11
    let unfinished = match choice.get("finish_reason") {
        None | Some(Json::Null) => true,
        Some(reason) => reason.as_str() == Some(""),
    };
    unfinished
        && match choice.get("delta") {
            None | Some(Json::Null) => true,
            Some(Json::Object(delta)) => delta.is_empty(),
            Some(Json::Array(delta)) => delta.is_empty(),
            Some(_) => false,
        }
}
