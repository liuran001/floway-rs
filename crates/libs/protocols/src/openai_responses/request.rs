//! Requests: port of `canonicalize-payload.ts`, `compact.ts`, `tools.ts`,
//! `websocket.ts`, `assistant-items.ts` and `history.ts`.

use std::fmt;

use floway_json::{Json, JsonObject, ObjectExt as _, json, json_object};

/// Why a client's payload is not a Responses request.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct InvalidPayload {
    pub message: &'static str,
    pub param: Option<String>,
    pub code: Option<&'static str>,
}

impl InvalidPayload {
    fn new(message: &'static str, param: impl Into<Option<String>>) -> Self {
        Self {
            message,
            param: param.into(),
            code: None,
        }
    }
}

fn is_type(value: &Json, kind: &str) -> bool {
    value.get("type").and_then(Json::as_str) == Some(kind)
}

fn has_text(value: &Json, key: &str) -> bool {
    value.get(key).is_some_and(|text| text.as_text().is_some())
}

/// Whether an `input_audio` part has exactly one of the references Codex sends.
pub fn is_codex_audio_reference(part: &Json) -> bool {
    match (part.get("audio_url"), part.get("file_id")) {
        (Some(url), None) => url.as_text().is_some(),
        (None, Some(id)) => id.as_text().is_some(),
        _ => false,
    }
}

fn is_message_part(part: &Json) -> bool {
    let has_content = match part.get("type").and_then(Json::as_str) {
        Some("input_text" | "output_text") => has_text(part, "text"),
        Some("input_image") => has_text(part, "image_url") || has_text(part, "file_id"),
        Some("input_file") => true,
        Some("input_audio") => is_codex_audio_reference(part),
        _ => false,
    };
    has_content
        && match part.get("prompt_cache_breakpoint") {
            None | Some(Json::Null) => true,
            Some(breakpoint) => has_text(breakpoint, "mode"),
        }
}

/// Whether the item is a message that leaves out its type.
fn is_implicit_message(item: &Json) -> bool {
    let Some(message) = item.as_object() else { return false };
    let is_phase = |phase: &Json| phase.is_null() || phase.as_text().is_some();
    !message.contains_key("type")
        && matches!(
            message.get("role").and_then(Json::as_str),
            Some("user" | "assistant" | "system" | "developer")
        )
        && message.get("phase").is_none_or(is_phase)
        && match message.get("content") {
            Some(Json::Text(_)) => true,
            Some(Json::Array(parts)) => parts.iter().all(is_message_part),
            _ => false,
        }
}

/// `canonicalizeOpenAIResponsesPayload`: the model, and the payload without it,
/// whose input is a list of items that all state their type.
pub fn canonicalize_payload(value: &Json) -> Result<(String, JsonObject), InvalidPayload> {
    if !matches!(value, Json::Object(_) | Json::Array(_)) {
        return Err(InvalidPayload::new("OpenAI Responses payload must be an object.", None));
    }
    // https://github.com/mattermost/mattermost-plugin-agents/issues/476
    let model = value.get("model").and_then(Json::as_str);
    let (Some(payload), Some(model)) = (value.as_object(), model.filter(|model| !model.is_empty())) else {
        return Err(InvalidPayload {
            message: "Missing required parameter: 'model'.",
            param: Some("model".to_owned()),
            code: Some("missing_required_parameter"),
        });
    };
    let input = payload.get("input");
    if !matches!(input, Some(Json::Text(_) | Json::Array(_))) {
        return Err(InvalidPayload::new(
            "OpenAI Responses input must be a string or an array.",
            "input".to_owned(),
        ));
    }
    let states_namespace = |selector: &Json| {
        (is_type(selector, "function") || is_type(selector, "custom")) && selector.get("namespace").is_some()
    };
    if let Some(choice) = payload.get("tool_choice") {
        let allowed = choice.get("tools").and_then(Json::as_array).unwrap_or_default();
        if states_namespace(choice) || is_type(choice, "allowed_tools") && allowed.iter().any(states_namespace) {
            return Err(InvalidPayload::new(
                "OpenAI Responses callable tool selectors, including allowed_tools entries, must use a qualified name, not a separate namespace field.",
                "tool_choice".to_owned(),
            ));
        }
    }

    let items = match input {
        Some(Json::Array(input)) => {
            let mut items = Vec::with_capacity(input.len());
            for (index, item) in input.iter().enumerate() {
                if is_implicit_message(item) {
                    items.push(json!({ ..item.as_object().expect("a message"), "type": "message" }));
                } else if item.get("type").is_none() {
                    return Err(InvalidPayload::new(
                        "Untyped OpenAI Responses input items require a valid role and content.",
                        format!("input[{index}]"),
                    ));
                } else if is_type(item, "web_search_call") && item.get("results").is_some() {
                    return Err(InvalidPayload::new(
                        "OpenAI Responses input web_search_call items must not include results.",
                        format!("input[{index}].results"),
                    ));
                } else {
                    items.push(item.clone());
                }
            }
            items
        }
        text => vec![json!({ "type": "message", "role": "user", "content"?: text })],
    };
    let mut canonical = payload.clone();
    canonical.shift_remove("model");
    canonical.set("input", items);
    Ok((model.to_owned(), canonical))
}

