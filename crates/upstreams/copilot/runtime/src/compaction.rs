//! Copilot cannot compact a conversation by itself. It answers the item that
//! Codex asks for that with, in a request like any other, and what a compaction
//! would answer is made of that. Port of
//! `upstreams/copilot/runtime/src/compaction.ts`.
//!
//! - <https://github.com/openai/codex/blob/3d805abdf09093bfa806f359a5adc6514766c420/codex-rs/core/src/compact_remote_v2.rs#L439-L501>
//! - <https://github.com/openai/codex/blob/3d805abdf09093bfa806f359a5adc6514766c420/codex-rs/utils/string/src/truncate.rs#L71-L74>

use anyhow::{Result, bail};
use floway_json::{Json, JsonObject, ObjectExt as _, json};
use floway_protocols::openai_responses::{GeneratedItem, is_compaction_item};

/// `COMPACTION_TRIGGER`.
pub fn compaction_trigger() -> Json {
    json!({ "type": "compaction_trigger" })
}

/// What OpenAI keeps of a conversation, as was seen of a long one: messages of
/// all roles, and nothing about tools, which is inside of what it encrypts.
/// Codex leaves out those of the assistant, the server does not.
const RETAINED_ROLES: [&str; 4] = ["user", "assistant", "developer", "system"];

/// How much of the messages is kept, and how many bytes make a token, both as
/// in Codex, which says that the server does the same. What is no text costs
/// nothing.
const RETAINED_TOKENS: usize = 64_000;
const BYTES_PER_TOKEN: usize = 4;

fn is_type(value: &Json, kind: &str) -> bool {
    value.get("type").and_then(Json::as_str) == Some(kind)
}

/// `normalizeContent`.
fn input_content(content: Option<&Json>) -> Vec<Json> {
    let Some(content) = content else { return Vec::new() };
    if let Some(text) = content.as_text() {
        return vec![json!({ "type": "input_text", "text": text.clone() })];
    }
    let part = |part: &Json| {
        let mut part = part.clone();
        if is_type(&part, "output_text")
            && let Some(part) = part.as_object_mut()
        {
            part.set("type", "input_text");
        }
        part
    };
    content.as_array().unwrap_or_default().iter().map(part).collect()
}

/// `compactionResponse`: a compaction of `input`, all text of which is there,
/// from the response that was `generated` for it.
///
/// The messages are new items, with ids of their own. A client sends the whole
/// output as its next input. There may be more than one compaction in it, each
/// of which can be replayed: `gpt-5-mini-2025-08-07` makes two. No rule is
/// against that.
/// <https://github.com/openresponses/openresponses/blob/92c12d96d7b61d6d15e2214daa5e9c6000ab6e1c/public/openapi/openapi.json#L3935-L3953>
pub fn compaction_response(input: &[Json], generated: &JsonObject) -> Result<Json> {
    let mut kept = Vec::new();
    let mut used = 0;
    let is_retained = |item: &&Json| {
        let role = item.get("role").and_then(Json::as_str);
        is_type(item, "message") && role.is_some_and(|role| RETAINED_ROLES.contains(&role))
    };
    for item in input.iter().rev().filter(is_retained) {
        let content = input_content(item.get("content"));
        let texts = content.iter().filter(|part| is_type(part, "input_text"));
        let texts = texts.filter_map(|part| part.get("text").and_then(Json::as_str));
        let tokens: usize = texts.map(|text| text.len().div_ceil(BYTES_PER_TOKEN)).sum();
        used += tokens.max(1);
        if used > RETAINED_TOKENS && !kept.is_empty() {
            break;
        }
        let status = item.get("status").filter(|status| !status.is_null()).cloned();
        kept.push(json!({
            "type": "message",
            "id": GeneratedItem::Message.id(rand::random()),
            "status": status.unwrap_or_else(|| "completed".into()),
            "role": item.get("role").cloned().unwrap_or_default(),
            "content": Json::array(content),
            "phase"?: item.get("phase").cloned(),
        }));
    }
    let output = generated.get("output").and_then(Json::as_array).unwrap_or_default();
    let mut compactions = output.iter().filter(|item| is_compaction_item(item)).peekable();
    if compactions.peek().is_none() {
        bail!("Copilot's compaction trigger turn returned no compaction output item");
    }
    let output = kept.into_iter().rev().chain(compactions.cloned()).collect();
    let mut compaction = generated.clone();
    compaction.set("object", "response.compaction");
    compaction.set("output", Json::array(output));
    Ok(compaction.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_last_messages() {
        let message = |text: &str| json!({ "type": "message", "role": "user", "content": text });
        let long = "x".repeat(RETAINED_TOKENS * BYTES_PER_TOKEN - 4);
        let input = [
            message("first"),
            message(&long),
            message("last"),
            json!({ "type": "function_call" }),
        ];
        let generated = json!({ "id": "r", "output": Json::array(vec![json!({ "type": "compaction" })]) });
        let generated = generated.as_object().unwrap();
        let count = |input: &[Json]| {
            let compaction = compaction_response(input, generated).unwrap();
            compaction.get("output").and_then(Json::as_array).unwrap().len()
        };
        assert_eq!(count(&input), 3);
        assert_eq!(count(&input[..2]), 2);
        assert!(compaction_response(&input, &JsonObject::new()).is_err());
    }
}
