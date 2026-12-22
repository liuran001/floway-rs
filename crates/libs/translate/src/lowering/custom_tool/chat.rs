//! Port of `lowering/openai-chat-completions/custom-tool.ts`.
//!
//! <https://github.com/openai/openai-node/blob/7423ac3e9351c46300cd094479cded5551a72eb4/src/resources/chat/completions/completions.ts>

use std::collections::{BTreeMap, HashMap, HashSet};

use floway_json::{Json, JsonObject, ObjectExt, Unspiller, json, json_object};
use floway_platform::FileStore;
use floway_protocols::openai_chat_completions::{is_error_event, terminal_finish_reason};
use indexmap::IndexSet;

use super::{allocate_name, name, not_a_string, read_format, wrap_input};
use crate::error::TranslateError;
use crate::lowering::StreamRestorer;
use crate::shared::custom_tool::{input_schema, unwrap_input};
use crate::shared::{array, kind, present};

fn is_custom(value: &Json) -> bool {
    kind(value) == "custom"
}

fn calls(message: &Json) -> &[Json] {
    match message.get("role").and_then(Json::as_str) {
        Some("assistant") => array(message, "tool_calls"),
        _ => &[],
    }
}

/// The selectors of a choice between some of the tools.
fn allowed(choice: &Json) -> Option<&[Json]> {
    match kind(choice) {
        "allowed_tools" => choice.get("allowed_tools")?.get("tools")?.as_array(),
        _ => None,
    }
}

fn states_custom_tools(payload: &Json) -> bool {
    array(payload, "tools").iter().any(is_custom)
        || payload
            .get("tool_choice")
            .is_some_and(|choice| is_custom(choice) || allowed(choice).unwrap_or_default().iter().any(is_custom))
        || array(payload, "messages")
            .iter()
            .any(|message| calls(message).iter().any(is_custom))
}

struct Plan {
    wire_by_original: HashMap<String, String>,
    declared_functions: HashSet<String>,
}

impl Plan {
    fn new(payload: &Json) -> Result<Self, TranslateError> {
        let mut functions = HashSet::new();
        let mut customs = IndexSet::new();
        let function = |stated: Option<&Json>| {
            let name = stated.and_then(|stated| stated.get("name")).and_then(Json::as_str);
            name.map(str::to_owned)
        };
        functions.extend(
            array(payload, "functions")
                .iter()
                .filter_map(|stated| function(Some(stated))),
        );
        for (index, tool) in array(payload, "tools").iter().enumerate() {
            match kind(tool) {
                "function" => functions.extend(function(tool.get("function"))),
                "custom" => {
                    let path = format!("tools[{index}].custom");
                    customs.insert(name(tool.get("custom"), &path)?.to_owned());
                }
                _ => {}
            }
        }
        let declared_functions = functions.clone();
        for (index, message) in array(payload, "messages").iter().enumerate() {
            if message.get("role").and_then(Json::as_str) == Some("assistant") {
                functions.extend(function(message.get("function_call")));
            }
            for (at, call) in calls(message).iter().enumerate() {
                match kind(call) {
                    "function" => functions.extend(function(call.get("function"))),
                    "custom" => {
                        let path = format!("messages[{index}].tool_calls[{at}].custom");
                        customs.insert(name(call.get("custom"), &path)?.to_owned());
                    }
                    _ => {}
                }
            }
        }

        let mut taken: HashSet<String> = functions.iter().chain(&customs).cloned().collect();
        let allocated = customs.into_iter().map(|name| {
            let wire = allocate_name(&name, Some(&functions), &mut taken);
            (name, wire)
        });
        Ok(Self {
            wire_by_original: allocated.collect(),
            declared_functions,
        })
    }

    fn tool(&self, tool: &Json, index: usize) -> Result<Json, TranslateError> {
        let Some(custom) = tool.get("custom").filter(|_| is_custom(tool)) else {
            return Ok(tool.clone());
        };
        let path = format!("tools[{index}].custom");
        let format = read_format(
            custom.get("format"),
            |format| format.get("grammar"),
            &format!("{path}.format"),
        )?;
        Ok(json!({
            "type": "function",
            "function": json!({
                "name": self.wire_by_original[name(Some(custom), &path)?].as_str(),
                "description"?: custom.get("description"),
                "parameters": input_schema(format.as_ref())?,
                "strict": false,
            }),
        }))
    }

