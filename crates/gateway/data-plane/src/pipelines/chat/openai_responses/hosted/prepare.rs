//! What a request declares of the tools that Floway runs, as functions that
//! any upstream knows. Port of the first half of
//! `stages/run-hosted-tools/index.ts`.

use std::collections::HashSet;

use anyhow::{Result, bail};
use floway_json::{Json, JsonObject, ObjectExt, json};
use floway_protocols::openai_responses::WEB_SEARCH_HOSTED_TYPE_NAMES;

use super::super::{input, input_mut, kind, text};
use super::HostedTool;

const MAX_NAMES: usize = 1000;

/// `ActiveHostedTool`.
pub struct Active {
    pub tool: Box<dyn HostedTool>,
    /// What the model calls it.
    pub name: String,
    /// The last of its declarations in `tools`, which the client sees again.
    pub canonical: Option<Json>,
    /// The client's choice of it, which the client sees again.
    pub choice: Option<Json>,
}

impl Active {
    pub fn declared_as(&self, kind: &str) -> bool {
        self.tool.declared_as().contains(&kind)
    }
}

fn list<'v>(value: &'v Json, name: &str) -> &'v [Json] {
    value.get(name).and_then(Json::as_array).unwrap_or_default()
}

fn declares_tools(item: &Json) -> bool {
    matches!(kind(item), "additional_tools" | "tool_search_output")
}

fn is_callable(tool: &Json) -> bool {
    matches!(kind(tool), "function" | "custom")
}

fn is_call(item: &Json) -> bool {
    matches!(kind(item), "function_call" | "custom_tool_call")
}

/// Whether it is one of the client's that has this name, in no namespace.
fn is_named(value: &Json, name: &str) -> bool {
    text(value, "name") == Some(name) && value.get("namespace").is_none()
}

/// The tools of a choice among several, or the one that it is.
fn selectors(choice: &Json) -> &[Json] {
    if kind(choice) == "allowed_tools" {
        list(choice, "tools")
    } else {
        std::slice::from_ref(choice)
    }
}

/// Changes each selector of a choice. Returns whether `change` changed one.
fn change_selectors(choice: &mut Json, mut change: impl FnMut(&mut Json) -> bool) -> bool {
    if kind(choice) != "allowed_tools" {
        return change(choice);
    }
    let tools = choice.as_object_mut().and_then(|choice| choice.get_mut("tools"));
    let mut has_changed = false;
    for tool in tools.and_then(Json::as_array_mut).into_iter().flatten() {
        has_changed |= change(tool);
    }
    has_changed
}

/// `resolveServerToolName`: a name that no tool of the client has. A choice of
/// the function `base` may mean Floway's.
fn free_name(base: &str, payload: &JsonObject) -> Result<String> {
    fn reserve<'p>(taken: &mut HashSet<&'p str>, tools: &'p [Json]) {
        for tool in tools {
            if is_callable(tool) {
                taken.extend(text(tool, "name"));
            } else if kind(tool) == "namespace" {
                let children = list(tool, "tools").iter().filter(|child| is_callable(child));
                taken.extend(children.filter_map(|child| text(child, "name")));
            }
        }
    }
    let mut taken = HashSet::new();
    let own = payload.get("tools").and_then(Json::as_array).unwrap_or_default();
    reserve(&mut taken, own);
    for item in input(payload) {
        if is_call(item) {
            taken.extend(text(item, "name"));
        } else if declares_tools(item) {
            reserve(&mut taken, list(item, "tools"));
        }
    }
    let chosen = payload.get("tool_choice").map(selectors).unwrap_or_default();
    let of_client = chosen
        .iter()
        .filter(|selector| is_callable(selector) && !(kind(selector) == "function" && is_named(selector, base)));
    taken.extend(of_client.filter_map(|selector| text(selector, "name")));

    let mut names = (1..=MAX_NAMES).map(|number| match number {
        1 => base.to_owned(),
        number => format!("{base}_{number}"),
    });
    match names.find(|name| !taken.contains(name.as_str())) {
        Some(name) => Ok(name),
        None => bail!("Unable to resolve a free server tool function name for {base} within {MAX_NAMES} attempts"),
    }
}

