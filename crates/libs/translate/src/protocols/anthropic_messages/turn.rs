//! Port of `as-source/round-trip.ts`: sidecars are in `redacted_thinking`
//! blocks, and authenticate the assistant messages next to each other.

use floway_json::{Json, Text, json, json_object};

use crate::error::TranslateError;
use crate::round_trip::{SidecarOccurrence, TextPlacements, TurnMaterials, at, group_texts};
use crate::shared::require_object;

/// The `type` of a block.
pub(super) fn kind(block: &Json) -> &str {
    block.get("type").and_then(Json::as_str).unwrap_or("undefined")
}

pub(super) fn blocks(message: &Json) -> &[Json] {
    message.get("content").and_then(Json::as_array).unwrap_or_default()
}

/// Texts of either type are one text each to a client.
const CHANNELS: [&str; 2] = ["text", "thinking"];

/// The type of a block that is text, which also names the field it is in.
fn channel(block: &Json) -> Option<&'static str> {
    CHANNELS.into_iter().find(|channel| *channel == kind(block))
}

fn messages(turn: &Json) -> &[Json] {
    turn.as_array().unwrap_or_default()
}

fn citations(block: &Json) -> impl Iterator<Item = &Json> {
    let citations = block.get("citations").and_then(Json::as_array).unwrap_or_default();
    citations
        .iter()
        .map(|citation| citation.get("cited_text").unwrap_or(&Json::Null))
}

pub(super) fn sidecars(turn: &Json) -> Vec<SidecarOccurrence<'_>> {
    let mut out = Vec::new();
    for (message_index, message) in messages(turn).iter().enumerate() {
        for (block_index, block) in blocks(message).iter().enumerate() {
            let data = block.get("data").and_then(Json::as_str);
            let Some(text) = data.filter(|_| kind(block) == "redacted_thinking") else {
                continue;
            };
            let without = move || {
                let mut turn = turn.clone();
                let message = turn.as_array_mut().and_then(|messages| messages.get_mut(message_index));
                let content = message
                    .and_then(Json::as_object_mut)
                    .and_then(|message| message.get_mut("content"))
                    .and_then(Json::as_array_mut);
                if let Some(content) = content {
                    content.remove(block_index);
                }
                turn
            };
            out.push(SidecarOccurrence {
                text,
                without: Box::new(without),
            });
        }
    }
    out
}

fn message_material(message: &Json) -> Result<Json, TranslateError> {
    let mut materials = TurnMaterials::default();
    if let Some(text) = message.get("content").and_then(Json::as_text) {
        materials.push(
            "text",
            json!({ "type": "text", "text": text.clone(), "citations": json!([]) }),
        );
        return Ok(materials.finish());
    }
    let mut texts = CHANNELS.map(|_| None::<String>);
    let mut cited = Vec::new();
    for block in blocks(message) {
        if let Some(channel) = channel(block) {
            let text = block.get(channel).and_then(Json::as_str).unwrap_or_default();
            let index = usize::from(channel == CHANNELS[1]);
            texts[index].get_or_insert_default().push_str(text);
        }
        match kind(block) {
            "text" => cited.extend(citations(block).cloned()),
            "thinking" => {}
            "tool_use" => {
                let input = require_object(block.get("input").unwrap_or(&Json::Null))?;
                let material = json!({
                    "type": "tool_use",
                    "id"?: block.get("id"),
                    "name"?: block.get("name"),
                    "input": input,
                });
                materials.push("tool_use", material);
            }
            other => materials.push(other, json!({ "type": other })),
        }
    }
    let [text, thinking] = texts;
    if let Some(text) = text {
        materials.push("text", json!({ "type": "text", "text": text, "citations": cited }));
    }
    if let Some(thinking) = thinking {
        materials.push("thinking", json!({ "type": "thinking", "thinking": thinking }));
    }
    Ok(materials.finish())
}

pub(super) fn digest_material(turn: &Json) -> Result<Json, TranslateError> {
    let messages: Result<Vec<Json>, _> = messages(turn).iter().map(message_material).collect();
    Ok(messages?.into())
}

pub(super) fn replay_contents(turn: &Json) -> Vec<Json> {
    let mut out = Vec::new();
    for message in messages(turn) {
        if let Some(text) = message.get("content").filter(|content| content.as_text().is_some()) {
            out.push(text.clone());
            continue;
        }
        for name in CHANNELS {
            let texts = blocks(message)
                .iter()
                .filter(|block| channel(block) == Some(name))
                .filter_map(|block| block.get(name).and_then(Json::as_text));
            out.push(Json::Text(Text::concat(texts)));
        }
        for block in blocks(message) {
            match kind(block) {
                "text" => out.extend(citations(block).filter(|text| text.as_text().is_some()).cloned()),
                "tool_use" => out.extend(block.get("input").filter(|input| input.as_object().is_some()).cloned()),
                _ => {}
            }
        }
    }
    out
}

/// Where the texts of a message are in the texts a client sees.
pub(super) fn text_placements(message: &Json) -> TextPlacements {
    group_texts(blocks(message).iter().enumerate().filter_map(|(index, block)| {
        let channel = channel(block)?;
        let text = block.get(channel).and_then(Json::as_str)?;
        Some((channel, at!["content", index, channel], text))
    }))
}

pub(super) fn sidecar_block(data: String) -> Json {
    Json::Object(std::sync::Arc::new(
        json_object! { "type": "redacted_thinking", "data": data },
    ))
}
