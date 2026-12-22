//! Copilot names an item of a response anew in every event, and yet wants the
//! last of those names back with what is encrypted in it. So clients get one
//! made here, and the other goes behind the encrypted text. Port of
//! `lib/item-id-{carrier,membrane}.ts` in
//! `upstreams/copilot/runtime/src/pipelines/chat/openai-responses`.

use std::collections::HashMap;

use anyhow::{Context as _, Result, bail};
use floway_json::{Json, JsonObject, ObjectExt as _, encode_hex, json, parse};
use floway_protocols::openai_responses::is_compaction_item;
use floway_upstream_runtime::opaque_trailer::{
    OpaqueValueOrigin, append_opaque_trailer, decode_opaque_value, encode_opaque_value, split_opaque_trailer,
};

/// `wrapCopilotItemId`.
fn wrap(value: &str, id: &str) -> Result<String> {
    let original = decode_opaque_value(value);
    let data = json!({ "version": 1_u64, "origin": original.origin.as_str(), "id": id });
    append_opaque_trailer(Some(&original), data.stringify()?.as_bytes())
}

/// `unwrapCopilotItemId`: the value as Copilot had it, and the id. `None` if
/// there is none behind it.
fn unwrap(value: &str) -> Option<(String, String)> {
    let framed = split_opaque_trailer(value, 1)?;
    let data = parse(std::str::from_utf8(framed.trailer()).ok()?).ok()?;
    let is_own = data.as_object()?.len() == 3 && data.get("version")?.as_f64() == Some(1.0);
    let origin = match data.get("origin")?.as_str()? {
        "raw" => OpaqueValueOrigin::Raw,
        "base64" => OpaqueValueOrigin::Base64,
        "base64url" => OpaqueValueOrigin::Base64Url,
        _ => return None,
    };
    let id = data.get("id")?.as_str().filter(|id| is_own && !id.is_empty())?;
    Some((encode_opaque_value(framed.original(), origin).ok()?, id.to_owned()))
}