/// Whether the client has a tool of its own called `name`.
fn is_name_of_client(name: &str, payload: &JsonObject) -> bool {
    let is_own = |tool: &Json| is_callable(tool) && is_named(tool, name);
    let own = payload.get("tools").and_then(Json::as_array).unwrap_or_default();
    own.iter().any(is_own)
        || input(payload).iter().any(|item| {
            if declares_tools(item) {
                list(item, "tools").iter().any(is_own)
            } else {
                is_call(item) && is_named(item, name)
            }
        })
}

/// `rewriteToolsForHostedShim`: puts the function in the place of the first
/// declaration, without the others. The last one says how it is done.
fn replace_declarations(tools: Option<&mut Json>, tool: &dyn HostedTool, name: &str) -> Option<Json> {
    let is_declaration = |it: &Json| tool.declared_as().contains(&kind(it));
    let tools = tools?;
    let declared = tools.as_array()?.iter().rfind(|it| is_declaration(it))?;
    let canonical = tool.canonical(declared);
    let mut function = Some(tool.function(&canonical, name));
    let tools = tools.as_array_mut()?;
    tools.retain_mut(|it| {
        if !is_declaration(it) {
            return true;
        }
        match function.take() {
            Some(function) => {
                *it = function;
                true
            }
            None => false,
        }
    });
    Some(canonical)
}

/// `hostedToolChoiceToRestore`.
fn choice_to_restore(choice: &Json, tool: &dyn HostedTool, name: &str) -> Option<Json> {
    let is_declaration = |value: &Json| tool.declared_as().contains(&kind(value));
    let is_required = text(choice, "mode") == Some("required");
    let selects = |selector: &Json| {
        let is_function = kind(selector) == "function" && text(selector, "name") == Some(name);
        selector.get("namespace").is_none() && (is_declaration(selector) || is_required && is_function)
    };
    let is_chosen =
        is_declaration(choice) || (kind(choice) == "allowed_tools" && list(choice, "tools").iter().any(selects));
    is_chosen.then(|| choice.clone())
}

/// Has a choice of the function `base` mean Floway's, which is called `name`.
/// Returns the choice as the client made it.
fn rebase_choice(payload: &mut JsonObject, base: &str, name: &str) -> Option<Json> {
    let choice = payload
        .get("tool_choice")
        .filter(|choice| choice.as_object().is_some())?;
    if name == base || is_name_of_client(base, payload) {
        return None;
    }
    let original = choice.clone();
    let mut choice = choice.clone();
    let has_changed = change_selectors(&mut choice, |selector| {
        let is_helper = kind(selector) == "function" && is_named(selector, base);
        if is_helper && let Some(selector) = selector.as_object_mut() {
            selector.set("name", name);
        }
        is_helper
    });
    has_changed.then(|| {
        payload.set("tool_choice", choice);
        original
    })
}

/// Declares `tool` to upstreams that know functions.
fn activate(payload: &mut JsonObject, tool: Box<dyn HostedTool>) -> Result<Active> {
    let base = tool.base_name();
    let name = free_name(base, payload)?;
    let is_declared = !tool.declared_as().is_empty();
    let choice = payload.get("tool_choice").cloned();
    let mut original = None;
    let mut canonical = None;
    if is_declared {
        original = rebase_choice(payload, base, &name);
        canonical = replace_declarations(payload.get_mut("tools"), tool.as_ref(), &name);
        let input = payload.get("input").and_then(Json::as_array).unwrap_or_default();
        if input.iter().any(declares_tools) {
            for item in input_mut(payload).iter_mut().filter(|item| declares_tools(item)) {
                let tools = item.as_object_mut().and_then(|item| item.get_mut("tools"));
                replace_declarations(tools, tool.as_ref(), &name);
            }
        }
        original = original.or_else(|| choice_to_restore(&choice?, tool.as_ref(), &name));
    }
    Ok(Active {
        tool,
        name,
        canonical,
        choice: original,
    })
}

/// `rewriteHostedToolChoice`: a choice of one of `active` as one of its
/// function.
fn rewrite_choice(payload: &mut JsonObject, active: &[Active]) {
    let Some(choice) = payload
        .get_mut("tool_choice")
        .filter(|choice| choice.as_object().is_some())
    else {
        return;
    };
    if kind(choice) != "allowed_tools" {
        if let Some(entry) = active.iter().find(|entry| entry.declared_as(kind(choice))) {
            *choice = json!({ "type": "function", "name": entry.name.as_str() });
        }
        return;
    }
    change_selectors(choice, |selector| {
        let entry = active.iter().find(|entry| entry.declared_as(kind(selector)));
        let entry = entry.filter(|_| selector.get("namespace").is_none());
        if let (Some(entry), Some(selector)) = (entry, selector.as_object_mut()) {
            selector.set("type", "function");
            selector.set("name", entry.name.as_str());
        }
        entry.is_some()
    });
}

