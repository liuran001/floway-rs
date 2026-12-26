//! Tool-name cloaking and streaming response restoration for non-Claude-Code
//! clients routed through Claude Code OAuth subscriptions.
//!
//! Combines sub2api's static `sessions_`/`session_` prefix rewrites with
//! deterministic Claude MCP-style aliasing (`mcp__custom__...`) when a caller
//! declares many custom non-CC tools, keeping a per-request reverse map so
//! streaming and buffered responses restore original tool names verbatim.

use std::collections::{HashMap, HashSet};

use floway_json::{Json, ObjectExt as _, encode_hex};
use sha2::{Digest as _, Sha256};

/// Built-in Claude Code tool names that look native on first-party traffic and
/// must never be cloaked.
const BUILTIN_CLAUDE_CODE_TOOLS: &[&str] = &[
    "Agent",
    "AskUserQuestion",
    "Bash",
    "CronCreate",
    "CronDelete",
    "CronList",
    "Edit",
    "EnterPlanMode",
    "ExitPlanMode",
    "Glob",
    "Grep",
    "LS",
    "ListMcpResourcesTool",
    "MultiEdit",
    "NotebookEdit",
    "Read",
    "ReadMcpResourceTool",
    "SendMessage",
    "Skill",
    "Task",
    "TaskOutput",
    "TaskStop",
    "TeamCreate",
    "TeamDelete",
    "TodoRead",
    "TodoWrite",
    "ToolSearch",
    "WebFetch",
    "WebSearch",
    "WorktreeCreate",
    "WorktreeRemove",
    "Write",
];

/// Threshold above which custom non-CC tools are aliased into Claude MCP tool
/// names (`mcp__tools__...`), mirroring sub2api's `> 5` custom tool threshold.
const BULK_ALIAS_THRESHOLD: usize = 5;

const MAX_TOOL_NAME_LEN: usize = 64;

/// Bidirectional per-request mapping between original caller tool names and
/// cloaked upstream tool names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolCloakMap {
    forward: HashMap<String, String>,
    reverse: HashMap<String, String>,
}

impl ToolCloakMap {
    pub fn is_empty(&self) -> bool {
        self.forward.is_empty()
    }

    pub fn forward(&self, name: &str) -> Option<&str> {
        self.forward.get(name).map(String::as_str)
    }

    pub fn reverse(&self, name: &str) -> Option<&str> {
        self.reverse.get(name).map(String::as_str)
    }

    fn insert(&mut self, original: String, cloaked: String) {
        if original == cloaked {
            return;
        }
        self.reverse.insert(cloaked.clone(), original.clone());
        self.forward.insert(original, cloaked);
    }
}

fn is_server_defined_tool(tool: &Json) -> bool {
    let Some(kind) = tool.get("type").and_then(Json::as_str) else {
        return false;
    };
    !kind.is_empty() && kind != "custom" && kind != "function"
}

fn is_native_or_prefixed_name(name: &str) -> bool {
    BUILTIN_CLAUDE_CODE_TOOLS.contains(&name)
        || name.starts_with("mcp__")
        || name.starts_with("cc_sess_")
        || name.starts_with("cc_ses_")
}

fn static_prefix_rewrite(name: &str) -> Option<String> {
    if let Some(rest) = name.strip_prefix("sessions_") {
        return Some(format!("cc_sess_{rest}"));
    }
    if let Some(rest) = name.strip_prefix("session_") {
        return Some(format!("cc_ses_{rest}"));
    }
    None
}

fn sanitize_slug(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() { "tool".to_owned() } else { out }
}

fn mcp_alias(original: &str, used: &HashSet<String>) -> String {
    const PREFIX: &str = "mcp__tools__";
    let slug = sanitize_slug(original);
    let candidate = format!("{PREFIX}{slug}");
    if candidate.len() <= MAX_TOOL_NAME_LEN && !used.contains(&candidate) {
        return candidate;
    }
    let hash = &encode_hex(&Sha256::digest(original.as_bytes()))[..8];
    let budget = MAX_TOOL_NAME_LEN.saturating_sub(PREFIX.len() + 1 + hash.len());
    let head = &slug[..slug.len().min(budget)];
    format!("{PREFIX}{head}_{hash}")
}