/// What of an item is encrypted.
#[derive(Clone, Copy, PartialEq)]
enum Carrier {
    None,
    Member(&'static str),
    /// Parts of the content.
    Content,
}

/// `COPILOT_OUTPUT_ITEM_POLICIES`: the start of an item's id, as OpenAI's
/// examples have it, and what carries the other id. A type that is not listed
/// fails, as nobody has looked yet how it is replayed.
///
/// - <https://github.com/openai/openai-openapi/blob/db3e53198a66732cfe161339ea63bf36fc0137ad/openapi.yaml#L57042-L59599>
/// - <https://github.com/openai/openai-openapi/blob/db3e53198a66732cfe161339ea63bf36fc0137ad/openapi.yaml#L68023-L68281>
/// - <https://github.com/openai/openai-openapi/blob/db3e53198a66732cfe161339ea63bf36fc0137ad/openapi.yaml#L68333-L68748>
/// - <https://github.com/openai/openai-openapi/blob/db3e53198a66732cfe161339ea63bf36fc0137ad/openapi.yaml#L74970-L75020>
const POLICIES: [(&str, &str, Carrier); 14] = [
    ("message", "msg", Carrier::None),
    ("reasoning", "rs", Carrier::Member("encrypted_content")),
    ("function_call", "fc", Carrier::None),
    ("custom_tool_call", "ctc", Carrier::None),
    ("web_search_call", "ws", Carrier::None),
    ("tool_search_call", "tsc", Carrier::None),
    ("tool_search_output", "tso", Carrier::None),
    ("program", "cm", Carrier::Member("fingerprint")),
    ("program_output", "cmo", Carrier::None),
    ("agent_message", "amsg", Carrier::Content),
    ("compaction", "cmp", Carrier::Member("encrypted_content")),
    ("shell_call", "sh", Carrier::None),
    ("shell_call_output", "sho", Carrier::None),
    ("apply_patch_call", "apc", Carrier::None),
];

struct Policy {
    kind: &'static str,
    prefix: &'static str,
    carrier: Carrier,
}

fn type_of(item: &Json) -> &str {
    item.get("type").and_then(Json::as_str).unwrap_or("undefined")
}

fn policy(item: &Json) -> Option<Policy> {
    let kind = if is_compaction_item(item) {
        "compaction"
    } else {
        type_of(item)
    };
    let (kind, prefix, carrier) = POLICIES.into_iter().find(|(own, ..)| *own == kind)?;
    Some(Policy { kind, prefix, carrier })
}

/// The encrypted texts of an item that has `carrier`.
fn carried(item: &Json, carrier: Carrier) -> Vec<&str> {
    match carrier {
        Carrier::None => Vec::new(),
        Carrier::Member(key) => item.get(key).and_then(Json::as_str).into_iter().collect(),
        Carrier::Content => {
            let content = item.get("content").and_then(Json::as_array).unwrap_or_default();
            let encrypted = content.iter().filter(|part| type_of(part) == "encrypted_content");
            let texts = encrypted.filter_map(|part| part.get("encrypted_content").and_then(Json::as_str));
            texts.collect()
        }
    }
}

/// Puts `values` where [`carried`] found the texts, in the same order.
fn carry(item: &mut JsonObject, carrier: Carrier, values: Vec<String>) {
    let mut values = values.into_iter();
    match carrier {
        Carrier::None => {}
        Carrier::Member(key) => {
            if let Some(value) = values.next() {
                item.set(key, value);
            }
        }
        Carrier::Content => {
            let content = item.get_mut("content").and_then(Json::as_array_mut);
            for part in content.into_iter().flatten() {
                let is_encrypted = type_of(part) == "encrypted_content"
                    && part
                        .get("encrypted_content")
                        .is_some_and(|text| text.as_str().is_some());
                if let Some(part) = part.as_object_mut().filter(|_| is_encrypted)
                    && let Some(value) = values.next()
                {
                    part.set("encrypted_content", value);
                }
            }
        }
    }
}

/// `restoreInputItem`. `None` if there is nothing to restore.
fn restored(item: &Json) -> Result<Option<Json>> {
    let Some(policy) = policy(item) else { return Ok(None) };
    let mut restored_id: Option<String> = None;
    let mut values = Vec::new();
    for value in carried(item, policy.carrier) {
        let Some((value, id)) = unwrap(value) else {
            values.push(value.to_owned());
            continue;
        };
        if restored_id.as_ref().is_some_and(|other| *other != id) {
            bail!("Copilot OpenAI Responses item carries conflicting upstream ids");
        }
        restored_id = Some(id);
        values.push(value);
    }
    let Some(id) = restored_id else { return Ok(None) };
    let mut item = item.as_object().cloned().unwrap_or_default();
    carry(&mut item, policy.carrier, values);
    item.set("id", id);
    Ok(Some(item.into()))
}

/// `restoreInputItemIds`: gives the items of `payload` Copilot's own ids.
pub fn restore_input(payload: &mut JsonObject) -> Result<()> {
    let input = payload.get("input").and_then(Json::as_array).unwrap_or_default();
    let mut changed = Vec::new();
    for (at, item) in input.iter().enumerate() {
        if let Some(item) = restored(item)? {
            changed.push((at, item));
        }
    }
    if changed.is_empty() {
        return Ok(());
    }
    if let Some(input) = payload.get_mut("input").and_then(Json::as_array_mut) {
        for (at, item) in changed {
            input[at] = item;
        }
    }
    Ok(())
}

struct Tracked {
    kind: &'static str,
    public_id: String,
    is_added: bool,
}

/// `StreamItemIdState`: the ids of the items of one response, by where they are
/// in its output.
#[derive(Default)]
pub struct ItemIds {
    items: HashMap<Option<u64>, Tracked>,
    /// Whether only compactions are Copilot's items, the others having been
    /// made here.
    of_compaction: bool,
}

/// `ITEM_ID_EVENT_TYPES`.
fn requires_item_id(kind: &str) -> bool {
    let Some(kind) = kind.strip_prefix("response.") else {
        return false;
    };
    matches!(
        kind,
        "content_part.added"
            | "content_part.done"
            | "reasoning_summary_part.added"
            | "reasoning_summary_part.done"
            | "reasoning_summary_text.delta"
            | "reasoning_summary_text.done"
            | "reasoning.delta"
            | "reasoning.done"
            | "reasoning_text.delta"
            | "reasoning_text.done"
            | "output_text.delta"
            | "output_text.done"
            | "output_text.annotation.added"
            | "refusal.delta"
            | "refusal.done"
            | "web_search_call.in_progress"
            | "web_search_call.searching"
            | "web_search_call.completed"
            | "image_generation_call.in_progress"
            | "image_generation_call.generating"
            | "image_generation_call.partial_image"
            | "image_generation_call.completed"
            | "code_interpreter_call_code.delta"
            | "code_interpreter_call_code.done"
            | "code_interpreter_call.in_progress"
            | "code_interpreter_call.interpreting"
            | "code_interpreter_call.completed"
            | "file_search_call.in_progress"
            | "file_search_call.searching"
            | "file_search_call.completed"
            | "mcp_call_arguments.delta"
            | "mcp_call_arguments.done"
            | "mcp_call.in_progress"
            | "mcp_call.completed"
            | "mcp_call.failed"
            | "mcp_list_tools.in_progress"
            | "mcp_list_tools.completed"
            | "mcp_list_tools.failed"
            | "function_call_arguments.delta"
            | "function_call_arguments.done"
            | "custom_tool_call_input.delta"
            | "custom_tool_call_input.done"
            | "shell_call_output_content.delta"
            | "shell_call_output_content.done"
            | "apply_patch_call_operation_diff.delta"
            | "apply_patch_call_operation_diff.done"
            | "compaction.compacting"
            | "output_item.interrupted"
    )
}

/// `NO_ITEM_ID_EVENT_TYPES`: events that may name an item, but need not.
fn may_lack_item_id(kind: &str) -> bool {
    matches!(
        kind,
        "response.shell_call_command.added" | "response.shell_call_command.delta" | "response.shell_call_command.done"
    )
}

impl ItemIds {
    pub fn of_compaction() -> Self {
        Self {
            of_compaction: true,
            ..Self::default()
        }
    }

