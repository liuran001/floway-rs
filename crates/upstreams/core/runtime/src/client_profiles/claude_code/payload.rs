//! Payload-level wire normalization for Anthropic Messages requests under the
//! Claude Code profile:
//!
//! - Native Claude Code top-level JSON key ordering (`order_top_level_keys`,
//!   matching CLIProxyAPI `#9360` / `18107b3`).
//! - Stripping cross-provider `tool_use.signature` fields (such as Gemini /
//!   Antigravity `thoughtSignature` carry-overs) that Anthropic rejects with
//!   HTTP 400 (`strip_tool_use_signatures`, matching sub2api PR `#9832`).

use floway_json::Json;

const RANK_OTHER: u16 = 100;
const RANK_TAIL: u16 = 200;

/// Maps top-level Anthropic Messages keys to native Claude Code wire order:
/// `model, messages, system, tools, metadata, max_tokens, thinking,
/// context_management, output_config, [other keys...], diagnostics, stream`.
fn canonical_top_level_key_rank(key: &str) -> u16 {
    match key {
        "model" => 1,
        "messages" => 2,
        "system" => 3,
        "tools" => 4,
        "metadata" => 5,
        "max_tokens" => 6,
        "thinking" => 7,
        "context_management" => 8,
        "output_config" => 9,
        "diagnostics" => RANK_TAIL,
        "stream" => RANK_TAIL + 1,
        _ => RANK_OTHER,
    }
}

/// Reorders top-level keys of a JSON object into native Claude Code wire order
/// without modifying values, `LazyText`, raw numbers, or absent keys.
/// Non-canonical keys preserve their relative order between `output_config`
/// and `diagnostics`. Already-ordered or non-object payloads are untouched.
pub fn order_top_level_keys(payload: &mut Json) {
    let Some(obj) = payload.as_object() else {
        return;
    };
    if obj.len() <= 1 {
        return;
    }
    let already_ordered = obj.keys().map(|k| canonical_top_level_key_rank(k)).is_sorted();
    if already_ordered {
        return;
    }
    let Some(obj) = payload.as_object_mut() else {
        return;
    };
    let mut entries: Vec<(String, Json)> = obj.drain(..).collect();
    entries.sort_by_key(|(key, _)| canonical_top_level_key_rank(key));
    obj.extend(entries);
}

fn has_tool_use_signature(payload: &Json) -> bool {
    let Some(messages) = payload.get("messages").and_then(Json::as_array) else {
        return false;
    };
    messages.iter().any(|message| {
        message.get("content").and_then(Json::as_array).is_some_and(|blocks| {
            blocks.iter().any(|block| {
                block.as_object().is_some_and(|obj| {
                    obj.get("type").and_then(Json::as_str) == Some("tool_use") && obj.contains_key("signature")
                })
            })
        })
    })
}

/// Removes the `signature` field from every `tool_use` content block under
/// `messages[*].content[*]`, returning `true` if any key was removed.
///
/// Leaves `thinking` block signatures and any `signature` property nested
/// inside `tool_use.input` untouched. Performs a read-only scan first so
/// requests without `tool_use.signature` avoid cloning `Arc`-shared trees.
pub fn strip_tool_use_signatures(payload: &mut Json) -> bool {
    if !has_tool_use_signature(payload) {
        return false;
    }
    let Some(messages) = payload
        .as_object_mut()
        .and_then(|obj| obj.get_mut("messages"))
        .and_then(Json::as_array_mut)
    else {
        return false;
    };
    let mut stripped = false;
    for message in messages {
        let Some(blocks) = message
            .as_object_mut()
            .and_then(|m| m.get_mut("content"))
            .and_then(Json::as_array_mut)
        else {
            continue;
        };
        for block in blocks {
            if let Some(obj) = block.as_object_mut()
                && obj.get("type").and_then(Json::as_str) == Some("tool_use")
                && obj.shift_remove("signature").is_some()
            {
                stripped = true;
            }
        }
    }
    stripped
}

#[cfg(test)]
mod tests {
    use floway_json::{json, parse};

    use super::*;

    fn top_keys(payload: &Json) -> Vec<String> {
        payload.as_object().unwrap().keys().cloned().collect()
    }