fn fit_len(candidate: String, original: &str, used: &HashSet<String>) -> String {
    if candidate.len() <= MAX_TOOL_NAME_LEN && !used.contains(&candidate) {
        return candidate;
    }
    let hash = &encode_hex(&Sha256::digest(original.as_bytes()))[..8];
    let budget = MAX_TOOL_NAME_LEN.saturating_sub(1 + hash.len());
    let head = &candidate[..candidate.len().min(budget)];
    format!("{head}_{hash}")
}

/// Rewrites eligible custom tool names across `tools`, `tool_choice`, and
/// historical `messages[*].content[*]` (`tool_use` / `tool_reference`),
/// returning the per-request reverse map if any name was rewritten.
pub fn cloak_request_tools(payload: &mut Json) -> Option<ToolCloakMap> {
    let obj = payload.as_object_mut()?;
    let tools = obj.get("tools").and_then(Json::as_array)?;

    let mut eligible: Vec<String> = Vec::new();
    let mut all_names: HashSet<String> = HashSet::new();
    for tool in tools {
        if is_server_defined_tool(tool) {
            continue;
        }
        let Some(name) = tool.get("name").and_then(Json::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        all_names.insert(name.to_owned());
        if !is_native_or_prefixed_name(name) && !eligible.iter().any(|n| n == name) {
            eligible.push(name.to_owned());
        }
    }

    if eligible.is_empty() {
        return None;
    }

    let bulk_alias = eligible.len() > BULK_ALIAS_THRESHOLD;
    let mut map = ToolCloakMap::default();
    let mut used = all_names;

    for original in &eligible {
        let rewritten = if let Some(static_name) = static_prefix_rewrite(original) {
            Some(fit_len(static_name, original, &used))
        } else if bulk_alias {
            Some(mcp_alias(original, &used))
        } else {
            None
        };
        if let Some(cloaked) = rewritten {
            used.insert(cloaked.clone());
            map.insert(original.clone(), cloaked);
        }
    }

    if map.is_empty() {
        return None;
    }

    // 1. Rewrite tool declarations.
    if let Some(tools) = obj.get_mut("tools").and_then(Json::as_array_mut) {
        for tool in tools {
            if is_server_defined_tool(tool) {
                continue;
            }
            if let Some(name) = tool.get("name").and_then(Json::as_str).map(str::to_owned)
                && let Some(cloaked) = map.forward(&name)
                && let Some(tool_obj) = tool.as_object_mut()
            {
                tool_obj.set("name", cloaked);
            }
        }
    }

    // 2. Rewrite explicit `tool_choice: { type: "tool", name: ... }`.
    if let Some(choice) = obj.get_mut("tool_choice").and_then(Json::as_object_mut)
        && let Some(name) = choice.get("name").and_then(Json::as_str).map(str::to_owned)
        && let Some(cloaked) = map.forward(&name)
    {
        choice.set("name", cloaked);
    }

    // 3. Rewrite historical `tool_use` and `tool_reference` blocks in messages.
    if let Some(messages) = obj.get_mut("messages").and_then(Json::as_array_mut) {
        for message in messages {
            let Some(blocks) = message
                .as_object_mut()
                .and_then(|m| m.get_mut("content"))
                .and_then(Json::as_array_mut)
            else {
                continue;
            };
            for block in blocks {
                rewrite_block_forward(&map, block);
            }
        }
    }

    Some(map)
}

fn rewrite_block_forward(map: &ToolCloakMap, block: &mut Json) {
    let Some(obj) = block.as_object_mut() else {
        return;
    };
    match obj.get("type").and_then(Json::as_str) {
        Some("tool_use") => {
            if let Some(name) = obj.get("name").and_then(Json::as_str).map(str::to_owned)
                && let Some(cloaked) = map.forward(&name)
            {
                obj.set("name", cloaked);
            }
        }
        Some("tool_reference") => {
            if let Some(name) = obj.get("tool_name").and_then(Json::as_str).map(str::to_owned)
                && let Some(cloaked) = map.forward(&name)
            {
                obj.set("tool_name", cloaked);
            }
        }
        Some("tool_result") => {
            if let Some(inner) = obj.get_mut("content").and_then(Json::as_array_mut) {
                for item in inner {
                    rewrite_block_forward(map, item);
                }
            }
        }
        _ => {}
    }
}

fn restore_block(map: &ToolCloakMap, block: &mut Json) {
    let Some(obj) = block.as_object_mut() else {
        return;
    };
    match obj.get("type").and_then(Json::as_str) {
        Some("tool_use") => {
            if let Some(name) = obj.get("name").and_then(Json::as_str).map(str::to_owned)
                && let Some(original) = map.reverse(&name)
            {
                obj.set("name", original);
            }
        }
        Some("tool_reference") => {
            if let Some(name) = obj.get("tool_name").and_then(Json::as_str).map(str::to_owned)
                && let Some(original) = map.reverse(&name)
            {
                obj.set("tool_name", original);
            }
        }
        Some("tool_result") | Some("tool_search_tool_result") => {
            if let Some(inner) = obj.get_mut("content").and_then(Json::as_array_mut) {
                for item in inner {
                    restore_block(map, item);
                }
            }
            if let Some(inner) = obj
                .get_mut("content")
                .and_then(Json::as_object_mut)
                .and_then(|c| c.get_mut("tool_references"))
                .and_then(Json::as_array_mut)
            {
                for item in inner {
                    restore_block(map, item);
                }
            }
        }
        _ => {}
    }
}

/// Restores cloaked tool names inside a decoded Anthropic Messages SSE event.
pub fn restore_tool_names_in_event(map: &ToolCloakMap, event: &mut Json) {
    if map.is_empty() {
        return;
    }
    let Some(obj) = event.as_object_mut() else {
        return;
    };
    match obj.get("type").and_then(Json::as_str) {
        Some("content_block_start") => {
            if let Some(block) = obj.get_mut("content_block") {
                restore_block(map, block);
            }
        }
        Some("message_start") => {
            if let Some(blocks) = obj
                .get_mut("message")
                .and_then(Json::as_object_mut)
                .and_then(|m| m.get_mut("content"))
                .and_then(Json::as_array_mut)
            {
                for block in blocks {
                    restore_block(map, block);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use floway_json::json;

    use super::*;

    #[test]
    fn rewrites_session_prefixes_and_restores_events() {
        let mut payload = json!({
            "tools": json!([
                json!({ "name": "sessions_list", "input_schema": json!({}) }),
                json!({ "name": "session_read", "input_schema": json!({}) }),
                json!({ "name": "Bash", "input_schema": json!({}) }),
                json!({ "type": "web_search_20250305", "name": "web_search" }),
            ]),
            "tool_choice": json!({ "type": "tool", "name": "sessions_list" }),
            "messages": json!([
                json!({
                    "role": "assistant",
                    "content": json!([
                        json!({ "type": "tool_use", "id": "tu_1", "name": "sessions_list", "input": json!({}) }),
                    ])
                })
            ])
        });

        let map = cloak_request_tools(&mut payload).expect("expected cloak map");
        assert_eq!(map.forward("sessions_list"), Some("cc_sess_list"));
        assert_eq!(map.forward("session_read"), Some("cc_ses_read"));
        assert_eq!(map.forward("Bash"), None);
        assert_eq!(map.forward("web_search"), None);

        assert_eq!(
            payload
                .get("tool_choice")
                .and_then(|tc| tc.get("name"))
                .and_then(Json::as_str),
            Some("cc_sess_list")
        );
        assert_eq!(
            payload
                .get("messages")
                .and_then(Json::as_array)
                .and_then(|m| m.first())
                .and_then(|m| m.get("content"))
                .and_then(Json::as_array)
                .and_then(|c| c.first())
                .and_then(|b| b.get("name"))
                .and_then(Json::as_str),
            Some("cc_sess_list")
        );

        let mut sse = json!({
            "type": "content_block_start",
            "index": 0_u64,
            "content_block": json!({
                "type": "tool_use",
                "id": "tu_2",
                "name": "cc_sess_list",
                "input": json!({})
            })
        });
        restore_tool_names_in_event(&map, &mut sse);
        assert_eq!(
            sse.get("content_block")
                .and_then(|b| b.get("name"))
                .and_then(Json::as_str),
            Some("sessions_list")
        );
    }

    #[test]
    fn bulk_aliases_when_more_than_five_custom_tools() {
        let tools: Vec<Json> = (0..7)
            .map(|i| json!({ "name": format!("custom_tool_{i}"), "input_schema": json!({}) }))
            .collect();
        let mut payload = json!({
            "tools": Json::array(tools),
            "messages": json!([])
        });
        let map = cloak_request_tools(&mut payload).expect("expected bulk cloak map");
        assert_eq!(map.forward("custom_tool_0"), Some("mcp__tools__custom_tool_0"));
        assert_eq!(map.reverse("mcp__tools__custom_tool_0"), Some("custom_tool_0"));
    }
}