    /// `trackObservedItem`, then `normalizeObservedItem`.
    fn observe(&mut self, index: Option<u64>, item: &Json) -> Result<(Json, &mut Tracked)> {
        let kind = type_of(item);
        let policy =
            policy(item).with_context(|| format!("Unsupported Copilot OpenAI Responses output item type '{kind}'"))?;
        let tracked = self.items.entry(index).or_insert_with(|| Tracked {
            kind: policy.kind,
            public_id: format!("{}_{}", policy.prefix, encode_hex(&rand::random::<[u8; 16]>())),
            is_added: false,
        });
        if tracked.kind != policy.kind {
            let index = shown(index);
            let before = tracked.kind;
            bail!("Copilot OpenAI Responses output_index {index} changed type from {before} to {kind}");
        }
        let mut observed = item.as_object().cloned().unwrap_or_default();
        let values = carried(item, policy.carrier);
        if !values.is_empty() {
            let id = item.get("id").and_then(Json::as_str).filter(|id| !id.is_empty());
            let id = id
                .with_context(|| format!("Copilot OpenAI Responses {kind} item has replay state but no upstream id"))?;
            let values = values.into_iter().map(|value| wrap(value, id)).collect::<Result<_>>()?;
            carry(&mut observed, policy.carrier, values);
        }
        observed.set("id", tracked.public_id.as_str());
        Ok((observed.into(), tracked))
    }

    fn is_foreign(&self, item: &Json) -> bool {
        self.of_compaction && !is_compaction_item(item)
    }

