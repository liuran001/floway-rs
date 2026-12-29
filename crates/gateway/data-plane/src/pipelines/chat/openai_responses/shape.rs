//! What a request becomes for one upstream. Port of
//! `openai-responses/lib/{shape,items}.ts` and of the `shape-request` stage.
//!
//! Only what the model's options and an alias's rules say belongs here. What a
//! client asked for is settled before, and the quirks of an upstream's wire
//! belong to its package. The other chat protocols draw the same line.

use std::collections::HashSet;

use floway_gateway_catalog::GatewayModelCandidate;
use floway_json::{Json, JsonObject, ObjectExt, json};
use floway_protocols::openai_responses::tool_entries;
use floway_upstream_runtime::ops::ResponsesAction;
use floway_upstream_shared::options::{
    InlineSystem, InstructionRole, ResponsesStore, UpstreamOptionValues, VendorDialect,
};

use super::{input, input_mut, kind, text};
use crate::pipelines::chat::alias_rules::apply_to_openai_responses;

pub fn shape_request(payload: &mut JsonObject, candidate: &GatewayModelCandidate, action: ResponsesAction) {
    let options = &candidate.model.options;
    state_assistant_text(payload);
    let has_no_tools = payload
        .get("tools")
        .and_then(Json::as_array)
        .is_some_and(<[Json]>::is_empty);
    if options.empty_tools_tool_choice_none && has_no_tools && tool_entries(payload).next().is_none() {
        payload.set("tool_choice", "none");
    }
    if options.strip_prompt_cache_key {
        payload.shift_remove("prompt_cache_key");
    }
    if let Some(rules) = &candidate.rules {
        apply_to_openai_responses(payload, rules);
    }
    if options.openai_responses_null_unresolved_function_call_namespace {
        null_unresolved_namespaces(payload);
    }
    fit_roles(payload, options);
    fit_dialect(payload, options.vendor_dialect);
    match action {
        ResponsesAction::Compact => {
            payload.shift_remove("store");
            payload.shift_remove("stream");
        }
        ResponsesAction::Generate => {
            if options.openai_responses_store == ResponsesStore::ForceFalse {
                payload.set("store", false);
            }
        }
    }
}

/// `normalizeOpenAIResponsesVendorQwen`. DeepSeek reads `reasoning` on this
/// protocol, unlike on Chat Completions.
/// <https://api-docs.deepseek.com/zh-cn/guides/thinking_mode>
fn fit_dialect(payload: &mut JsonObject, dialect: VendorDialect) {
    let effort = payload.get("reasoning").and_then(|reasoning| reasoning.get("effort"));
    // https://www.alibabacloud.com/help/en/model-studio/deep-thinking
    if dialect == VendorDialect::Qwen && effort.and_then(Json::as_str) == Some("none") {
        payload.shift_remove("reasoning");
        payload.set("enable_thinking", false);
    }
}

/// `normalizeAssistantInputText`. Some upstreams (Copilot's translation of
/// compactions and Azure's own) give assistant messages whose parts are
/// `input_text` instead of `output_text`, and then refuse these as input.
fn state_assistant_text(payload: &mut JsonObject) {
    let is_misstated = |part: &Json| kind(part) == "input_text";
    let has_misstated = |item: &Json| {
        let parts = item.get("content").and_then(Json::as_array).unwrap_or_default();
        kind(item) == "message" && text(item, "role") == Some("assistant") && parts.iter().any(is_misstated)
    };
    if !input(payload).iter().any(has_misstated) {
        return;
    }
    for item in input_mut(payload).iter_mut().filter(|item| has_misstated(item)) {
        let parts = item.as_object_mut().and_then(|item| item.get_mut("content"));
        for part in parts.and_then(Json::as_array_mut).into_iter().flatten() {
            if is_misstated(part)
                && let Some(part) = part.as_object_mut()
            {
                part.set("type", "output_text");
            }
        }
    }
}

