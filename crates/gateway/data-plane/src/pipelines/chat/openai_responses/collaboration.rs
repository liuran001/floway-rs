//! Codex's `collaboration` tools for upstreams that cannot encrypt their
//! messages, which none that speaks another protocol can. Port of `openai-responses/lib/collaboration-shim.ts` and of the
//! `shim-collaboration` stage.
//!
//! The namespace is reserved, so the upstream gets an ordinary one, and the
//! client gets its own back. A history whose messages are encrypted cannot go
//! to such an upstream, but may to the next candidate.
//! Codex takes a call for encrypted unless it is marked as plain, and a
//! translation marks nothing, so what is translated goes through here whatever
//! the model's options say.
//! <https://github.com/openai/codex/blob/57b32ed83238b3c8fdad56b4049dc4e7534ce341/codex-rs/core/src/tools/router.rs#L75-L92>

use std::collections::{BTreeSet, HashMap, HashSet};

use anyhow::{Result, anyhow, bail};
use floway_json::{Json, JsonObject, ObjectExt, json_object};
use floway_upstream_runtime::{OperationError, StreamFailure};

use super::errors::input_error_body;
use super::{input, input_mut, kind, text};
use crate::pipelines::common::Transform;
use crate::pipelines::common::errors::protocol_error;

const CLIENT_NAMESPACE: &str = "collaboration";

/// The name that deployed Codex gateways share.
/// <https://github.com/lidge-jun/opencodex/blob/e45692f8d8e4dedfb4e9b0217fc245080fb2fba8/src/responses/plaintext-v2-agent-messages.ts#L1-L6>
const UPSTREAM_NAMESPACE: &str = "collaboration-optimize";

/// Codex carries these out itself when their marker is empty.
/// <https://github.com/openai/codex/blob/c4f42d161ae44a8d696ee9fb595709661979d187/codex-rs/core/src/tools/router.rs#L31-L55>
fn is_message_action(name: &str) -> bool {
    matches!(name, "spawn_agent" | "send_message" | "followup_task")
}

const ENCRYPTED_ARGUMENTS: &str = "encrypted_function_args";

/// Whether a call says that its arguments are encrypted. An empty list says
/// that they are not, and so does no marker.
fn is_encrypted(call: &JsonObject) -> bool {
    let marker = call.get(ENCRYPTED_ARGUMENTS);
    marker.is_some_and(|marker| marker.as_array().is_none_or(|marker| !marker.is_empty()))
}

fn is_call(item: &Json) -> bool {
    matches!(kind(item), "function_call" | "custom_tool_call")
}

fn declares_tools(item: &Json) -> bool {
    matches!(kind(item), "additional_tools" | "tool_search_output")
}

fn list<'v>(value: &'v Json, name: &str) -> &'v [Json] {
    value.get(name).and_then(Json::as_array).unwrap_or_default()
}

/// All tools a request declares outside of namespaces: `toolInventories`.
fn tools(payload: &JsonObject) -> impl Iterator<Item = &Json> {
    let own = payload.get("tools").and_then(Json::as_array).unwrap_or_default();
    let items = input(payload).iter().filter(|item| declares_tools(item));
    own.iter().chain(items.flat_map(|item| list(item, "tools")))
}

fn is_namespace(tool: &Json, name: &str) -> bool {
    kind(tool) == "namespace" && text(tool, "name") == Some(name)
}

/// `namespaceNames`: the names another namespace could be mistaken for.
fn occupied(payload: &JsonObject) -> HashSet<&str> {
    fn reserve<'p>(names: &mut HashSet<&'p str>, value: &'p Json) {
        names.extend(text(value, "namespace"));
        if let Some(name) = text(value, "name") {
            let end = [name.find('.'), name.find("__")].into_iter().flatten().min();
            names.extend([name, &name[..end.unwrap_or(name.len())]]);
        }
    }
    let mut names = HashSet::new();
    for tool in tools(payload) {
        reserve(&mut names, tool);
        if kind(tool) == "namespace" {
            for child in list(tool, "tools") {
                reserve(&mut names, child);
            }
        }
    }
    for item in input(payload).iter().filter(|item| is_call(item)) {
        reserve(&mut names, item);
    }
    if let Some(choice) = payload.get("tool_choice") {
        reserve(&mut names, choice);
        if kind(choice) == "allowed_tools" {
            for tool in list(choice, "tools") {
                reserve(&mut names, tool);
            }
        }
    }
    names
}