    fn choice(&self, choice: &Json) -> Result<Json, TranslateError> {
        let Some(selectors) = allowed(choice) else {
            return self.selector(choice, "tool_choice");
        };
        let selectors = selectors.iter().enumerate();
        let selectors: Result<Vec<Json>, _> = selectors
            .map(|(index, selector)| self.selector(selector, &format!("tool_choice.allowed_tools.tools[{index}]")))
            .collect();
        let mut lowered = choice.clone();
        let tools = lowered
            .as_object_mut()
            .and_then(|choice| choice.get_mut("allowed_tools"));
        if let Some(tools) = tools.and_then(Json::as_object_mut) {
            tools.set("tools", selectors?);
        }
        Ok(lowered)
    }

    fn selector(&self, selector: &Json, path: &str) -> Result<Json, TranslateError> {
        let name = selector.get("custom").filter(|_| is_custom(selector));
        let name = name.and_then(|custom| custom.get("name")).and_then(Json::as_str);
        let (Some(name), Some(selector_fields)) = (name, selector.as_object()) else {
            return Ok(selector.clone());
        };
        let wire = self.wire_by_original.get(name);
        if wire.is_none() && self.declared_functions.contains(name) {
            let message = format!(
                "Cannot lower undeclared custom tool selector '{name}' because a function tool with the same name is \
                 declared."
            );
            return Err(TranslateError::input_at(message, path));
        }
        let mut lowered = selector_fields.clone();
        lowered.shift_remove("custom");
        lowered.set("type", "function");
        lowered.set("function", json!({ "name": wire.map_or(name, String::as_str) }));
        Ok(lowered.into())
    }

    fn message(&self, message: &Json, index: usize, unspiller: &mut Unspiller<'_>) -> Result<Json, TranslateError> {
        if !calls(message).iter().any(is_custom) {
            return Ok(message.clone());
        }
        let calls = calls(message).iter().enumerate();
        let calls: Result<Vec<Json>, TranslateError> = calls
            .map(|(at, call)| {
                let (Some(custom), Some(fields), true) = (call.get("custom"), call.as_object(), is_custom(call)) else {
                    return Ok(call.clone());
                };
                let path = format!("messages[{index}].tool_calls[{at}].custom");
                let input_path = format!("{path}.input");
                let input = custom.get("input").ok_or_else(|| not_a_string(&input_path))?;
                let mut lowered = fields.clone();
                lowered.retain(|key, _| key != "type" && key != "custom");
                lowered.set("type", "function");
                let function = json!({
                    "name": self.wire_by_original[name(Some(custom), &path)?].as_str(),
                    "arguments": wrap_input(input, &input_path, unspiller)?,
                });
                lowered.set("function", function);
                Ok(lowered.into())
            })
            .collect();
        let mut lowered = message.clone();
        if let Some(message) = lowered.as_object_mut() {
            message.set("tool_calls", calls?);
        }
        Ok(lowered)
    }
}

/// `lowerOpenAIChatCompletionsCustomTools`: the payload with its custom tools,
/// their selectors and past calls as functions, and what makes the calls in the
/// answer custom ones again. `None` for a payload without any. Reads spilled
/// texts, so it may block.
pub fn lower_chat_custom_tools(
    payload: &Json,
    files: &FileStore,
) -> Result<Option<(Json, ChatRestorer)>, TranslateError> {
    let Some(fields) = payload.as_object().filter(|_| states_custom_tools(payload)) else {
        return Ok(None);
    };
    let plan = Plan::new(payload)?;
    let mut lowered = fields.clone();
    if let Some(tools) = fields.get("tools").and_then(Json::as_array) {
        let tools = tools.iter().enumerate().map(|(index, tool)| plan.tool(tool, index));
        lowered.set("tools", tools.collect::<Result<Vec<_>, _>>()?);
    }
    if let Some(choice) = fields.get("tool_choice") {
        lowered.set("tool_choice", plan.choice(choice)?);
    }
    let mut unspiller = Unspiller::new(files);
    let messages = array(payload, "messages").iter().enumerate();
    let messages = messages.map(|(index, message)| plan.message(message, index, &mut unspiller));
    lowered.set("messages", messages.collect::<Result<Vec<_>, _>>()?);
    let original_by_wire = plan.wire_by_original.into_iter();
    let restorer = ChatRestorer {
        original_by_wire: original_by_wire.map(|(original, wire)| (wire, original)).collect(),
        choices: BTreeMap::new(),
    };
    Ok(Some((lowered.into(), restorer)))
}

