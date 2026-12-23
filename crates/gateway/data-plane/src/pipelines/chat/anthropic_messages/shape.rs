//! What a request becomes for one upstream. Port of
//! `anthropic-messages/lib/shape.ts` and of the `shape-request` stage. See
//! [the other protocol](super::super::openai_chat_completions) for what
//! belongs here.

use floway_gateway_catalog::GatewayModelCandidate;
use floway_json::{Json, JsonObject, ObjectExt, json, string};
use floway_upstream_shared::options::{InlineSystem, InstructionRole, UpstreamOptionValues};

use crate::pipelines::chat::alias_rules::apply_to_anthropic_messages;

const BILLING_HEADER: &str = "x-anthropic-billing-header";
/// <https://github.com/decolua/9router/issues/4739>
const CLAUDE_CODE_BETA: &str = "claude-code-20250219";

/// How long the hash is that `text` starts with: `/cch=[0-9a-f]{5,};?/i`.
fn billing_hash(text: &str) -> Option<usize> {
    const NAME: &str = "cch=";
    let rest = text.get(..NAME.len()).filter(|name| name.eq_ignore_ascii_case(NAME));
    let digits = text[rest?.len()..].bytes().take_while(u8::is_ascii_hexdigit).count();
    let end = NAME.len() + digits;
    (digits >= 5).then(|| end + usize::from(text[end..].starts_with(';')))
}

/// `stripBillingText`.
fn strip_billing(text: &str) -> String {
    let mut lines = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(BILLING_HEADER) {
        lines.push_str(&rest[..at]);
        rest = &rest[at..];
        rest = &rest[rest.find('\n').unwrap_or(rest.len())..];
    }
    lines.push_str(rest);

    let mut stripped = String::with_capacity(lines.len());
    let mut rest = lines.as_str();
    while let Some(next) = rest.chars().next() {
        if let Some(length) = billing_hash(rest) {
            rest = &rest[length..];
        } else {
            stripped.push(next);
            rest = &rest[next.len_utf8()..];
        }
    }
    string::trim(&stripped).to_owned()
}

/// `stripBillingAttributionFromPayload`.
pub fn strip_billing_attribution(
    payload: &mut JsonObject,
    anthropic_beta: &mut Vec<String>,
    options: &UpstreamOptionValues,
) {
    if !options.anthropic_messages_strip_billing_attribution {
        return;
    }
    anthropic_beta.retain(|beta| beta != CLAUDE_CODE_BETA);
    let system = payload.get("system");
    let stripped = if let Some(text) = system.and_then(Json::as_str) {
        let text = strip_billing(text);
        (!text.is_empty()).then(|| Json::from(text))
    } else if let Some(blocks) = system.and_then(Json::as_array) {
        let blocks = blocks.iter().filter_map(|block| {
            let mut block = block.clone();
            if let Some(text) = block.get("text").and_then(Json::as_str) {
                let text = strip_billing(text);
                block.as_object_mut()?.set("text", text);
            }
            let is_kept = block.get("text")?.as_text().is_some_and(|text| !text.is_empty());
            is_kept.then_some(block)
        });
        let blocks: Vec<_> = blocks.collect();
        (!blocks.is_empty()).then(|| Json::from(blocks))
    } else {
        return;
    };
    payload.shift_remove("system");
    if let Some(system) = stripped {
        payload.set("system", system);
    }
}

const SERVER_TOOL_RESULTS: [&str; 7] = [
    "advisor_tool_result",
    "bash_code_execution_tool_result",
    "code_execution_tool_result",
    "text_editor_code_execution_tool_result",
    "tool_search_tool_result",
    "web_fetch_tool_result",
    "web_search_tool_result",
];

fn role(message: &Json) -> Option<&str> {
    message.get("role").and_then(Json::as_str)
}

fn content(message: &Json) -> Option<&[Json]> {
    message.get("content").and_then(Json::as_array)
}

fn is_system(message: &Json) -> bool {
    role(message) == Some("system")
}

