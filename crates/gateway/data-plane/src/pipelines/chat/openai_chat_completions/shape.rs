//! What a request becomes for one upstream. Port of
//! `openai-chat-completions/lib/shape.ts` and of the `shape-request` stage.
//!
//! Only what the model's options and an alias's rules say belongs here. What a
//! client asked for is settled before, and the quirks of an upstream's wire
//! belong to its package. The other chat protocols draw the same line.

use floway_gateway_catalog::GatewayModelCandidate;
use floway_json::{Json, JsonObject, ObjectExt, Text, json, json_object};
use floway_upstream_shared::options::{InlineSystem, InstructionRole, UpstreamOptionValues, VendorDialect};

use crate::pipelines::chat::alias_rules::apply_to_openai_chat_completions;

fn messages(payload: &mut JsonObject) -> &mut [Json] {
    let messages = payload.get_mut("messages").and_then(Json::as_array_mut);
    messages.map(Vec::as_mut_slice).unwrap_or_default()
}

fn role(message: &Json) -> Option<&str> {
    message.get("role").and_then(Json::as_str)
}

/// `shapeOpenAIChatCompletionsRequest`.
pub fn shape_request(payload: &mut JsonObject, candidate: &GatewayModelCandidate) {
    let options = &candidate.model.options;
    // Usage is always asked for: Floway bills by it and puts it into bodies.
    // The encoder drops the chunk for clients that did not ask for it.
    // https://platform.openai.com/docs/api-reference/chat/create
    let stated = payload.get("stream_options").and_then(Json::as_object).cloned();
    let stream_options = json_object!(..&stated.unwrap_or_default(), "include_usage": true);
    payload.set("stream_options", stream_options);

    let has_no_tools = payload
        .get("tools")
        .and_then(Json::as_array)
        .is_some_and(<[Json]>::is_empty);
    if options.empty_tools_tool_choice_none && has_no_tools {
        payload.set("tool_choice", "none");
    }
    if options.strip_prompt_cache_key {
        payload.shift_remove("prompt_cache_key");
    }
    fit_roles(payload, options);
    if let Some(rules) = &candidate.rules {
        apply_to_openai_chat_completions(payload, rules);
    }
    match options.vendor_dialect {
        VendorDialect::Deepseek => to_deepseek(payload),
        VendorDialect::Qwen => to_qwen(payload),
        VendorDialect::Mistral => to_mistral(payload),
        VendorDialect::Standard => {}
    }
}

/// The `user` role of [`fit_roles`]. An empty system message stands first
/// where the upstream could put in its own.
fn instructions_to_user(payload: &mut JsonObject) {
    let starts_with_user = messages(payload)
        .first()
        .is_some_and(|message| role(message) == Some("user"));
    for message in messages(payload) {
        if matches!(role(message), Some("system" | "developer"))
            && let Some(message) = message.as_object_mut()
        {
            message.set("role", "user");
        }
    }
    if !starts_with_user && let Some(messages) = payload.get_mut("messages").and_then(Json::as_array_mut) {
        messages.insert(0, json!({ "role": "system", "content": "" }));
    }
}

/// `applyOpenAIChatRoleCompatibility`.
fn fit_roles(payload: &mut JsonObject, options: &UpstreamOptionValues) {
    let rewrites_later_system = options.inline_system == InlineSystem::RewriteAll;
    if options.instruction_role == InstructionRole::Preserve && !rewrites_later_system {
        return;
    }
    if options.instruction_role == InstructionRole::User {
        return instructions_to_user(payload);
    }
    let mut is_leading = true;
    for message in messages(payload) {
        let stated = role(message);
        let mut fitted = match (options.instruction_role, stated) {
            (InstructionRole::Developer, Some("system")) => Some("developer"),
            (InstructionRole::System, Some("developer")) => Some("system"),
            (_, stated) => stated,
        };
        is_leading &= fitted == Some("system");
        if rewrites_later_system && !is_leading && fitted == Some("system") {
            fitted = Some("user");
        }
        if fitted != stated {
            let fitted = fitted.map(str::to_owned);
            if let (Some(message), Some(fitted)) = (message.as_object_mut(), fitted) {
                message.set("role", fitted);
            }
        }
    }
}

/// `normalizeVendorDeepSeekOutbound`.
///
/// - <https://api-docs.deepseek.com/zh-cn/guides/thinking_mode>
/// - <https://api-docs.deepseek.com/quick_start/agent_integrations/oh_my_pi>
fn to_deepseek(payload: &mut JsonObject) {
    if payload.get("reasoning_effort").and_then(Json::as_str) == Some("none") {
        payload.shift_remove("reasoning_effort");
        payload.set("thinking", json!({ "type": "disabled" }));
    }
    let format = payload.get("response_format").and_then(|format| format.get("type"));
    if format.and_then(Json::as_str) == Some("json_schema") {
        payload.set("response_format", json!({ "type": "json_object" }));
    }
    for message in messages(payload) {
        if role(message) != Some("assistant") {
            continue;
        }
        let Some(message) = message.as_object_mut() else {
            continue;
        };
        let text = message.shift_remove("reasoning_text");
        message.shift_remove("reasoning_opaque");
        let items = message.shift_remove("reasoning_items");
        let text = text.as_ref().and_then(Json::as_text).cloned();
        if let Some(text) = text.or_else(|| summary_text(items.as_ref()?)) {
            message.set("reasoning_content", text);
        }
    }
}