fn free_namespace(payload: &JsonObject) -> Result<String> {
    let occupied = occupied(payload);
    let mut candidates = (1..=1000).map(|suffix| match suffix {
        1 => UPSTREAM_NAMESPACE.to_owned(),
        suffix => format!("{UPSTREAM_NAMESPACE}-{suffix}"),
    });
    candidates
        .find(|candidate| !occupied.contains(candidate.as_str()))
        .ok_or_else(|| anyhow!("Unable to resolve a free collaboration namespace within 1000 attempts"))
}

/// `stripMessageEncryption`: a tool whose message the model writes in plain
/// text.
fn state_plain_message(tool: &mut Json) {
    if kind(tool) != "function" || !text(tool, "name").is_some_and(is_message_action) {
        return;
    }
    let mut value = Some(tool);
    for name in ["parameters", "properties", "message"] {
        value = value
            .and_then(Json::as_object_mut)
            .and_then(|object| object.get_mut(name));
    }
    if let Some(message) = value.and_then(Json::as_object_mut) {
        message.shift_remove("encrypted");
    }
}

/// `rewriteTools`.
fn rename_tools(tools: &mut Json, from: &str, to: &str) {
    if !tools
        .as_array()
        .is_some_and(|tools| tools.iter().any(|tool| is_namespace(tool, from)))
    {
        return;
    }
    let tools = tools.as_array_mut().into_iter().flatten();
    for tool in tools.filter(|tool| is_namespace(tool, from)) {
        let Some(tool) = tool.as_object_mut() else { continue };
        tool.set("name", to);
        if from == CLIENT_NAMESPACE {
            let children = tool.get_mut("tools").and_then(Json::as_array_mut);
            children.into_iter().flatten().for_each(state_plain_message);
        }
    }
}

fn rename_member_tools(holder: &mut Json, from: &str, to: &str) {
    let tools = holder.as_object_mut().and_then(|holder| holder.get_mut("tools"));
    if let Some(tools) = tools {
        rename_tools(tools, from, to);
    }
}

type Names = BTreeSet<String>;

/// `rewriteIdentity`: moves a call into the namespace `to` if it names a tool
/// of `from`, separately or in its name. `flat` are tools without a namespace,
/// whose names only look like that. Whether it did.
fn rename_call(call: &mut JsonObject, from: &str, to: &str, names: &Names, flat: &Names) -> bool {
    let own = |name: &str| call.get(name).and_then(Json::as_str);
    let has_namespace = call.get("namespace").is_some_and(|namespace| !namespace.is_null());
    let is_from = own("namespace") == Some(from);
    if has_namespace && !is_from {
        return false;
    }
    let Some(name) = own("name").filter(|name| has_namespace || !flat.contains(*name)) else {
        return false;
    };
    if !(is_from && names.contains(name)) {
        let within = name.strip_prefix(from).and_then(|rest| {
            let mut rests = [".", "__"]
                .into_iter()
                .filter_map(|separator| rest.strip_prefix(separator));
            rests.find(|rest| names.contains(*rest)).map(str::to_owned)
        });
        if let Some(within) = within {
            call.set("namespace", to);
            call.set("name", within);
            return true;
        }
        if !is_from {
            return false;
        }
    }
    call.set("namespace", to);
    true
}

