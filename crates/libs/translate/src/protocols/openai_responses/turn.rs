//! Port of `as-source/{round-trip,error,response-id}.ts`: sidecars are
//! encrypted reasoning items, and each authenticates the assistant's items
//! next to it.

use floway_json::{Json, JsonObject, Text, encode_hex, json, json_object};

use crate::round_trip::{SidecarOccurrence, TextPlacements, TurnMaterials, at, group_texts};
use crate::shared::{api_error, array, kind, present, uuid};

pub(super) fn is_call(item: &Json) -> bool {
    matches!(kind(item), "function_call" | "custom_tool_call")
}

/// The field a part of a message has its text in.
fn text_field(part: &Json) -> Option<&'static str> {
    match kind(part) {
        "input_text" | "output_text" => Some("text"),
        "refusal" => Some("refusal"),
        _ => None,
    }
}

fn items(turn: &Json) -> &[Json] {
    turn.as_array().unwrap_or_default()
}

pub(super) fn sidecars(turn: &Json) -> Vec<SidecarOccurrence<'_>> {
    let mut out = Vec::new();
    for (index, item) in items(turn).iter().enumerate() {
        let data = item.get("encrypted_content").and_then(Json::as_str);
        let Some(text) = data.filter(|_| kind(item) == "reasoning") else {
            continue;
        };
        let without = move || {
            let mut items = items(turn).to_vec();
            if array(item, "summary").is_empty() && array(item, "content").is_empty() {
                items.remove(index);
            } else if let Some(item) = items[index].as_object_mut() {
                item.shift_remove("encrypted_content");
            }
            items.into()
        };
        out.push(SidecarOccurrence {
            text,
            without: Box::new(without),
        });
    }
    out
}

pub(super) fn sidecar_item(id: String, data: String) -> Json {
    json!({
        "type": "reasoning",
        "id": id,
        "summary": json!([]),
        "encrypted_content": data,
        "status": "completed",
    })
}

/// The texts of each type of part, which are one to a client.
fn joined_by_type(parts: &[Json]) -> Vec<(&str, Text)> {
    let mut groups: Vec<(&str, Vec<&Text>)> = Vec::new();
    for part in parts {
        let Some(text) = text_field(part).and_then(|field| part.get(field)?.as_text()) else {
            continue;
        };
        match groups.iter_mut().find(|(known, _)| *known == kind(part)) {
            Some((_, texts)) => texts.push(text),
            None => groups.push((kind(part), vec![text])),
        }
    }
    let joined = groups.into_iter().map(|(kind, texts)| (kind, Text::concat(texts)));
    joined.collect()
}

/// The texts of a list of reasoning as one.
fn joined(item: &Json, key: &str) -> Text {
    Text::concat(array(item, key).iter().filter_map(|part| part.get("text")?.as_text()))
}

fn message_material(item: &Json) -> Json {
    let mut materials = TurnMaterials::default();
    if let Some(text) = item.get("content").filter(|content| content.as_text().is_some()) {
        materials.push("output_text", json!({ "type": "output_text", "text": text }));
        return materials.finish();
    }
    let parts = array(item, "content");
    for (kind, text) in joined_by_type(parts) {
        materials.push(
            kind,
            match kind {
                "refusal" => json!({ "type": kind, "refusal": text }),
                _ => json!({ "type": kind, "text": text }),
            },
        );
    }
    for part in parts.iter().filter(|part| text_field(part).is_none()) {
        materials.push(kind(part), json!({ "type": kind(part) }));
    }
    materials.finish()
}