/// `toCompactPayloadShape`: the members `/responses/compact` takes. Whatever
/// else a payload carries must not reach that endpoint, `store` included,
/// which is for the gateway alone; the upstream states the model itself.
pub fn to_compact_payload(payload: &JsonObject) -> JsonObject {
    const MEMBERS: [&str; 7] = [
        "input",
        "instructions",
        "previous_response_id",
        "prompt_cache_key",
        "prompt_cache_options",
        "prompt_cache_retention",
        "service_tier",
    ];
    MEMBERS
        .iter()
        .filter_map(|key| Some(((*key).to_owned(), payload.get(*key)?.clone())))
        .collect()
}

/// `buildOpenAIResponsesWebSocketBody`: the `response.create` event of a
/// payload, without what only controls delivery over HTTP.
/// <https://github.com/openresponses/openresponses/blob/92c12d96d7b61d6d15e2214daa5e9c6000ab6e1c/src/specifications/2026-04-24.mdx#L99-L115>
pub fn websocket_body(payload: &JsonObject, model: &str) -> JsonObject {
    let mut body = json_object! { "type": "response.create", ..payload };
    for key in ["stream", "stream_options", "background"] {
        body.shift_remove(key);
    }
    body.set("model", model);
    body
}

/// The four type values of the hosted `web_search` tool: current, dated,
/// preview and dated preview.
/// <https://github.com/openai/openai-node/blob/7423ac3e9351c46300cd094479cded5551a72eb4/src/resources/responses/responses.ts>
pub const WEB_SEARCH_HOSTED_TYPE_NAMES: [&str; 4] = [
    "web_search",
    "web_search_2025_08_26",
    "web_search_preview",
    "web_search_preview_2025_03_11",
];

/// Where a payload declares a tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolPath {
    Payload { tool: usize },
    Input { item: usize, tool: usize },
}

impl fmt::Display for ToolPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Payload { tool } => write!(f, "tools[{tool}]"),
            Self::Input { item, tool } => write!(f, "input[{item}].tools[{tool}]"),
        }
    }
}

fn declares_tools(item: &Json) -> bool {
    is_type(item, "additional_tools") || is_type(item, "tool_search_output")
}

fn list(value: Option<&Json>) -> &[Json] {
    value.and_then(Json::as_array).unwrap_or_default()
}

/// `collectOpenAIResponsesToolEntries`: every tool the payload declares, in its
/// `tools` and among its input.
pub fn tool_entries(payload: &JsonObject) -> impl Iterator<Item = (ToolPath, &Json)> {
    let own = list(payload.get("tools")).iter().enumerate();
    let input = list(payload.get("input")).iter().enumerate();
    own.map(|(tool, value)| (ToolPath::Payload { tool }, value)).chain(
        input
            .filter(|(_, item)| declares_tools(item))
            .flat_map(|(item, value)| {
                let tools = list(value.get("tools")).iter().enumerate();
                tools.map(move |(tool, value)| (ToolPath::Input { item, tool }, value))
            }),
    )
}

/// `mapOpenAIResponsesTools`, in place.
pub fn change_tools(payload: &mut JsonObject, mut change: impl FnMut(&mut Json)) {
    let mut change_all = |tools: Option<&mut Json>| {
        for tool in tools.and_then(Json::as_array_mut).into_iter().flatten() {
            change(tool);
        }
    };
    if list(payload.get("input")).iter().any(declares_tools) {
        let input = payload.get_mut("input").and_then(Json::as_array_mut);
        for item in input.into_iter().flatten().filter(|item| declares_tools(item)) {
            change_all(item.as_object_mut().and_then(|item| item.get_mut("tools")));
        }
    }
    change_all(payload.get_mut("tools"));
}

