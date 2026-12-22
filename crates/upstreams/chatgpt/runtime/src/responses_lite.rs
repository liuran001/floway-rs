//! Responses Lite: what Codex calls requests whose tools and instructions are
//! items of the input. Port of `upstreams/chatgpt/runtime/src/responses-lite.ts`.
//! <https://github.com/openai/codex/blob/b1e72963c3b71a9265a551e54beff078384efed9/codex-rs/core/src/client.rs#L876-L1000>

use anyhow::Result;
use floway_json::{Json, JsonObject, ObjectExt as _, json};

use crate::ids;

/// Tools without a namespace get this one.
/// <https://github.com/openai/codex/blob/b1e72963c3b71a9265a551e54beff078384efed9/codex-rs/tools/src/tool_spec.rs#L95-L142>
const FUNCTIONS: &str = "functions";
const BASE_INSTRUCTIONS: &str = "model.base_instructions";

fn kind(value: &Json) -> Option<&str> {
    value.get("type").and_then(Json::as_str)
}

fn is_callable(tool: &Json) -> bool {
    matches!(kind(tool), Some("function" | "custom")) && tool.get("name").and_then(Json::as_str).is_some()
}

/// The description and the tools of the namespace [`FUNCTIONS`].
fn functions(tool: &Json) -> Option<(&str, &[Json])> {
    let is_own = kind(tool) == Some("namespace") && tool.get("name")?.as_str() == Some(FUNCTIONS);
    let functions = (tool.get("description")?.as_str()?, tool.get("tools")?.as_array()?);
    is_own.then_some(functions)
}

/// `toolsForLite`: all functions in one namespace, where the first of them was.
fn grouped_tools(tools: &[Json]) -> Vec<Json> {
    let mut grouped = Vec::new();
    let mut functions_at = None;
    let (mut description, mut children) = ("", Vec::new());
    for tool in tools {
        if is_callable(tool) {
            children.push(tool.clone());
        } else if let Some((own, tools)) = functions(tool) {
            if !floway_json::string::trim(own).is_empty() {
                description = own;
            }
            children.extend_from_slice(tools);
        } else {
            grouped.push(tool.clone());
            continue;
        }
        functions_at.get_or_insert(grouped.len());
    }
    if let Some(at) = functions_at.filter(|_| !children.is_empty()) {
        let namespace = json!({
            "type": "namespace",
            "name": FUNCTIONS,
            "description": description,
            "tools": children,
        });
        // Those behind the first function were counted without it.
        grouped.insert(at, namespace);
    }
    grouped
}

/// `isAdditionalToolsItem`.
fn is_tools_item(item: &Json) -> bool {
    let id = item.get("id");
    kind(item) == Some("additional_tools")
        && item.get("role").and_then(Json::as_str) == Some("developer")
        && item.get("tools").is_some_and(|tools| tools.as_array().is_some())
        && id.is_none_or(|id| id.is_null() || id.as_text().is_some())
}

/// `removeLiteImageDetail`. Codex leaves the detail out of images of messages
/// and of the outputs of its tools.
/// <https://github.com/openai/codex/blob/b1e72963c3b71a9265a551e54beff078384efed9/codex-rs/core/src/client_common.rs#L59-L117>
fn strip_image_detail(item: &mut Json) {
    let key = match kind(item) {
        Some("message") => "content",
        Some("function_call_output" | "custom_tool_call_output") => "output",
        _ => return,
    };
    let has_detail = |part: &Json| kind(part) == Some("input_image") && part.get("detail").is_some();
    let parts = item.get(key).and_then(Json::as_array).unwrap_or_default();
    if !parts.iter().any(has_detail) {
        return;
    }
    let parts = item.as_object_mut().and_then(|item| item.get_mut(key)?.as_array_mut());
    for part in parts.into_iter().flatten().filter(|part| has_detail(part)) {
        if let Some(part) = part.as_object_mut() {
            part.shift_remove("detail");
        }
    }
}

/// `encodeChatGPTResponsesLiteRequest`: the payload, and the fields that became
/// items. Its instructions and tools must have been read. The ids of the items
/// depend on their content and the thread, as those of Codex do, so that the
/// beginning of a conversation stays the same.
/// <https://github.com/openai/codex/blob/b1e72963c3b71a9265a551e54beff078384efed9/codex-rs/core/src/client.rs#L902-L965>
pub fn encode(payload: &JsonObject, thread_id: &str) -> Result<(JsonObject, JsonObject)> {
    let namespace = ids::v5(thread_id, ids::NAMESPACE_OID);
    let own_id = |prefix: &str, content: &str| format!("{prefix}_{}", ids::text(ids::v5(content, namespace)));
    let mut body = payload.clone();
    let mut moved = JsonObject::new();
    let stated = payload.get("input").and_then(Json::as_array).unwrap_or_default();
    let mut input = Vec::with_capacity(stated.len() + 2);

    let tools = payload.get("tools").and_then(Json::as_array);
    // Those that are items already belong where they are.
    // https://developers.openai.com/api/docs/guides/tools-tool-search#add-tools-at-a-specific-point-in-the-input
    if tools.is_some() || !stated.iter().any(is_tools_item) {
        let tools = Json::array(grouped_tools(tools.unwrap_or_default()));
        let id = own_id("at", &tools.stringify()?);
        let item = json!({ "type": "additional_tools", "role": "developer", "tools": tools, "id": id });
        input.push(item);
    }
    if tools.is_some() {
        moved.set("tools", payload["tools"].clone());
    }
    if tools.is_some() || payload.get("tools").is_some_and(Json::is_null) {
        body.shift_remove("tools");
    }

    let instructions = payload.get("instructions");
    if let Some(text) = instructions.and_then(Json::as_str).filter(|text| !text.is_empty()) {
        input.push(
            json!({
                "type": "message",
                "role": "developer",
                "content": vec![json!({ "type": "input_text", "text": text })],
                "id": own_id("msg", text),
                "internal_chat_message_metadata_passthrough": json!({
                    "content_item_kinds": vec![Json::from(BASE_INSTRUCTIONS)],
                }),
            }),
        );
        moved.set("instructions", text);
    }
    if instructions.is_some_and(|text| text.is_null() || text.as_str().is_some()) {
        body.shift_remove("instructions");
    }

    input.extend_from_slice(stated);
    input.iter_mut().for_each(strip_image_detail);
    body.set("input", input);
    body.set("parallel_tool_calls", false);
    let mut reasoning = payload.get("reasoning").and_then(Json::as_object).cloned();
    let reasoning = reasoning.get_or_insert_default();
    reasoning.set("context", "all_turns");
    body.set("reasoning", std::mem::take(reasoning));
    Ok((body, moved))
}

/// `projectMovedChatGPTResponsesFields`: responses state the tools and the
/// instructions as the client did.
pub fn project_moved(mut event: Json, moved: &JsonObject) -> Json {
    let has_response = matches!(
        kind(&event),
        Some(
            "response.queued"
                | "response.created"
                | "response.in_progress"
                | "response.completed"
                | "response.incomplete"
                | "response.failed"
        )
    );
    if let Some(event) = event.as_object_mut().filter(|_| has_response) {
        let mut response = event.get("response").and_then(Json::as_object).cloned();
        let response = response.get_or_insert_default();
        response.spread(moved);
        event.set("response", std::mem::take(response));
    }
    event
}
