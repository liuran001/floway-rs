//! Port of `shared`.

pub(crate) mod api_error;
pub(crate) mod coordinates;
pub(crate) mod custom_tool;
pub(crate) mod data_url;
pub(crate) mod document;
pub(crate) mod schema_envelope;

use std::sync::Arc;

use floway_json::string::{code_units, lone_surrogate};
use floway_json::{Json, JsonObject, Text, encode_hex, parse};
use floway_protocols::common::TokenCountError;

use crate::error::TranslateError;

/// `text.slice(0, length)`.
pub(crate) fn utf16_prefix(text: &str, length: usize) -> String {
    if text.len() <= length {
        return text.to_owned();
    }
    utf16_slice(text, 0, length)
}

/// `text.slice(start, end)`.
pub(crate) fn utf16_slice(text: &str, start: usize, end: usize) -> String {
    char::decode_utf16(code_units(text).take(end).skip(start))
        .map(|unit| unit.unwrap_or_else(|error| lone_surrogate(error.unpaired_surrogate())))
        .collect()
}

/// A text that is not spilled.
pub(crate) fn inline(value: Option<&Json>) -> Option<&Arc<str>> {
    match value {
        Some(Json::Text(Text::Inline(text))) => Some(text),
        _ => None,
    }
}

/// The `type` an object states, or `undefined`, as error messages spell it.
pub(crate) fn kind(value: &Json) -> &str {
    value.get("type").and_then(Json::as_str).unwrap_or("undefined")
}

/// The list in a field, or none.
pub(crate) fn array<'j>(value: &'j Json, key: &str) -> &'j [Json] {
    value.get(key).and_then(Json::as_array).unwrap_or_default()
}

pub(crate) fn string(object: &Json, key: &str) -> Option<String> {
    object.get(key).and_then(Json::as_str).map(str::to_owned)
}

/// `crypto.randomUUID`'s bytes, of random ones.
pub(crate) fn uuid(mut bytes: [u8; 16]) -> [u8; 16] {
    bytes[6] = bytes[6] & 0x0f | 0x40;
    bytes[8] = bytes[8] & 0x3f | 0x80;
    bytes
}

/// `crypto.randomUUID`, of random bytes.
pub(crate) fn uuid_text(bytes: [u8; 16]) -> String {
    let digits = encode_hex(&uuid(bytes));
    let groups = [0..8, 8..12, 12..16, 16..20, 20..32];
    groups.map(|group| &digits[group]).join("-")
}

/// `value` unless it is null.
pub(crate) fn present(value: Option<&Json>) -> Option<&Json> {
    value.filter(|value| !value.is_null())
}

pub(crate) fn text(value: &str) -> Json {
    Json::text(value)
}

/// `requireTokenCount`.
pub(crate) fn token_count(name: &str, value: &Json) -> Result<u64, TokenCountError> {
    value.as_index().ok_or_else(|| {
        let spelled = match value {
            Json::Number(number) => number.to_string(),
            Json::Text(Text::Inline(text)) => text.to_string(),
            value => value.stringify().unwrap_or_default(),
        };
        TokenCountError::new(format!("{name} must be a non-negative safe integer: {spelled}"))
    })
}

/// `parseJSONObject`.
pub(crate) fn parse_object(text: &str) -> Result<Json, TranslateError> {
    let value = parse(text)?;
    match value {
        Json::Object(_) => Ok(value),
        _ => Err(TranslateError::stream("Tool arguments require a JSON object")),
    }
}

/// `requireJSONObject`.
pub(crate) fn require_object(value: &Json) -> Result<&Json, TranslateError> {
    match value {
        Json::Object(_) => Ok(value),
        _ => Err(TranslateError::stream("Expected a JSON object")),
    }
}

/// `isCompleteJSONObject`.
pub(crate) fn is_complete_object(text: &str) -> bool {
    parse(text).is_ok_and(|value| value.as_object().is_some())
}

/// `isContextExceededError`: whether an error says that the request is too long
/// for its model.
///
/// OpenAI and Codex, Copilot, and Google in turn:
/// <https://github.com/openai/codex/blob/6e5f665feb9b71e1500a5721036fbdb8e871f4b0/codex-rs/codex-api/src/sse/responses.rs#L1138-L1152>
/// <https://github.com/microsoft/debug-gym/blob/a50a8f81fe8035e11947d4d179333d64e305b491/debug_gym/llms/openai.py#L36-L42>
/// <https://github.com/farion1231/cc-switch/blob/1963028ee162ac467e1b1a641e6be876e9a191ad/src-tauri/src/proxy/providers/transform_codex_chat.rs#L2899-L2907>
pub(crate) fn is_context_exceeded(error: &JsonObject) -> bool {
    let field = |key: &str| error.get(key).and_then(Json::as_str);
    matches!(
        field("code"),
        Some("context_length_exceeded" | "model_max_prompt_tokens_exceeded")
    ) || field("message").is_some_and(|message| {
        message.contains("exceeds the context window of this model")
            || message.contains("maximum context length is")
            || message.contains("Request body is too large for model context window")
            || (message.contains("input token count")
                && message.contains("exceeds the maximum number of tokens allowed"))
    })
}

/// `reasoningEffortForBudget`: the effort whose budget by default is at most
/// this many tokens.
/// <https://github.com/BerriAI/litellm/blob/88e03e548716a45284597edf2b7f47a7e6a66d5f/litellm/constants.py#L184>
pub(crate) fn reasoning_effort_for_budget(budget: f64) -> &'static str {
    match budget {
        budget if budget <= 0.0 => "none",
        budget if budget <= 2048.0 => "low",
        budget if budget <= 8192.0 => "medium",
        _ => "high",
    }
}