/// `rewriteToolChoice`. A choice has no namespace of its own.
fn rename_choice(choice: &mut Json, from: &str, to: &str, names: &Names, flat: &Names) {
    let rename = |value: &mut Json| {
        if is_namespace(value, from) {
            if let Some(value) = value.as_object_mut() {
                value.set("name", to);
            }
            return;
        }
        if !matches!(kind(value), "function" | "custom") || value.get("namespace").is_some() {
            return;
        }
        let is_joined = text(value, "name").is_some_and(|name| name.starts_with(&format!("{from}__")));
        let Some(value) = value.as_object_mut() else { return };
        let mut renamed = value.clone();
        if rename_call(&mut renamed, from, to, names, flat) {
            let separator = if is_joined { "__" } else { "." };
            let name = renamed.get("name").and_then(Json::as_str).unwrap_or_default();
            value.set("name", format!("{to}{separator}{name}"));
        }
    };
    rename(choice);
    let tools = choice.as_object_mut().and_then(|choice| choice.get_mut("tools"));
    for tool in tools.and_then(Json::as_array_mut).into_iter().flatten() {
        rename(tool);
    }
}

/// `projectRequestItem`. Codex drops the marker of plain text from what it
/// sends to providers that are not named exactly `OpenAI`, so only one that is
/// there and not empty means that the message is encrypted.
/// <https://github.com/openai/codex/blob/c4f42d161ae44a8d696ee9fb595709661979d187/codex-rs/core/src/client.rs#L848-L860>
fn to_upstream(item: &mut Json, to: &str, names: &Names, flat: &Names) -> Result<(), String> {
    if declares_tools(item) {
        rename_member_tools(item, CLIENT_NAMESPACE, to);
        return Ok(());
    }
    if !is_call(item) {
        return Ok(());
    }
    let is_function = kind(item) == "function_call";
    let Some(stated) = item.as_object() else { return Ok(()) };
    let mut call = stated.clone();
    if !rename_call(&mut call, CLIENT_NAMESPACE, to, names, flat) {
        return Ok(());
    }
    let name = call.get("name").and_then(Json::as_str).unwrap_or_default();
    if is_function && is_message_action(name) {
        if is_encrypted(&call) {
            return Err(format!(
                "Cannot project encrypted collaboration history '{name}' onto a plaintext upstream"
            ));
        }
        call.shift_remove(ENCRYPTED_ARGUMENTS);
    }
    *item = call.into();
    Ok(())
}

/// `rewriteCollaborationShimPayload`: the request without the reserved
/// namespace, and what gives it back to the client. Nothing if the request
/// does not have it. Only an upstream that speaks this protocol reserves the
/// namespace: a request that is translated keeps it, and with it the names its
/// tools get there.
pub fn lower(payload: &mut JsonObject, is_translated: bool) -> Result<Option<Restore>, OperationError> {
    let is_own_call = |item: &&Json| is_call(item) && text(item, "namespace") == Some(CLIENT_NAMESPACE);
    let mut names = Names::new();
    let mut flat = Names::new();
    let mut is_used = false;
    for tool in tools(payload) {
        if is_namespace(tool, CLIENT_NAMESPACE) {
            is_used = true;
            let children = list(tool, "tools").iter();
            names.extend(children.filter_map(|child| text(child, "name")).map(str::to_owned));
        } else if matches!(kind(tool), "function" | "custom") {
            flat.extend(text(tool, "name").map(str::to_owned));
        }
    }
    for call in input(payload).iter().filter(is_own_call) {
        is_used = true;
        names.extend(text(call, "name").map(str::to_owned));
    }
    if !is_used {
        return Ok(None);
    }
    let namespace = match is_translated {
        true => CLIENT_NAMESPACE.to_owned(),
        false => free_namespace(payload).map_err(OperationError::Internal)?,
    };
    for item in input_mut(payload) {
        to_upstream(item, &namespace, &names, &flat).map_err(|message| {
            let code = "encrypted_collaboration_history_unsupported";
            protocol_error(400, input_error_body(&message, None, Some(code)))
        })?;
    }
    if let Some(tools) = payload.get_mut("tools") {
        rename_tools(tools, CLIENT_NAMESPACE, &namespace);
    }
    if let Some(choice) = payload.get_mut("tool_choice") {
        rename_choice(choice, CLIENT_NAMESPACE, &namespace, &names, &flat);
    }
    Ok(Some(Restore {
        namespace,
        is_translated,
        names: if is_translated { Names::new() } else { names },
        bindings: Vec::new(),
        by_key: HashMap::new(),
    }))
}