/// `nullOpenAIResponsesUnresolvedFunctionCallNamespace`. An upstream may
/// refuse a bare `function_call` whose name only appears in namespaces loaded
/// before. An explicit `namespace: null` keeps it.
/// <https://github.com/github/copilot-cli/issues/5400>
fn null_unresolved_namespaces(payload: &mut JsonObject) {
    let list = |value: &'_ Json, name: &str| value.get(name).and_then(Json::as_array).unwrap_or_default().to_vec();
    let is_callable = |tool: &Json| matches!(kind(tool), "function" | "custom");
    let name = |tool: &Json| text(tool, "name").map(str::to_owned);

    let own = payload.get("tools").and_then(Json::as_array).unwrap_or_default();
    let mut own: HashSet<String> = own.iter().filter(|tool| is_callable(tool)).filter_map(name).collect();
    let mut namespaced = HashSet::new();
    let mut unresolved = Vec::new();
    for (index, item) in input(payload).iter().enumerate() {
        match kind(item) {
            "additional_tools" | "tool_search_output" => {
                for tool in list(item, "tools") {
                    if is_callable(&tool) {
                        own.extend(name(&tool));
                    } else if kind(&tool) == "namespace" {
                        namespaced.extend(list(&tool, "tools").iter().filter_map(name));
                    }
                }
            }
            "function_call"
                if item.get("namespace").is_none()
                    && text(item, "name").is_some_and(|name| namespaced.contains(name) && !own.contains(name)) =>
            {
                unresolved.push(index);
            }
            _ => {}
        }
    }
    if unresolved.is_empty() {
        return;
    }
    let items = input_mut(payload);
    for index in unresolved {
        if let Some(item) = items[index].as_object_mut() {
            item.set("namespace", Json::Null);
        }
    }
}

/// The `user` role of [`fit_roles`]. The instructions are stated as empty
/// where the upstream could put in its own.
fn instructions_to_user(payload: &mut JsonObject) {
    let stated = payload.get("instructions").and_then(Json::as_text);
    let instructions = stated.filter(|text| !text.is_empty()).cloned();
    let starts_with_user = input(payload)
        .first()
        .is_some_and(|item| kind(item) == "message" && text(item, "role") == Some("user"));
    let is_instruction =
        |item: &Json| kind(item) == "message" && matches!(text(item, "role"), Some("system" | "developer"));
    if input(payload).iter().any(is_instruction) {
        for item in input_mut(payload).iter_mut().filter(|item| is_instruction(item)) {
            if let Some(item) = item.as_object_mut() {
                item.set("role", "user");
            }
        }
    }
    if instructions.is_some() || !starts_with_user {
        payload.set("instructions", "");
    }
    if let Some(instructions) = instructions {
        let message = json!({ "type": "message", "role": "user", "content": instructions });
        input_mut(payload).insert(0, message);
    }
}

/// `applyOpenAIResponsesRoleCompatibility`.
fn fit_roles(payload: &mut JsonObject, options: &UpstreamOptionValues) {
    let rewrites_later_system = options.inline_system == InlineSystem::RewriteAll;
    if options.instruction_role == InstructionRole::Preserve && !rewrites_later_system {
        return;
    }
    if options.instruction_role == InstructionRole::User {
        return instructions_to_user(payload);
    }
    let mut is_leading = true;
    let mut changes = Vec::new();
    for (index, item) in input(payload).iter().enumerate() {
        let stated = text(item, "role").filter(|_| kind(item) == "message");
        let mut fitted = match (options.instruction_role, stated) {
            (InstructionRole::Developer, Some("system")) => Some("developer"),
            (InstructionRole::System, Some("developer")) => Some("system"),
            (_, stated) => stated,
        };
        is_leading &= fitted == Some("system");
        if rewrites_later_system && !is_leading && fitted == Some("system") {
            fitted = Some("user");
        }
        if fitted != stated {
            changes.extend(fitted.map(|role| (index, role.to_owned())));
        }
    }
    if changes.is_empty() {
        return;
    }
    let items = input_mut(payload);
    for (index, role) in changes {
        if let Some(item) = items[index].as_object_mut() {
            item.set("role", role);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_qwen_has_a_switch_of_its_own() {
        let stated = json!({ "reasoning": json!({ "effort": "none", "summary": "auto" }) });
        for (dialect, expected) in [
            (VendorDialect::Standard, stated.clone()),
            (VendorDialect::Deepseek, stated.clone()),
            (VendorDialect::Qwen, json!({ "enable_thinking": false })),
        ] {
            let mut payload = stated.as_object().unwrap().clone();
            fit_dialect(&mut payload, dialect);
            assert_eq!(Json::from(payload), expected);
        }
    }
}
