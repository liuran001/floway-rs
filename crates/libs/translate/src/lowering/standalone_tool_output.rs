//! Port of `lowering/openai-responses/standalone-tool-output.ts`: a function's
//! output that answers no call, as a user's message.

use floway_json::Json;

use super::{as_user_messages, push_text};
use crate::error::TranslateError;
use crate::shared::{array, kind, present};

/// `lowerOpenAIResponsesStandaloneToolOutputContent`. Codex marks such context
/// the same way where it sends it as a user's message itself. `index` is the
/// item's in the input.
///
/// <https://github.com/openai/codex/blob/8011b92bc82d4cc1b6dc3f35c0cd28768c797c97/codex-rs/context-fragments/src/additional_context.rs#L35-L46>
/// <https://github.com/openai/codex/blob/8011b92bc82d4cc1b6dc3f35c0cd28768c797c97/codex-rs/context-fragments/src/additional_context.rs#L59-L148>
/// <https://github.com/openai/codex/issues/42088>
pub(crate) fn content(item: &Json, index: usize) -> Result<Vec<Json>, TranslateError> {
    // OpenAI rejects one without a name too.
    // https://github.com/parthg1901/windlass/blob/758b8e94ac4d464a7bb62d41a13bd639de744ec3/docs/reference/responses-api.md?plain=1#L548-L549
    let name = item.get("name").and_then(Json::as_str).filter(|name| !name.is_empty());
    let name = name.ok_or_else(|| {
        TranslateError::input_at(
            "A function call output without a call_id requires a name.",
            format!("input[{index}].name"),
        )
    })?;
    let mut out = Vec::new();
    push_text(&mut out, format!("<external_{name}>"));
    if let Some(text) = item.get("output").and_then(Json::as_text) {
        push_text(&mut out, text.clone());
    }
    for part in array(item, "output") {
        match part.get("text").and_then(Json::as_text) {
            Some(text) if kind(part) == "input_text" && out.last().is_some_and(|last| kind(last) == "input_text") => {
                push_text(&mut out, text.clone());
            }
            _ => out.push(part.clone()),
        }
    }
    push_text(&mut out, format!("</external_{name}>"));
    Ok(out)
}

/// `lowerOpenAIResponsesStandaloneToolOutputs`: the payload with the outputs
/// that answer no call as the user's messages, or `None` for one without any.
pub fn lower_standalone_tool_outputs(payload: &Json) -> Result<Option<Json>, TranslateError> {
    let is_standalone = |item: &Json| kind(item) == "function_call_output" && present(item.get("call_id")).is_none();
    as_user_messages(payload, is_standalone, content)
}