/// A system message that only has directives may stand anywhere.
fn has_content(message: &Json) -> bool {
    let is_directive = content(message).is_some_and(<[Json]>::is_empty)
        && message.get("output_config").is_some_and(|config| !config.is_null());
    !is_directive
}

fn ends_with_server_tool_result(message: &Json) -> bool {
    let last = content(message).and_then(<[Json]>::last);
    let kind = last.and_then(|block| block.get("type")?.as_str());
    role(message) == Some("assistant") && kind.is_some_and(|kind| SERVER_TOOL_RESULTS.contains(&kind))
}

/// `disallowedContentSystemMessageIndexes`.
/// <https://platform.claude.com/docs/en/build-with-claude/mid-conversation-system-messages#limitations>
fn disallowed_system_messages(messages: &[Json]) -> Vec<usize> {
    let mut disallowed = Vec::new();
    let mut start = 0;
    for group in messages.chunk_by(|left, right| is_system(left) == is_system(right)) {
        let end = start + group.len();
        if is_system(&group[0]) {
            let previous = start.checked_sub(1).map(|at| &messages[at]);
            let follows =
                previous.is_some_and(|message| role(message) == Some("user") || ends_with_server_tool_result(message));
            let precedes = messages.get(end).is_none_or(|next| role(next) == Some("assistant"));
            if !(follows && precedes) {
                let group = group.iter().enumerate().filter(|(_, message)| has_content(message));
                disallowed.extend(group.map(|(at, _)| start + at));
            }
        }
        start = end;
    }
    disallowed
}

/// `applyAnthropicRoleCompatibility`.
fn fit_roles(payload: &mut JsonObject, options: &UpstreamOptionValues) {
    if options.instruction_role == InstructionRole::User {
        return instructions_to_user(payload);
    }
    let messages = payload.get("messages").and_then(Json::as_array).unwrap_or_default();
    let rewritten = match options.inline_system {
        InlineSystem::Keep => return,
        InlineSystem::RewriteDisallowed => disallowed_system_messages(messages),
        InlineSystem::RewriteAll => (0..messages.len()).filter(|at| is_system(&messages[*at])).collect(),
    };
    if rewritten.is_empty() {
        return;
    }
    let messages = payload.get_mut("messages").and_then(Json::as_array_mut);
    for (at, message) in messages.into_iter().flatten().enumerate() {
        if rewritten.contains(&at) {
            to_user(message);
        }
    }
}

fn to_user(message: &mut Json) {
    *message = json!({ "role": "user", "content"?: message.get("content") });
}

/// The `user` instruction role of [`fit_roles`]. The system prompt is stated
/// as empty where the upstream could put in its own.
fn instructions_to_user(payload: &mut JsonObject) {
    let system = payload.get("system").filter(|system| match system.as_array() {
        Some(blocks) => !blocks.is_empty(),
        None => system.as_text().is_some_and(|text| !text.is_empty()),
    });
    let system = system.cloned();
    let Some(messages) = payload.get_mut("messages").and_then(Json::as_array_mut) else {
        return;
    };
    let starts_with_user = messages.first().is_some_and(|message| role(message) == Some("user"));
    messages
        .iter_mut()
        .filter(|message| is_system(message))
        .for_each(to_user);
    let needs_empty = system.is_some() || !starts_with_user;
    if let Some(system) = system {
        messages.insert(0, json!({ "role": "user", "content": system }));
    }
    if needs_empty {
        payload.set("system", "");
    }
}

/// `shapeAnthropicMessagesRequestStage`.
pub fn shape_request(payload: &mut JsonObject, candidate: &GatewayModelCandidate) {
    let options = &candidate.model.options;
    let tools = payload.get("tools").and_then(Json::as_array);
    if options.empty_tools_tool_choice_none && tools.is_some_and(<[Json]>::is_empty) {
        payload.set("tool_choice", json!({ "type": "none" }));
    }
    fit_roles(payload, options);
    if let Some(rules) = &candidate.rules {
        apply_to_anthropic_messages(payload, rules);
    }
}