/// What is known of a call from all events about it.
#[derive(Default, Clone)]
struct Binding {
    name: Option<String>,
    namespace: Option<String>,
    is_encrypted: bool,
    keys: BTreeSet<String>,
}

/// `createClientEventRestorer`.
/// <https://github.com/lidge-jun/opencodex/blob/e45692f8d8e4dedfb4e9b0217fc245080fb2fba8/src/responses/plaintext-v2-agent-messages.ts#L827-L902>
pub struct Restore {
    namespace: String,
    /// A translation has told the namespace of each call already. A name that
    /// looks as if it had one in it is that of a tool without.
    is_translated: bool,
    names: Names,
    bindings: Vec<Binding>,
    by_key: HashMap<String, usize>,
}

/// `normalize`: takes a namespace out of a name.
fn split_name(name: &str) -> Option<(&str, &str)> {
    let split = |separator: &str| {
        name.rsplit_once(separator)
            .filter(|(namespace, _)| !namespace.is_empty())
    };
    split("__").or_else(|| split("."))
}

impl Binding {
    /// Takes over what an event or another binding says. `None` for a member
    /// that says nothing, and `Some(None)` for one that says no name.
    fn learn(&mut self, namespace: Option<Option<&str>>, name: Option<&str>, is_translated: bool) -> Result<()> {
        let split = name
            .filter(|_| !is_translated && namespace.flatten().is_none())
            .and_then(split_name);
        let (namespace, name) = match split {
            Some((namespace, name)) => (Some(Some(namespace)), Some(name)),
            None => (namespace, name),
        };
        for (field, next) in [(&mut self.namespace, namespace), (&mut self.name, name.map(Some))] {
            let Some(next) = next else { continue };
            match next {
                Some(next) if field.as_deref().is_none_or(|known| known == next) => *field = Some(next.to_owned()),
                _ => bail!("Conflicting collaboration stream call identity"),
            }
        }
        Ok(())
    }
}

fn encrypted_error(name: &str) -> anyhow::Error {
    anyhow!("Plaintext collaboration upstream returned encrypted arguments for '{name}'")
}

impl Restore {
    fn bind(&mut self, call: &mut JsonObject, output_index: Option<u64>) -> Result<()> {
        let namespace = self.namespace.clone();
        rename_call(call, &namespace, &namespace, &self.names, &Names::new());
        let own = |name: &str| call.get(name).and_then(Json::as_str);
        let keys = [
            own("id").map(|id| format!("id:{id}")),
            own("item_id").map(|id| format!("id:{id}")),
            own("call_id").map(|id| format!("call:{id}")),
            output_index.map(|index| format!("index:{index}")),
        ];
        let keys: BTreeSet<String> = keys.into_iter().flatten().collect();
        let mut groups: Vec<usize> = keys.iter().filter_map(|key| self.by_key.get(key).copied()).collect();
        groups.sort_unstable();
        groups.dedup();
        let mut binding = Binding {
            is_encrypted: is_encrypted(call) || groups.iter().any(|group| self.bindings[*group].is_encrypted),
            keys,
            ..Binding::default()
        };
        for group in &groups {
            let group = &self.bindings[*group];
            let namespace = group.namespace.as_deref().map(Some);
            binding.learn(namespace, group.name.as_deref(), self.is_translated)?;
        }
        let is_function = own("type") == Some("function_call");
        if is_function || own("type") == Some("response.function_call_arguments.done") {
            let stated = call.get("namespace").map(Json::as_str);
            binding.learn(stated, own("name"), self.is_translated)?;
        }
        for group in &groups {
            binding.keys.extend(self.bindings[*group].keys.iter().cloned());
        }
        for key in &binding.keys {
            self.by_key.insert(key.clone(), self.bindings.len());
        }
        self.bindings.push(binding.clone());
        if binding.namespace.as_deref() != Some(namespace.as_str()) {
            return Ok(());
        }
        if let Some(name) = binding.name.as_deref().filter(|name| is_message_action(name))
            && binding.is_encrypted
        {
            return Err(encrypted_error(name));
        }
        if is_function || call.contains_key("namespace") {
            call.set("namespace", namespace);
        }
        if let Some(name) = binding.name.filter(|_| is_function) {
            call.set("name", name);
        }
        Ok(())
    }