/// `synthesizeReasoningFromItems`.
fn summary_text(items: &Json) -> Option<Text> {
    let summaries = items
        .as_array()?
        .iter()
        .filter_map(|item| item.get("summary")?.as_array());
    let texts = summaries.flatten().filter_map(|summary| summary.get("text")?.as_text());
    let texts: Vec<&Text> = texts.collect();
    (!texts.is_empty()).then(|| Text::concat(texts))
}

/// `rewriteDeepSeekInboundDeltas`.
pub fn from_deepseek(event: &mut Json) {
    let states = |choice: &Json| {
        let content = choice.get("delta").and_then(|delta| delta.get("reasoning_content"));
        content.is_some_and(|content| content.as_str().is_some())
    };
    let choices = event.get("choices").and_then(Json::as_array);
    if !choices.is_some_and(|choices| choices.iter().any(states)) {
        return;
    }
    let choices = event
        .as_object_mut()
        .and_then(|event| event.get_mut("choices")?.as_array_mut());
    for choice in choices.into_iter().flatten() {
        if !states(choice) {
            continue;
        }
        let delta = choice
            .as_object_mut()
            .and_then(|choice| choice.get_mut("delta")?.as_object_mut());
        if let Some(delta) = delta
            && let Some(content) = delta.shift_remove("reasoning_content")
            && !delta.contains_key("reasoning_text")
        {
            delta.set("reasoning_text", content);
        }
    }
}

/// `normalizeVendorQwenOutbound`.
/// <https://www.alibabacloud.com/help/en/model-studio/deep-thinking>
fn to_qwen(payload: &mut JsonObject) {
    if payload.get("reasoning_effort").and_then(Json::as_str) == Some("none") {
        payload.shift_remove("reasoning_effort");
        payload.set("enable_thinking", false);
    }
}

// Mistral refuses fields it does not know (pydantic `extra=forbid`).
// https://docs.mistral.ai/api/#tag/chat/operation/chat_completion_v1_chat_completions_post
// https://github.com/mistralai/client-python/blob/d3da3bd3c63d0502449e1e765bc2d3c16d0d2f1d/src/mistralai/client/models/chatcompletionrequest.py
const MISTRAL_REQUEST_FIELDS: [&str; 29] = [
    "model",
    "messages",
    "temperature",
    "top_p",
    "max_tokens",
    "stream",
    "stop",
    "random_seed",
    "response_format",
    "tools",
    "tool_choice",
    "presence_penalty",
    "frequency_penalty",
    "min_tokens",
    "repetition_penalty",
    "top_k",
    "logprobs",
    "top_logprobs",
    "prompt_logprobs",
    "top_prompt_logprobs",
    "n",
    "prediction",
    "parallel_tool_calls",
    "reasoning_effort",
    "prompt_mode",
    "guardrails",
    "prompt_cache_key",
    "service_tier",
    "safe_prompt",
];

fn mistral_message_fields(role: &str) -> Option<&'static [&'static str]> {
    Some(match role {
        "system" | "user" => &["role", "content"],
        "assistant" => &["role", "content", "tool_calls", "prefix"],
        "tool" => &["role", "content", "tool_call_id", "name"],
        _ => return None,
    })
}

/// `pickAllowed`.
fn keep(value: &mut Json, fields: &[&str]) {
    if let Some(value) = value.as_object_mut() {
        value.retain(|name, _| fields.contains(&name.as_str()));
    }
}

/// Keeps `fields` of each item and `function_fields` of its function.
fn narrow_functions(items: Option<&mut Json>, fields: &[&str], function_fields: &[&str]) {
    for item in items.and_then(Json::as_array_mut).into_iter().flatten() {
        keep(item, fields);
        let function = item.as_object_mut().and_then(|item| item.get_mut("function"));
        if let Some(function) = function {
            keep(function, function_fields);
        }
    }
}

/// `normalizeVendorMistralOutbound`.
fn to_mistral(payload: &mut JsonObject) {
    let limit = payload.shift_remove("max_completion_tokens");
    let stream_options = payload.shift_remove("stream_options");
    payload.retain(|name, _| MISTRAL_REQUEST_FIELDS.contains(&name.as_str()));
    if let Some(limit) = limit
        && !payload.contains_key("max_tokens")
    {
        payload.set("max_tokens", limit);
    }
    for message in messages(payload) {
        let role = role(message).map(str::to_owned);
        let Some(fields) = role.as_deref().and_then(mistral_message_fields) else {
            continue;
        };
        keep(message, fields);
        if role.as_deref() == Some("assistant") {
            let calls = message
                .as_object_mut()
                .and_then(|message| message.get_mut("tool_calls"));
            narrow_functions(calls, &["id", "type", "function", "index"], &["name", "arguments"]);
        }
    }
    let function_fields = ["name", "description", "parameters", "strict"];
    narrow_functions(payload.get_mut("tools"), &["type", "function"], &function_fields);
    if let Some(mut options) = stream_options {
        keep(&mut options, &["include_usage"]);
        if options.as_object().is_some_and(|options| !options.is_empty()) {
            payload.set("stream_options", options);
        }
    }
}