    #[test]
    fn orders_full_native_key_set_into_claude_code_order() {
        let mut payload = parse(
            r#"{"stream":true,"diagnostics":{"previous_message_id":null},"output_config":{"effort":"low"},"context_management":{"edits":[]},"thinking":{"type":"adaptive"},"max_tokens":64,"metadata":{"user_id":"u"},"tools":[],"system":[{"type":"text","text":"s"}],"messages":[{"role":"user","content":"hi"}],"model":"claude-sonnet-5-5"}"#,
        )
        .unwrap();
        order_top_level_keys(&mut payload);
        assert_eq!(
            top_keys(&payload),
            vec![
                "model",
                "messages",
                "system",
                "tools",
                "metadata",
                "max_tokens",
                "thinking",
                "context_management",
                "output_config",
                "diagnostics",
                "stream",
            ]
        );
    }

    #[test]
    fn skips_absent_keys_and_preserves_relative_order_of_extra_keys() {
        let mut payload = parse(
            r#"{"model":"m","stream":true,"\"q":1,"stop_sequences":["END"],"temperature":1,"custom_marker":"kept","max_tokens":64,"messages":[],"diagnostics":{"previous_message_id":null},"system":[],"metadata":{}}"#,
        )
        .unwrap();
        order_top_level_keys(&mut payload);
        assert_eq!(
            top_keys(&payload),
            vec![
                "model",
                "messages",
                "system",
                "metadata",
                "max_tokens",
                "\"q",
                "stop_sequences",
                "temperature",
                "custom_marker",
                "diagnostics",
                "stream",
            ]
        );
        assert_eq!(payload.get("\"q").and_then(Json::as_f64), Some(1.0));
        assert_eq!(payload.get("custom_marker").and_then(Json::as_str), Some("kept"));
    }

    #[test]
    fn already_ordered_payload_is_byte_identical_noop() {
        let raw = r#"{"model":"m","messages":[],"system":[{"type":"text","text":"<tag> & ok"}],"tools":[],"metadata":{},"max_tokens":64,"diagnostics":{"previous_message_id":null},"stream":true}"#;
        let mut payload = parse(raw).unwrap();
        order_top_level_keys(&mut payload);
        assert_eq!(payload.stringify().unwrap(), raw);
    }

    #[test]
    fn strips_tool_use_signatures_including_empty_null_and_escaped_keys() {
        let raw = concat!(
            r#"{"model":"claude-sonnet-4-6","messages":["#,
            r#"{"role":"user","content":"list files"},"#,
            r#"{"role":"assistant","content":["#,
            r#"{"type":"thinking","thinking":"hmm","signature":"keep-thinking-sig"},"#,
            r#"{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"n":12345678901234567890,"signature":"input"},"signature":"CiQBtoolsig"},"#,
            r#"{"signature":"","type":"tool_use","id":"toolu_2","name":"Bash","input":{}},"#,
            r#"{"type":"tool_use","id":"toolu_3","signature":null,"name":"Bash","input":{}},"#,
            r#"{"type":"tool_use","id":"toolu_4","\u0073ignature":"CiQBescaped","name":"Bash","input":{}}"#,
            r#"]}]}"#,
        );
        let mut payload = parse(raw).unwrap();
        assert!(strip_tool_use_signatures(&mut payload));

        let serialized = payload.stringify().unwrap();
        let blocks = payload.get("messages").and_then(Json::as_array).unwrap()[1]
            .get("content")
            .and_then(Json::as_array)
            .unwrap();
        assert_eq!(
            blocks[0].get("signature").and_then(Json::as_str),
            Some("keep-thinking-sig")
        );
        for (idx, block) in blocks.iter().enumerate().skip(1) {
            assert!(
                block.get("signature").is_none(),
                "tool_use[{idx}] must not carry signature: {serialized}"
            );
        }
        assert_eq!(
            blocks[1]
                .get("input")
                .and_then(|i| i.get("signature"))
                .and_then(Json::as_str),
            Some("input")
        );
        assert!(serialized.contains("12345678901234567890"), "{serialized}");

        // Second pass is a no-op.
        assert!(!strip_tool_use_signatures(&mut payload));
    }

    #[test]
    fn clean_payload_is_untouched_by_strip_tool_use_signatures() {
        let mut payload = json!({
            "messages": json!([
                json!({
                    "role": "assistant",
                    "content": json!([
                        json!({ "type": "thinking", "thinking": "x", "signature": "sig" }),
                        json!({ "type": "tool_use", "id": "t1", "name": "Read", "input": json!({ "signature": "val" }) }),
                    ])
                })
            ])
        });
        assert!(!strip_tool_use_signatures(&mut payload));
    }
}