/// Restores the custom calls in the chunks of one answer.
pub struct ChatRestorer {
    original_by_wire: HashMap<String, String>,
    choices: BTreeMap<Option<u64>, Choice>,
}

/// The calls of one choice, by their indices.
#[derive(Default)]
struct Choice {
    custom: BTreeMap<Option<u64>, CustomCall>,
    others: HashSet<Option<u64>>,
    /// Those that have not stated their names yet.
    unnamed: BTreeMap<Option<u64>, Vec<Json>>,
    /// The last chunk that had this choice.
    chunk: Json,
}

#[derive(Default)]
struct CustomCall {
    arguments: String,
    is_flushed: bool,
}

fn index(value: &Json) -> Option<u64> {
    value.get("index").and_then(Json::as_index)
}

fn function_field<'j>(call: &'j Json, key: &str) -> Option<&'j str> {
    call.get("function")?.get(key)?.as_str()
}

/// What a call's delta states besides what the protocol does.
fn extras(call: &Json) -> JsonObject {
    let mut extras = call.as_object().cloned().unwrap_or_default();
    extras.retain(|key, _| !matches!(key.as_str(), "index" | "id" | "type" | "function" | "custom"));
    extras
}

/// `value` with `fields` set.
fn with(value: &Json, fields: JsonObject) -> Json {
    let mut out = value.as_object().cloned().unwrap_or_default();
    out.spread(&fields);
    out.into()
}

impl Choice {
    /// The deltas to send for a list of them, or `None` if they are the same.
    fn restore(&mut self, deltas: &[Json], original_by_wire: &HashMap<String, String>) -> Option<Vec<Json>> {
        let mut has_changed = false;
        let mut out = Vec::new();
        for call in deltas {
            let at = index(call);
            if self.others.contains(&at) {
                out.push(call.clone());
                continue;
            }
            if let Some(custom) = self.custom.get_mut(&at) {
                has_changed = true;
                custom.arguments += function_field(call, "arguments").unwrap_or_default();
                let mut delta = extras(call);
                let id = call.get("id");
                if id.is_some() || !delta.is_empty() {
                    delta.spread(&json_object! { "index"?: call.get("index"), "id"?: id });
                    out.push(delta.into());
                }
                continue;
            }
            let name = function_field(call, "name").filter(|name| !name.is_empty());
            let original = name.and_then(|name| original_by_wire.get(name));
            let is_other = is_custom(call) || call.get("custom").is_some() || name.is_some() && original.is_none();
            if is_other {
                self.others.insert(at);
                if let Some(unnamed) = self.unnamed.remove(&at) {
                    has_changed = true;
                    out.extend(unnamed);
                }
                out.push(call.clone());
                continue;
            }
            has_changed = true;
            let Some(original) = original else {
                self.unnamed.entry(at).or_default().push(call.clone());
                continue;
            };
            let mut deltas = self.unnamed.remove(&at).unwrap_or_default();
            deltas.push(call.clone());
            let mut custom = CustomCall::default();
            let mut opening = JsonObject::default();
            for delta in &deltas {
                custom.arguments += function_field(delta, "arguments").unwrap_or_default();
                opening.spread(&extras(delta));
            }
            self.custom.insert(at, custom);
            opening.spread(&json_object! {
                "index"?: call.get("index"),
                "id"?: deltas.iter().rev().find_map(|delta| delta.get("id")),
                "type": "custom",
                "custom": json!({ "name": original.as_str(), "input": "" }),
            });
            out.push(opening.into());
        }
        has_changed.then_some(out)
    }

    /// `drainUnflushedCustomDeltas`.
    fn drain(&mut self) -> Vec<Json> {
        let mut out: Vec<Json> = std::mem::take(&mut self.unnamed).into_values().flatten().collect();
        for (at, call) in &mut self.custom {
            if std::mem::replace(&mut call.is_flushed, true) {
                continue;
            }
            let input = unwrap_input(&call.arguments);
            if !input.is_empty() {
                out.push(json!({ "index"?: *at, "custom": json!({ "input": input }) }));
            }
        }
        out
    }
}

