//! What Copilot takes of OpenAI Responses. Port of `lib/headers.ts` and
//! `lib/payload.ts` in
//! `upstreams/copilot/runtime/src/pipelines/chat/openai-responses`.

use floway_json::{Json, JsonObject, ObjectExt as _};
use floway_protocols::common::is_base64_image_data_url;
use floway_protocols::openai_responses::{fill_empty_namespace_descriptions, tool_entries};

use crate::images::{Path, Step};

fn type_of(value: &Json) -> Option<&str> {
    value.get("type").and_then(Json::as_str)
}

/// The parts of an item that may have images: its member and them.
fn parts(item: &Json) -> (&'static str, &[Json]) {
    let key = match type_of(item) {
        Some("message") => "content",
        Some("function_call_output" | "custom_tool_call_output") => "output",
        _ => return ("", &[]),
    };
    (key, item.get(key).and_then(Json::as_array).unwrap_or_default())
}

/// Where the images are that are inside of the request.
pub fn image_urls(payload: &Json) -> Vec<Path> {
    let mut paths = Vec::new();
    let input = payload.get("input").and_then(Json::as_array).unwrap_or_default();
    for (item_at, item) in input.iter().enumerate() {
        let (key, parts) = parts(item);
        for (at, part) in parts.iter().enumerate() {
            let url = part.get("image_url").and_then(Json::as_text);
            if type_of(part) == Some("input_image") && url.is_some_and(is_base64_image_data_url) {
                paths.push(vec![
                    Step::Key("input"),
                    Step::At(item_at),
                    Step::Key(key),
                    Step::At(at),
                    Step::Key("image_url"),
                ]);
            }
        }
    }
    paths
}

/// `deriveOpenAIResponsesWireHeaders`.
///
/// - <https://github.com/caozhiyuan/copilot-api/blob/cd8207cb70ede07771bf37a04accfbf2af76d980/src/routes/responses/utils.ts#L75-L87>
/// - <https://github.com/caozhiyuan/copilot-api/blob/cd8207cb70ede07771bf37a04accfbf2af76d980/src/routes/responses/utils.ts#L176-L201>
pub fn wire_headers(input: &[Json]) -> Vec<(&'static str, String)> {
    let is_agent = input.last().is_some_and(|last| match last.get("role") {
        None | Some(Json::Null) => true,
        Some(role) => matches!(role.as_str(), Some("" | "assistant")),
    });
    let mut headers = vec![("x-initiator", if is_agent { "agent" } else { "user" }.to_owned())];
    let is_image = |part: &Json| type_of(part) == Some("input_image");
    if input.iter().any(|item| parts(item).1.iter().any(is_image)) {
        headers.push(("copilot-vision-request", "true".to_owned()));
    }
    headers
}

fn is_image_generation(tool: &Json) -> bool {
    type_of(tool) == Some("image_generation")
}

fn declares_image_generation(item: &Json) -> bool {
    let tools = item.get("tools").and_then(Json::as_array).unwrap_or_default();
    matches!(type_of(item), Some("additional_tools" | "tool_search_output")) && tools.iter().any(is_image_generation)
}

/// `stripImageGenerationFromPayload`: Copilot refuses this tool.
///
/// - <https://developers.openai.com/api/docs/guides/tools-image-generation>
/// - <https://github.com/caozhiyuan/copilot-api/blob/5d37d5b1ac6566c935a5c26d046396ee5fa423cc/src/routes/responses/handler.ts#L187-L204>
fn strip_image_generation(payload: &mut JsonObject) {
    let has_removed = tool_entries(payload).any(|(_, tool)| is_image_generation(tool));
    if has_removed {
        let tools = payload.shift_remove("tools");
        let input = payload.get("input").and_then(Json::as_array).unwrap_or_default();
        if input.iter().any(declares_image_generation) {
            let input = payload.get_mut("input").and_then(Json::as_array_mut);
            for item in input
                .into_iter()
                .flatten()
                .filter(|item| declares_image_generation(item))
            {
                let tools = item.as_object_mut().and_then(|item| item.get_mut("tools"));
                if let Some(tools) = tools.and_then(Json::as_array_mut) {
                    tools.retain(|tool| !is_image_generation(tool));
                }
            }
        }
        if let Some(mut tools) = tools {
            let mut is_emptied = false;
            if let Some(own) = tools.as_array_mut() {
                let before = own.len();
                own.retain(|tool| !is_image_generation(tool));
                is_emptied = own.is_empty() && before > 0;
            }
            if !is_emptied {
                payload.set("tools", tools);
            }
        }
    }
    let has_tools = |payload: &JsonObject| tool_entries(payload).next().is_some();
    let Some(choice) = payload.get("tool_choice") else {
        return;
    };
    if is_image_generation(choice) {
        if has_tools(payload) {
            payload.set("tool_choice", "none");
        } else {
            payload.shift_remove("tool_choice");
        }
    } else if type_of(choice) == Some("allowed_tools") {
        let tools = choice.get("tools").and_then(Json::as_array).unwrap_or_default();
        if !tools.iter().any(is_image_generation) {
            return;
        }
        let is_optional = choice.get("mode").and_then(Json::as_str) == Some("auto");
        if is_optional && tools.iter().all(is_image_generation) {
            payload.set("tool_choice", "none");
            return;
        }
        let choice = payload.get_mut("tool_choice").and_then(Json::as_object_mut);
        let tools = choice.and_then(|choice| choice.get_mut("tools"));
        if let Some(tools) = tools.and_then(Json::as_array_mut) {
            tools.retain(|tool| !is_image_generation(tool));
        }
    } else if has_removed && choice.as_str() == Some("required") && !has_tools(payload) {
        payload.shift_remove("tool_choice");
    }
}

/// The body for `/responses`, but for its input, which may get another item,
/// and the model. Copilot refuses any `service_tier`, also for models of the
/// fast lane.
/// <https://github.com/caozhiyuan/copilot-api/commit/f7835a44f06976cab874700e4d94a5f5c0379369>
pub fn shape(payload: &mut JsonObject) {
    fill_empty_namespace_descriptions(payload);
    payload.shift_remove("service_tier");
    strip_image_generation(payload);
}

#[cfg(test)]
mod tests {
    use super::*;
    use floway_json::parse;

    fn shaped(payload: &str) -> String {
        let mut payload = parse(payload).unwrap().as_object().unwrap().clone();
        shape(&mut payload);
        Json::from(payload).stringify().unwrap()
    }

    #[test]
    fn takes_image_generation_out() {
        let only = r#"{"tools":[{"type":"image_generation"}],"input":[],"tool_choice":"required","service_tier":"x"}"#;
        assert_eq!(shaped(only), r#"{"input":[]}"#);
        let chosen = r#"{"tools":[{"type":"image_generation"},{"type":"shell"}],"input":[],"tool_choice":{"type":"image_generation"}}"#;
        let expected = r#"{"input":[],"tool_choice":"none","tools":[{"type":"shell"}]}"#;
        assert_eq!(shaped(chosen), expected);
        let inside = r#"{"input":[{"type":"additional_tools","tools":[{"type":"image_generation"}]}],"tool_choice":{"type":"allowed_tools","mode":"required","tools":[{"type":"image_generation"}]}}"#;
        let expected = r#"{"input":[{"type":"additional_tools","tools":[]}],"tool_choice":{"type":"allowed_tools","mode":"required","tools":[]}}"#;
        assert_eq!(shaped(inside), expected);
    }
}