/// Describes the namespace tools whose description is empty, for upstreams
/// that still enforce the minimum length OpenAI has since removed.
/// <https://github.com/openai/openai-openapi/commit/466c74a42f51c02f1927bc666815251dc53845dc>
pub fn fill_empty_namespace_descriptions(payload: &mut JsonObject) {
    let is_empty = |tool: &Json| {
        is_type(tool, "namespace")
            && tool
                .get("description")
                .and_then(Json::as_str)
                .is_some_and(str::is_empty)
    };
    if !tool_entries(payload).any(|(_, tool)| is_empty(tool)) {
        return;
    }
    change_tools(payload, |tool| {
        if is_empty(tool)
            && let Some(tool) = tool.as_object_mut()
        {
            let name = crate::common::interpolate(tool.get("name"));
            tool.set("description", format!("Tools in the {name} namespace."));
        }
    });
}

pub fn is_compaction_item(item: &Json) -> bool {
    matches!(
        item.get("type").and_then(Json::as_str),
        Some("compaction" | "compaction_summary" | "context_compaction")
    )
}

/// Whether an input item is one an assistant produced.
/// <https://platform.openai.com/docs/api-reference/responses/create>
pub fn is_assistant_input_item(item: &Json) -> bool {
    match item.get("type").and_then(Json::as_str) {
        Some("message") => item.get("role").and_then(Json::as_str) == Some("assistant"),
        Some(
            "reasoning"
            | "function_call"
            | "custom_tool_call"
            | "web_search_call"
            | "file_search_call"
            | "computer_call"
            | "tool_search_call"
            | "program"
            | "agent_message"
            | "multi_agent_call"
            | "image_generation_call"
            | "code_interpreter_call"
            | "local_shell_call"
            | "shell_call"
            | "apply_patch_call"
            | "mcp_call"
            | "mcp_list_tools"
            | "mcp_approval_request",
        ) => true,
        _ => false,
    }
}

/// Whether the item can end a stored response's output, so that a history may
/// split after it into a `previous_response_id` and new input.
pub fn is_output_boundary_item(item: &Json) -> bool {
    is_assistant_input_item(item) || is_compaction_item(item)
}

/// `toOpenAIResponsesInputItem`: an output item as a later request states it,
/// or `None` for one that no request can hold. Follows the official SDK.
/// <https://github.com/openai/openai-node/blob/f57c9651c8d22ae82cacca27317cfa7126491011/src/lib/responses/ResponseInputItems.ts#L41-L67>
/// <https://github.com/openai/openai-node/blob/f57c9651c8d22ae82cacca27317cfa7126491011/src/lib/responses/ResponseInputItems.ts#L115-L160>
pub fn to_input_item(item: &Json) -> Option<Json> {
    let mut item = item.clone();
    drop_member(&mut item, "created_by");
    match item.get("type").and_then(Json::as_str) {
        Some("message") => {
            let content = item.as_object_mut().and_then(|item| item.get_mut("content"));
            for part in content.and_then(Json::as_array_mut).into_iter().flatten() {
                if is_type(part, "output_text") || is_type(part, "refusal") {
                    drop_member(part, "parsed");
                }
            }
        }
        Some("function_call") => drop_member(&mut item, "parsed_arguments"),
        Some("shell_call_output") => {
            let output = item.as_object_mut().and_then(|item| item.get_mut("output"));
            for entry in output.and_then(Json::as_array_mut).into_iter().flatten() {
                drop_member(entry, "created_by");
            }
        }
        Some("computer_call_output") if item.get("status").and_then(Json::as_str) == Some("failed") => return None,
        Some("custom_tool_call_output") => {
            if item
                .get("status")
                .is_some_and(|status| status.as_str() != Some("completed"))
            {
                return None;
            }
            drop_member(&mut item, "status");
        }
        _ => {}
    }
    Some(item)
}

fn drop_member(value: &mut Json, key: &str) {
    if value.get(key).is_some()
        && let Some(entries) = value.as_object_mut()
    {
        entries.shift_remove(key);
    }
}