/// Adds the inputs of custom calls to `deltas`, each to the one of the same call
/// if there is one.
fn merge(deltas: &mut Vec<Json>, drained: Vec<Json>) {
    for call in drained {
        let input = call.get("custom").and_then(Json::as_object);
        let same = deltas.iter_mut().find(|delta| index(delta) == index(&call));
        match (same, input) {
            (Some(delta), Some(input)) => {
                let mut custom = delta
                    .get("custom")
                    .and_then(Json::as_object)
                    .cloned()
                    .unwrap_or_default();
                custom.spread(input);
                *delta = with(delta, json_object! { "custom": custom });
            }
            _ => deltas.push(call),
        }
    }
}

/// A chunk's fields besides its choices and usage.
fn envelope(chunk: &Json) -> JsonObject {
    let mut envelope = chunk.as_object().cloned().unwrap_or_default();
    envelope.retain(|key, _| key != "choices" && key != "usage");
    envelope
}

fn calls_chunk(index: Option<&Json>, delta: JsonObject) -> Json {
    json!({ "index"?: index, "delta": delta, "finish_reason": Json::Null, "logprobs": Json::Null })
}

impl StreamRestorer for ChatRestorer {
    fn push(&mut self, event: Json, out: &mut Vec<Json>) {
        if is_error_event(&event) {
            self.choices.clear();
            out.push(event);
            return;
        }
        let mut before_finish = Vec::new();
        let mut choices = Vec::new();
        let mut has_changed = false;
        for choice in array(&event, "choices") {
            let state = self.choices.entry(index(choice)).or_default();
            state.chunk = event.clone();
            let delta = choice.get("delta").and_then(Json::as_object);
            let deltas = delta.and_then(|delta| delta.get("tool_calls")).and_then(Json::as_array);
            let restored = deltas.and_then(|deltas| state.restore(deltas, &self.original_by_wire));
            let has_restored = restored.is_some();
            let next = restored.map(|deltas| {
                let mut delta = delta.cloned().unwrap_or_default();
                delta.shift_remove("tool_calls");
                if !deltas.is_empty() {
                    delta.set("tool_calls", deltas);
                }
                delta
            });
            has_changed |= has_restored;
            let next = next.as_ref().or(delta);
            let states_more = next.is_some_and(|delta| delta.keys().any(|key| key != "tool_calls"));
            let calls = next.and_then(|delta| delta.get("tool_calls")).and_then(Json::as_array);
            let calls = calls.unwrap_or_default();
            let restated = || match next.filter(|_| has_restored) {
                Some(delta) => with(choice, json_object! { "delta": delta.clone() }),
                None => choice.clone(),
            };

            let is_terminal = terminal_finish_reason(choice).is_some();
            let drained = if is_terminal { state.drain() } else { Vec::new() };
            if !drained.is_empty() {
                has_changed = true;
                let mut merged = calls.to_vec();
                merge(&mut merged, drained);
                let mut delta = next.cloned().unwrap_or_default();
                delta.shift_remove("tool_calls");
                delta.set("tool_calls", merged);
                before_finish.push(calls_chunk(choice.get("index"), delta));
                choices.push(match states_more || !calls.is_empty() {
                    true => with(choice, json_object! { "delta": JsonObject::default() }),
                    false => restated(),
                });
                continue;
            }
            let states_logprobs = present(choice.get("logprobs")).is_some();
            if !has_restored || is_terminal || states_logprobs || states_more || !calls.is_empty() {
                choices.push(restated());
            }
        }
        if !has_changed {
            out.push(event);
            return;
        }
        if !before_finish.is_empty() {
            let mut chunk = envelope(&event);
            chunk.set("choices", before_finish);
            out.push(chunk.into());
        }
        if !choices.is_empty() || present(event.get("usage")).is_some() {
            out.push(with(&event, json_object! { "choices": choices }));
        }
    }

    fn flush(&mut self, out: &mut Vec<Json>) {
        for (index, choice) in &mut self.choices {
            let drained = choice.drain();
            if drained.is_empty() {
                continue;
            }
            let mut chunk = envelope(&choice.chunk);
            let index = index.map(Json::from);
            let delta = json_object! { "tool_calls": drained };
            chunk.set("choices", vec![calls_chunk(index.as_ref(), delta)]);
            out.push(chunk.into());
        }
    }
}