/// Clients leave out an item's status, though versions before 4 count it.
/// Before 3, calls of either kind had an order of their own.
///
/// <https://github.com/openai/codex/blob/44d12036a1f3982905710e776e14094b32ab309f/codex-rs/protocol/src/models.rs#L1187-L1200>
/// <https://github.com/microsoft/vscode/blob/3dea94f77bd4081c662d86a5149862a6e4d965e7/extensions/copilot/src/platform/endpoint/node/responsesApi.ts#L432-L461>
/// <https://github.com/vercel/ai/blob/768cd3ac4d4940cfe989a32d48dd3701d2ab835e/packages/openai/src/responses/convert-to-openai-responses-input.ts#L1152-L1178>
pub(super) fn digest_material(turn: &Json, version: u8) -> Json {
    let mut materials = TurnMaterials::default();
    for item in items(turn) {
        let status = item.get("status").filter(|_| version < 4);
        let kind = kind(item);
        let material = match kind {
            "reasoning" => json!({
                "type": kind,
                "status"?: status,
                "summary": joined(item, "summary"),
                "content": joined(item, "content"),
            }),
            "message" => json!({ "type": kind, "status"?: status, "content": message_material(item) }),
            "function_call" | "custom_tool_call" => json!({
                "type": kind,
                "status"?: status,
                "call_id"?: item.get("call_id"),
                "name"?: item.get("name"),
                "namespace"?: item.get("namespace"),
                "arguments"?: item.get("arguments").filter(|_| kind == "function_call"),
                "input"?: item.get("input").filter(|_| kind == "custom_tool_call"),
            }),
            _ => json!({
                "type": kind,
                "status"?: status,
                "result"?: item.get("result").filter(|_| kind == "image_generation_call"),
            }),
        };
        let is_one_kind = version >= 3 && is_call(item);
        materials.push(if is_one_kind { "tool_call" } else { kind }, material);
    }
    materials.finish()
}

pub(super) fn replay_contents(turn: &Json) -> Vec<Json> {
    let mut out: Vec<Json> = Vec::new();
    for item in items(turn) {
        match kind(item) {
            "message" => match item.get("content") {
                Some(Json::Array(parts)) => {
                    out.extend(joined_by_type(parts).into_iter().map(|(_, text)| Json::from(text)));
                }
                content => out.extend(content.cloned()),
            },
            "reasoning" => {
                let lists = ["summary", "content"].into_iter();
                let stated = lists.filter(|key| !array(item, key).is_empty());
                out.extend(stated.map(|key| Json::from(joined(item, key))));
            }
            "function_call" => out.extend(item.get("arguments").cloned()),
            "custom_tool_call" => out.extend(item.get("input").cloned()),
            "image_generation_call" => out.extend(item.get("result").cloned()),
            _ => {}
        }
    }
    out.retain(|content| content.as_text().is_some());
    out
}

/// Where the texts of a turn are in the texts a client sees.
pub(super) fn text_placements(turn: &Json) -> TextPlacements {
    let mut placements = TextPlacements::new();
    for (index, item) in items(turn).iter().enumerate() {
        match kind(item) {
            "message" => {
                let parts = array(item, "content").iter().enumerate();
                placements.extend(group_texts(parts.filter_map(|(part, stated)| {
                    let field = text_field(stated)?;
                    let text = stated.get(field)?.as_str()?;
                    Some((kind(stated), at![index, "content", part, field], text))
                })));
            }
            "reasoning" => {
                for list in ["summary", "content"] {
                    let parts = array(item, list).iter().enumerate();
                    placements.extend(group_texts(parts.filter_map(|(part, stated)| {
                        let text = stated.get("text")?.as_str()?;
                        Some(((), at![index, list, part, "text"], text))
                    })));
                }
            }
            _ => {}
        }
    }
    placements
}

pub(super) fn write_error(error: &JsonObject) -> JsonObject {
    json_object! {
        "type": "error",
        "message"?: error.get("message"),
        "code"?: error.get("code"),
        "param"?: error.get("param"),
        "provider_specific_fields"?: api_error::merge_extensions(error, &["message", "code", "param"], &[]),
    }
}

pub(super) fn response_id(random: [u8; 16]) -> String {
    let id = encode_hex(&uuid(random));
    format!("resp_{}", &id[..24])
}

/// The list a request declares `key` with, if it has anything.
pub(super) fn stated_list<'j>(payload: &'j Json, key: &str) -> Option<&'j Json> {
    present(payload.get(key)).filter(|_| !array(payload, key).is_empty())
}