    /// `clientItem`.
    fn to_client(&self, item: &mut Json) -> Result<()> {
        if declares_tools(item) {
            rename_member_tools(item, &self.namespace, CLIENT_NAMESPACE);
            return Ok(());
        }
        if !is_call(item) {
            return Ok(());
        }
        let is_function = kind(item) == "function_call";
        let Some(stated) = item.as_object() else { return Ok(()) };
        let mut call = stated.clone();
        if !rename_call(&mut call, &self.namespace, CLIENT_NAMESPACE, &self.names, &Names::new()) {
            return Ok(());
        }
        let name = call.get("name").and_then(Json::as_str).unwrap_or_default();
        if is_function && is_message_action(name) {
            if is_encrypted(&call) {
                return Err(encrypted_error(name));
            }
            call.set(ENCRYPTED_ARGUMENTS, Vec::new());
        }
        *item = call.into();
        Ok(())
    }

    fn output_item(&mut self, item: &mut Json, index: Option<u64>) -> Result<()> {
        if kind(item) == "function_call"
            && let Some(call) = item.as_object_mut()
        {
            self.bind(call, index)?;
        }
        self.to_client(item)
    }

    /// `clientResponse`.
    fn response(&mut self, response: &mut JsonObject) -> Result<()> {
        let output = response.get_mut("output").and_then(Json::as_array_mut);
        for (index, item) in (0..).zip(output.into_iter().flatten()) {
            self.output_item(item, Some(index))?;
        }
        if let Some(tools) = response.get_mut("tools") {
            rename_tools(tools, &self.namespace, CLIENT_NAMESPACE);
        }
        if let Some(choice) = response.get_mut("tool_choice") {
            rename_choice(choice, &self.namespace, CLIENT_NAMESPACE, &self.names, &Names::new());
        }
        Ok(())
    }

    fn restore(&mut self, event: &mut Json) -> Result<()> {
        let index = event.get("output_index").and_then(Json::as_index);
        let is_done = kind(event) == "response.function_call_arguments.done";
        match kind(event) {
            "response.output_item.added" | "response.output_item.done" => {
                let item = event.as_object_mut().and_then(|event| event.get_mut("item"));
                item.map_or(Ok(()), |item| self.output_item(item, index))
            }
            "response.function_call_arguments.delta" | "response.function_call_arguments.done" => {
                let mut bound = event.as_object().cloned().unwrap_or_default();
                self.bind(&mut bound, index)?;
                let by_id = text(event, "item_id").and_then(|id| self.by_key.get(&format!("id:{id}")));
                let by_index = |index: u64| self.by_key.get(&format!("index:{index}"));
                let found = by_id.or_else(|| by_index(index?));
                let Some(binding) = found.map(|found| &self.bindings[*found]) else {
                    return Ok(());
                };
                if binding.namespace.as_deref() != Some(self.namespace.as_str()) {
                    return Ok(());
                }
                if bound.contains_key("namespace") {
                    bound.set("namespace", CLIENT_NAMESPACE);
                }
                let is_message = binding.name.as_deref().is_some_and(is_message_action);
                *event = if is_done && is_message {
                    json_object! { ..&bound, "encrypted_function_args": Vec::new() }.into()
                } else {
                    bound.into()
                };
                Ok(())
            }
            "response.queued"
            | "response.created"
            | "response.in_progress"
            | "response.completed"
            | "response.incomplete"
            | "response.failed" => {
                let response = event
                    .as_object_mut()
                    .and_then(|event| event.get_mut("response")?.as_object_mut());
                response.map_or(Ok(()), |response| self.response(response))
            }
            _ => Ok(()),
        }
    }
}

impl Transform for Restore {
    fn event(&mut self, mut event: Json, out: &mut Vec<Json>) -> Result<(), StreamFailure> {
        self.restore(&mut event).map_err(StreamFailure::Internal)?;
        out.push(event);
        Ok(())
    }
}