/// Changes `payload` for an upstream that has none of `tools`.
pub fn rewrite_declarations(payload: &mut JsonObject, tools: Vec<Box<dyn HostedTool>>) -> Result<Vec<Active>> {
    let mut active = Vec::with_capacity(tools.len());
    for tool in tools {
        active.push(activate(payload, tool)?);
    }
    rewrite_choice(payload, &active);
    Ok(active)
}

/// `isNativeHostedToolOrCall`: whether it is a tool that the provider runs, or
/// a call of one. The client itself runs its tool search and local shell.
/// <https://developers.openai.com/api/reference/python/resources/responses/methods/create>
pub fn is_native(value: &Json) -> bool {
    match kind(value) {
        "file_search"
        | "file_search_call"
        | "web_search_call"
        | "image_generation"
        | "image_generation_call"
        | "code_interpreter"
        | "code_interpreter_call"
        | "mcp"
        | "mcp_call" => true,
        "tool_search" | "tool_search_call" => text(value, "execution") != Some("client"),
        "shell" | "shell_call" => value
            .get("environment")
            .is_some_and(|environment| environment.as_object().is_some() && kind(environment) != "local"),
        kind => WEB_SEARCH_HOSTED_TYPE_NAMES.contains(&kind),
    }
}

/// `allowsHostedCall`: whether the model may call Floway's function `name`.
/// <https://developers.openai.com/api/docs/guides/function-calling>
pub fn allows(choice: Option<&Json>, name: &str) -> bool {
    let Some(choice) = choice.filter(|choice| !choice.is_null()) else {
        return true;
    };
    if let Some(choice) = choice.as_str() {
        return choice != "none";
    }
    let is_chosen = |selector: &Json| kind(selector) == "function" && text(selector, "name") == Some(name);
    matches!(kind(choice), "function" | "allowed_tools") && selectors(choice).iter().any(is_chosen)
}

/// `afterHostedBudget`: once the calls of `max_tool_calls` are spent, only the
/// client's own tools are left, and of these the ones that it allowed.
/// <https://developers.openai.com/api/reference/python/resources/responses/methods/create>
pub fn leave_client_tools(payload: &mut JsonObject, is_hosted: impl Fn(&str) -> bool) {
    let is_left = |tool: &Json| {
        if kind(tool) == "function" {
            tool.get("namespace").is_some() || !text(tool, "name").is_some_and(&is_hosted)
        } else {
            !is_native(tool)
        }
    };
    // Returns whether any is left.
    let reduce = |tools: Option<&mut Json>| {
        tools.and_then(Json::as_array_mut).is_some_and(|tools| {
            tools.retain(is_left);
            !tools.is_empty()
        })
    };
    payload.shift_remove("max_tool_calls");
    let choice = payload.shift_remove("tool_choice");
    let mut has_tools = reduce(payload.get_mut("tools"));
    for item in input_mut(payload).iter_mut().filter(|item| declares_tools(item)) {
        has_tools |= reduce(item.as_object_mut().and_then(|item| item.get_mut("tools")));
    }
    let choice = match choice {
        Some(mut choice) if kind(&choice) == "allowed_tools" => {
            let fields = choice.as_object_mut().expect("it has a type");
            if reduce(fields.get_mut("tools")) {
                fields.set("mode", "auto");
                choice
            } else {
                "none".into()
            }
        }
        _ => if has_tools { "auto" } else { "none" }.into(),
    };
    payload.set("tool_choice", choice);
}

/// `isForcedServerToolChoice`: whether the model has to call a tool, which may
/// be one of Floway's.
pub fn is_forced(choice: Option<&Json>, is_hosted: impl Fn(&str) -> bool) -> bool {
    let Some(choice) = choice else { return false };
    let is_hosted = |value: &Json| text(value, "name").is_some_and(&is_hosted);
    match kind(choice) {
        "function" => is_hosted(choice),
        "allowed_tools" if text(choice, "mode") == Some("required") => {
            let mut functions = list(choice, "tools").iter().filter(|tool| kind(tool) == "function");
            functions.any(|tool| tool.get("namespace").is_none() && is_hosted(tool))
        }
        _ => choice.as_str() == Some("required"),
    }
}
