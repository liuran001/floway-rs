//! What Copilot takes of OpenAI Chat Completions. Port of `lib/` and
//! `stages/guard-whitespace.ts` in
//! `upstreams/copilot/runtime/src/pipelines/chat/openai-chat-completions`.

use std::collections::HashMap;

use floway_json::{Json, JsonObject, ObjectExt as _, json};
use floway_protocols::common::is_base64_image_data_url;

use crate::images::{Path, Step};
use crate::whitespace::WhitespaceRun;

fn list<'j>(value: &'j Json, key: &str) -> &'j [Json] {
    value.get(key).and_then(Json::as_array).unwrap_or_default()
}

fn has_role(message: &Json, role: &str) -> bool {
    message.get("role").and_then(Json::as_str) == Some(role)
}

fn is_image(part: &Json) -> bool {
    part.get("type").and_then(Json::as_str) == Some("image_url")
}

/// Where the images are that are inside of the request.
pub fn image_urls(payload: &Json) -> Vec<Path> {
    let mut paths = Vec::new();
    for (message_at, message) in list(payload, "messages").iter().enumerate() {
        for (at, part) in list(message, "content").iter().enumerate() {
            let url = part.get("image_url").and_then(|image| image.get("url")?.as_text());
            if is_image(part) && url.is_some_and(is_base64_image_data_url) {
                paths.push(vec![
                    Step::Key("messages"),
                    Step::At(message_at),
                    Step::Key("content"),
                    Step::At(at),
                    Step::Key("image_url"),
                    Step::Key("url"),
                ]);
            }
        }
    }
    paths
}

/// `deriveOpenAIChatCompletionsWireHeaders`.
/// <https://github.com/caozhiyuan/copilot-api/blob/cd0d0182eb4b9bf68a3376dc79728afa7f42ce07/src/services/copilot/create-chat-completions.ts#L28-L49>
pub fn wire_headers(messages: &[Json]) -> Vec<(&'static str, String)> {
    let last = messages.last();
    let is_agent = last.is_some_and(|last| has_role(last, "assistant") || has_role(last, "tool"));
    let mut headers = vec![("x-initiator", if is_agent { "agent" } else { "user" }.to_owned())];
    if messages
        .iter()
        .flat_map(|message| list(message, "content"))
        .any(is_image)
    {
        headers.push(("copilot-vision-request", "true".to_owned()));
    }
    headers
}

/// `isCacheMarkerEligible`.
fn has_content(message: &Json) -> bool {
    message.get("content").is_some_and(|content| match content.as_text() {
        Some(text) => !text.is_empty(),
        None => content.as_array().is_some_and(|parts| !parts.is_empty()),
    })
}

/// `splitGeminiToolCallContent`: Copilot throws away what a model of Gemini's
/// said together with a call of a tool, unless it is a message of its own. The
/// `reasoning_opaque` stays with the call, or both are thrown away.
///
/// - <https://github.com/openai/openai-node/blob/61539248cbe04665de68a71e6fd878127ae4db87/src/resources/chat/completions/completions.ts#L580-L619>
fn split_tool_call_content(messages: &mut Vec<Json>) {
    let is_split = |message: &Json| {
        has_role(message, "assistant") && !list(message, "tool_calls").is_empty() && has_content(message)
    };
    if !messages.iter().any(is_split) {
        return;
    }
    for message in std::mem::take(messages) {
        if !is_split(&message) {
            messages.push(message);
            continue;
        }
        let mut call = message.as_object().cloned().unwrap_or_default();
        messages.push(json!({
            "role": "assistant",
            "content": call.get("content").cloned().unwrap_or_default(),
            "name"?: call.get("name").cloned(),
        }));
        call.set("content", Json::Null);
        messages.push(call.into());
    }
}

/// `attachCacheControlMarkers`: has Copilot cache the conversation up to the
/// first two messages of the system and the last two others.
/// <https://github.com/caozhiyuan/copilot-api/blob/9be0eb602f1ffee7597741c9af9bc66a68e1a241/src/routes/messages/api-flows.ts#L381-L432>
fn mark_for_cache(messages: &mut [Json]) {
    const MARKERS: usize = 2;
    let with_content = |(_, message): &(usize, &Json)| has_content(message);
    let of_system = |(_, message): &(usize, &Json)| has_role(message, "system");
    let system = messages.iter().enumerate().filter(of_system).filter(with_content);
    let others = messages.iter().enumerate().rev();
    let others = others.filter(|message| !of_system(message)).filter(with_content);
    let marked: Vec<_> = system
        .take(MARKERS)
        .chain(others.take(MARKERS))
        .map(|(at, _)| at)
        .collect();
    for at in marked {
        if let Some(message) = messages[at].as_object_mut() {
            message.set("copilot_cache_control", json!({ "type": "ephemeral" }));
        }
    }
}

/// The body for `/chat/completions`, but for the model, of which `model` is the
/// name.
pub fn shape(payload: &mut JsonObject, model: &str) {
    if let Some(messages) = payload.get_mut("messages").and_then(Json::as_array_mut) {
        if model.starts_with("gemini") {
            split_tool_call_content(messages);
        }
        mark_for_cache(messages);
    }
}

/// `isWhitespaceExceeded`, over the chunks of one answer.
#[derive(Default)]
pub struct WhitespaceGuard(HashMap<(Option<u64>, Option<u64>), WhitespaceRun>);

impl WhitespaceGuard {
    pub const MESSAGE: &'static str =
        "Copilot tool call arguments contained excessive consecutive whitespace, indicating a degenerate response.";

    pub fn overflows(&mut self, chunk: &Json) -> bool {
        let index = |value: &Json| value.get("index").and_then(Json::as_index);
        for choice in list(chunk, "choices") {
            let Some(delta) = choice.get("delta") else { continue };
            for call in list(delta, "tool_calls") {
                let arguments = call
                    .get("function")
                    .and_then(|function| function.get("arguments")?.as_str());
                let Some(arguments) = arguments else { continue };
                let run = self.0.entry((index(choice), index(call))).or_default();
                if run.overflows(arguments) {
                    return true;
                }
            }
        }
        false
    }
}