    /// `normalizeStreamEvent`, or `normalizeCompactionStreamEvent`.
    pub fn normalize(&mut self, mut event: Json) -> Result<Json> {
        let kind = type_of(&event).to_owned();
        let index = event.get("output_index").and_then(Json::as_index);
        match kind.as_str() {
            "response.output_item.added" | "response.output_item.done" => {
                let item = event.get("item").unwrap_or(&Json::Null);
                if self.is_foreign(item) {
                    return Ok(event);
                }
                let (item, tracked) = self.observe(index, item)?;
                if kind == "response.output_item.added" {
                    if tracked.is_added {
                        let index = shown(index);
                        bail!("Copilot OpenAI Responses emitted output_item.added twice for output_index {index}");
                    }
                    tracked.is_added = true;
                }
                if let Some(event) = event.as_object_mut() {
                    event.set("item", item);
                }
                return Ok(event);
            }
            "response.queued"
            | "response.created"
            | "response.in_progress"
            | "response.completed"
            | "response.incomplete"
            | "response.failed" => {
                let output = event.get("response").and_then(|response| response.get("output"));
                let output = output.and_then(Json::as_array).unwrap_or_default();
                if output.is_empty() {
                    return Ok(event);
                }
                let mut items = Vec::with_capacity(output.len());
                for (at, item) in output.iter().enumerate() {
                    items.push(if self.is_foreign(item) {
                        item.clone()
                    } else {
                        self.observe(Some(at as u64), item)?.0
                    });
                }
                let response = event.as_object_mut().and_then(|event| event.get_mut("response"));
                if let Some(response) = response.and_then(Json::as_object_mut) {
                    response.set("output", Json::array(items));
                }
                return Ok(event);
            }
            _ if self.of_compaction || kind == "error" => return Ok(event),
            _ => {}
        }
        let is_required = requires_item_id(&kind);
        let is_known = is_required || may_lack_item_id(&kind);
        if !is_known && (event.get("item").is_some() || event.get("response").is_some()) {
            bail!("Unsupported Copilot OpenAI Responses stream event type '{kind}'");
        }
        if !is_required && event.get("item_id").is_none() {
            return Ok(event);
        }
        let has_text = event.get("item_id").is_some_and(|id| id.as_str().is_some());
        let has_index = event
            .get("output_index")
            .is_some_and(|index| index.as_number().is_some());
        if !has_text && is_required {
            bail!("Copilot OpenAI Responses event '{kind}' is missing item_id");
        }
        if !is_required && !(has_text && has_index) {
            bail!("Copilot OpenAI Responses event '{kind}' carries an invalid item_id extension");
        }
        if !has_index {
            bail!("Copilot OpenAI Responses event '{kind}' carries item_id without output_index");
        }
        let tracked = self.items.get(&index).with_context(|| {
            let index = event.get("output_index").and_then(|index| index.stringify().ok());
            let index = index.unwrap_or_default();
            format!("Copilot OpenAI Responses event references output_index {index} before output_item.added")
        })?;
        if let Some(event) = event.as_object_mut() {
            event.set("item_id", tracked.public_id.as_str());
        }
        Ok(event)
    }
}

fn shown(index: Option<u64>) -> String {
    index.map_or_else(|| "undefined".to_owned(), |index| index.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn carries_ids_behind_values() {
        for value in ["", "aGVsbG8=", "-_-_", "not base64", "ünï\u{1f600}"] {
            let wrapped = wrap(value, "rs_1").unwrap();
            assert_eq!(unwrap(&wrapped), Some((value.to_owned(), "rs_1".to_owned())), "{value}");
            assert_eq!(unwrap(value), None);
        }
    }

    #[test]
    fn names_an_item_once() {
        let mut ids = ItemIds::default();
        let item = json!({ "type": "reasoning", "id": "a", "encrypted_content": "x" });
        let added = json!({ "type": "response.output_item.added", "output_index": 0_u64, "item": item.clone() });
        let added = ids.normalize(added).unwrap();
        let delta = json!({ "type": "response.reasoning_text.delta", "output_index": 0_u64, "item_id": "b" });
        let delta = ids.normalize(delta).unwrap();
        let item = added.get("item").unwrap();
        assert_eq!(item.get("id"), delta.get("item_id"));
        let mut payload = JsonObject::new();
        payload.set("input", Json::array(vec![item.clone()]));
        restore_input(&mut payload).unwrap();
        let restored = &payload["input"].as_array().unwrap()[0];
        assert_eq!(restored.get("id").and_then(Json::as_str), Some("a"));
        assert_eq!(restored.get("encrypted_content").and_then(Json::as_str), Some("x"));
    }
}
