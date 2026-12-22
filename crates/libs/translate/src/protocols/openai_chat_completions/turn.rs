//! Port of `as-source/round-trip.ts`: sidecars are `reasoning_details`, and each
//! authenticates one assistant message.

use floway_json::{Json, JsonObject, Text, json, json_object};

use crate::round_trip::SidecarOccurrence;
use crate::shared::present;

/// Names of one field. Upstreams choose among them.
pub(super) const REASONING_FIELDS: [&str; 3] = ["reasoning", "reasoning_text", "reasoning_content"];

/// The `type` of a part, tool or detail.
pub(super) fn kind(value: &Json) -> &str {
    value.get("type").and_then(Json::as_str).unwrap_or("undefined")
}

pub(super) fn array<'j>(value: &'j Json, key: &str) -> &'j [Json] {
    value.get(key).and_then(Json::as_array).unwrap_or_default()
}

fn is_encrypted(detail: &Json) -> bool {
    kind(detail) == "reasoning.encrypted"
}

pub(super) fn sidecars(turn: &Json) -> Vec<SidecarOccurrence<'_>> {
    let mut out = Vec::new();
    for (index, detail) in array(turn, "reasoning_details").iter().enumerate() {
        let data = detail.get("data").and_then(Json::as_str);
        let Some(text) = data.filter(|_| is_encrypted(detail)) else {
            continue;
        };
        let without = move || {
            let mut turn = turn.clone();
            let details = turn
                .as_object_mut()
                .and_then(|turn| turn.get_mut("reasoning_details"))
                .and_then(Json::as_array_mut);
            if let Some(details) = details {
                details.remove(index);
            }
            turn
        };
        out.push(SidecarOccurrence {
            text,
            without: Box::new(without),
        });
    }
    out
}

/// Our own extension of OpenRouter's `reasoning_details`.
/// <https://openrouter.ai/docs/guides/best-practices/reasoning-tokens#reasoning-details-api-shape>
pub(super) fn sidecar_detail(data: String) -> Json {
    json!({ "type": "reasoning.encrypted", "data": data, "format": "unknown", "index": 1.0 })
}

/// The texts of a type, which are one to a client.
fn joined(parts: &[Json], channel: &'static str) -> Option<Text> {
    let mut texts = parts.iter().filter(|part| kind(part) == channel).peekable();
    texts.peek()?;
    Some(Text::concat(
        texts.filter_map(|part| part.get(channel).and_then(Json::as_text)),
    ))
}

fn content_material(content: &Json) -> Json {
    let Some(parts) = content.as_array() else {
        return content.clone();
    };
    let mut material = Vec::new();
    for channel in ["text", "refusal"] {
        if let Some(text) = joined(parts, channel) {
            let mut part = json_object! { "type": channel };
            part.insert(channel.to_owned(), text.into());
            material.push(part.into());
        }
    }
    material.into()
}

fn call_material(call: &Json) -> Json {
    let is_function = kind(call) == "function";
    let (body, input) = if is_function {
        ("function", "arguments")
    } else {
        ("custom", "input")
    };
    let field = |key: &str| call.get(body).and_then(|body| body.get(key));
    let mut material = json_object! { "type": body, "id"?: call.get("id"), "name"?: field("name") };
    if let Some(value) = field(input) {
        material.insert(input.to_owned(), value.clone());
    }
    material.into()
}

fn reasoning_text(turn: &Json) -> Vec<Json> {
    let fields = REASONING_FIELDS.into_iter();
    fields
        .filter_map(|field| Some(json!({ "field": field, "value": turn.get(field)? })))
        .collect()
}

fn reasoning_details(turn: &Json) -> Vec<Json> {
    let summary = |detail: &Json| {
        let summary = detail.get("summary").filter(|summary| summary.as_text().is_some());
        summary.filter(|_| kind(detail) == "reasoning.summary").cloned()
    };
    let details = array(turn, "reasoning_details").iter();
    details
        .map(|detail| {
            json!({
                "type"?: detail.get("type").filter(|kind| kind.as_str().is_some()),
                "summary"?: summary(detail),
            })
        })
        .collect()
}

/// Version 1 told an empty or null field from one that is not there, which
/// clients do not keep.
pub(super) fn digest_material(turn: &Json, version: u8) -> Json {
    let is_strict = version == 1;
    let field = |key| turn.get(key).filter(|value| is_strict || !value.is_null());
    let calls = field("tool_calls").and_then(Json::as_array);
    let call = |call: &Json| match call.is_null() {
        true => Json::Null,
        false => json!({ "name"?: call.get("name"), "arguments"?: call.get("arguments") }),
    };
    json!({
        "content"?: field("content").map(content_material),
        "refusal"?: field("refusal"),
        "function_call"?: field("function_call").map(call),
        "tool_calls"?: calls
            .filter(|calls| is_strict || !calls.is_empty())
            .map(|calls| calls.iter().map(call_material).collect::<Vec<_>>()),
        "reasoningText": reasoning_text(turn),
        "reasoningDetails": reasoning_details(turn),
    })
}

pub(super) fn replay_contents(turn: &Json) -> Vec<Json> {
    let mut out: Vec<Json> = Vec::new();
    match turn.get("content") {
        Some(Json::Array(parts)) => {
            let texts = ["text", "refusal"].into_iter();
            out.extend(texts.filter_map(|channel| joined(parts, channel)).map(Json::from));
        }
        content => out.extend(content.cloned()),
    }
    out.extend(turn.get("refusal").cloned());
    out.extend(REASONING_FIELDS.iter().filter_map(|field| turn.get(field)).cloned());
    let details = array(turn, "reasoning_details").iter();
    out.extend(
        details
            .filter(|detail| kind(detail) == "reasoning.summary")
            .filter_map(|detail| detail.get("summary"))
            .cloned(),
    );
    let input = |call: &Json, body: &str, key: &str| call.get(body).and_then(|body| body.get(key)).cloned();
    out.extend(input(turn, "function_call", "arguments"));
    out.extend(array(turn, "tool_calls").iter().filter_map(|call| match kind(call) {
        "function" => input(call, "function", "arguments"),
        _ => input(call, "custom", "input"),
    }));
    out.retain(|content| content.as_text().is_some());
    out
}

/// A call's name and input, which its type tells where to find.
pub(super) fn call_body(call: &Json) -> &Json {
    let key = if kind(call) == "custom" { "custom" } else { "function" };
    call.get(key).unwrap_or(&Json::Null)
}

/// The `function_call` older clients and servers use for a single call.
pub(super) fn legacy_call(message: &Json) -> Option<&Json> {
    present(message.get("function_call"))
}

pub(super) fn string(object: &Json, key: &str) -> Option<String> {
    object.get(key).and_then(Json::as_str).map(str::to_owned)
}

/// The ids of a message's calls, in the order the conversation answers them.
pub(super) fn call_ids(message: &Json) -> Vec<Option<String>> {
    let legacy = legacy_call(message).map(|_| None);
    let calls = array(message, "tool_calls").iter().map(|call| string(call, "id"));
    legacy.into_iter().chain(calls).collect()
}

/// The error object responses and streams share.
pub(super) fn write_error(error: &JsonObject) -> JsonObject {
    const REPRESENTED: [&str; 4] = ["message", "type", "code", "param"];
    json_object! {
        "message"?: error.get("message"),
        "type"?: error.get("type"),
        "code"?: error.get("code"),
        "param"?: error.get("param"),
        "provider_specific_fields"?: crate::shared::api_error::merge_extensions(error, &REPRESENTED, &[]),
    }
}
