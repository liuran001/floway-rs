//! Port of `lowering/openai-responses/custom-tool.ts`.
//!
//! <https://github.com/openai/openai-node/blob/7423ac3e9351c46300cd094479cded5551a72eb4/src/resources/responses/responses.ts>

use std::collections::{HashMap, HashSet};

use floway_json::{Json, JsonObject, ObjectExt, Unspiller, json_object};
use floway_platform::FileStore;
use floway_protocols::openai_responses::GeneratedItem;

use super::{allocate_name, name, not_a_string, read_format, wrap_input};
use crate::Ambient;
use crate::error::TranslateError;
use crate::lowering::StreamRestorer;
use crate::shared::custom_tool::{input_schema, unwrap_input};
use crate::shared::{array, inline, kind};

/// The namespace a tool is in, and its name there.
type Scoped = (Option<String>, String);

struct CustomTool {
    namespace: Option<String>,
    original: String,
    wire: String,
    declaration: Option<Json>,
}

impl CustomTool {
    /// What stands between the namespace and the tool in a name that has both.
    fn separator(&self, qualified: &str, name: &str) -> Option<&'static str> {
        let rest = qualified.strip_prefix(self.namespace.as_deref()?)?.strip_suffix(name)?;
        ["__", "."].into_iter().find(|separator| *separator == rest)
    }
}

/// The only tool that `qualified` names, and what separates its namespace;
/// or how many tools it names.
fn find_qualified<'t>(
    qualified: &str,
    tools: &'t [CustomTool],
    name: impl Fn(&CustomTool) -> &str,
) -> Result<(&'t CustomTool, &'static str), usize> {
    let matches = tools.iter();
    let matches = matches.filter_map(|tool| Some((tool, tool.separator(qualified, name(tool))?)));
    match matches.collect::<Vec<_>>().as_slice() {
        [found] => Ok(*found),
        found => Err(found.len()),
    }
}

struct Plan {
    tools: Vec<CustomTool>,
    by_original: HashMap<Scoped, usize>,
    by_wire: HashMap<Scoped, usize>,
    /// The functions in no namespace.
    flat_functions: HashSet<String>,
    /// The names a choice may state for the functions the payload declares.
    declared_selectors: HashSet<String>,
    /// The custom tools a choice names though nothing declares them.
    undeclared_choices: HashSet<String>,
}

fn is_custom(value: &Json) -> bool {
    kind(value) == "custom"
}

fn states_tools(item: &Json) -> bool {
    matches!(kind(item), "additional_tools" | "tool_search_output")
}

fn tool_lists(payload: &Json) -> impl Iterator<Item = (&[Json], String)> {
    let late = array(payload, "input").iter().enumerate();
    let late = late.filter(|(_, item)| states_tools(item));
    let late = late.map(|(index, item)| (array(item, "tools"), format!("input[{index}].tools")));
    std::iter::once((array(payload, "tools"), "tools".to_owned())).chain(late)
}

fn has_custom(tools: &[Json]) -> bool {
    tools
        .iter()
        .any(|tool| is_custom(tool) || kind(tool) == "namespace" && array(tool, "tools").iter().any(is_custom))
}

/// The selectors of a choice between some of the tools.
fn allowed(choice: &Json) -> Option<&[Json]> {
    match kind(choice) {
        "allowed_tools" => choice.get("tools")?.as_array(),
        _ => None,
    }
}

fn states_custom_tools(payload: &Json) -> bool {
    tool_lists(payload).any(|(tools, _)| has_custom(tools))
        || array(payload, "input")
            .iter()
            .any(|item| matches!(kind(item), "custom_tool_call" | "custom_tool_call_output"))
        || payload
            .get("tool_choice")
            .is_some_and(|choice| is_custom(choice) || allowed(choice).unwrap_or_default().iter().any(is_custom))
}

fn namespace(item: &Json) -> Option<String> {
    item.get("namespace").and_then(Json::as_str).map(str::to_owned)
}

/// A tool declared at the path, in a namespace or none, that has a name.
struct Declared<'j> {
    tool: &'j Json,
    namespace: Option<&'j str>,
    path: String,
}

/// The tools of a list and of its namespaces, in order.
fn declared<'j>(tools: &'j [Json], path: &str) -> Vec<Declared<'j>> {
    let mut out = Vec::new();
    for (index, tool) in tools.iter().enumerate() {
        let path = format!("{path}[{index}]");
        if kind(tool) != "namespace" {
            let namespace = None;
            out.push(Declared { tool, namespace, path });
            continue;
        }
        let namespace = tool.get("name").and_then(Json::as_str);
        for (index, tool) in array(tool, "tools").iter().enumerate() {
            let path = format!("{path}.tools[{index}]");
            out.push(Declared { tool, namespace, path });
        }
    }
    out
}

impl Plan {
    fn new(payload: &Json) -> Result<Self, TranslateError> {
        let mut functions: HashMap<Option<String>, HashSet<String>> = HashMap::new();
        let mut taken: HashMap<Option<String>, HashSet<String>> = HashMap::new();
        let mut declared_selectors = HashSet::new();
        let mut customs: Vec<(Scoped, Option<&Json>)> = Vec::new();
        let lists: Vec<_> = tool_lists(payload).collect();
        for (tools, path) in &lists {
            for Declared { tool, namespace, path } in declared(tools, path) {
                let scope = namespace.map(str::to_owned);
                if is_custom(tool) {
                    let name = name(Some(tool), &path)?;
                    taken.entry(scope.clone()).or_default().insert(name.to_owned());
                    customs.push(((scope, name.to_owned()), Some(tool)));
                } else if let Some(name) = tool
                    .get("name")
                    .and_then(Json::as_str)
                    .filter(|_| kind(tool) == "function")
                {
                    match namespace {
                        None => declared_selectors.insert(name.to_owned()),
                        Some(namespace) => {
                            declared_selectors.insert(format!("{namespace}.{name}"));
                            declared_selectors.insert(format!("{namespace}__{name}"))
                        }
                    };
                    taken.entry(scope.clone()).or_default().insert(name.to_owned());
                    functions.entry(scope).or_default().insert(name.to_owned());
                }
            }
        }
        for (index, item) in array(payload, "input").iter().enumerate() {
            let scope = namespace(item);
            match kind(item) {
                "function_call" => {
                    if let Some(name) = item.get("name").and_then(Json::as_str) {
                        taken.entry(scope.clone()).or_default().insert(name.to_owned());
                        functions.entry(scope).or_default().insert(name.to_owned());
                    }
                }
                "custom_tool_call" => {
                    let name = name(Some(item), &format!("input[{index}]"))?;
                    taken.entry(scope.clone()).or_default().insert(name.to_owned());
                    customs.push(((scope, name.to_owned()), None));
                }
                _ => {}
            }
        }

        let mut plan = Self {
            tools: Vec::new(),
            by_original: HashMap::new(),
            by_wire: HashMap::new(),
            flat_functions: functions.get(&None).cloned().unwrap_or_default(),
            declared_selectors,
            undeclared_choices: HashSet::new(),
        };
        for ((namespace, original), declaration) in customs {
            let key = (namespace, original);
            if plan.by_original.contains_key(&key) {
                continue;
            }
            let (namespace, original) = &key;
            let taken = taken.entry(namespace.clone()).or_default();
            let wire = allocate_name(original, functions.get(namespace), taken);
            let at = plan.tools.len();
            plan.tools.push(CustomTool {
                namespace: namespace.clone(),
                original: original.clone(),
                wire: wire.clone(),
                declaration: declaration.cloned(),
            });
            plan.by_wire.insert((namespace.clone(), wire), at);
            plan.by_original.insert(key, at);
        }
        Ok(plan)
    }

    fn by_wire(&self, namespace: Option<&str>, name: &str) -> Option<&CustomTool> {
        let at = self.by_wire.get(&(namespace.map(str::to_owned), name.to_owned()));
        at.map(|at| &self.tools[*at])
    }

    fn by_original(&self, namespace: Option<&str>, name: &str) -> Option<&CustomTool> {
        let at = self.by_original.get(&(namespace.map(str::to_owned), name.to_owned()));
        at.map(|at| &self.tools[*at])
    }

    fn lower_tool(&self, tool: &Json, namespace: Option<&str>, path: &str) -> Result<Json, TranslateError> {
        let (true, Some(fields)) = (is_custom(tool), tool.as_object()) else {
            return Ok(tool.clone());
        };
        let format = read_format(tool.get("format"), Some, &format!("{path}.format"))?;
        let original = name(Some(tool), path)?;
        let wire = self
            .by_original(namespace, original)
            .map_or(original, |tool| &tool.wire);
        let mut lowered = fields.clone();
        lowered.shift_remove("format");
        lowered.set("type", "function");
        lowered.set("name", wire);
        lowered.set("parameters", input_schema(format.as_ref())?);
        lowered.set("strict", false);
        Ok(lowered.into())
    }

    fn lower_tools(&self, tools: &[Json], path: &str) -> Result<Vec<Json>, TranslateError> {
        let tools = tools.iter().enumerate().map(|(index, tool)| {
            let path = format!("{path}[{index}]");
            if kind(tool) != "namespace" {
                return self.lower_tool(tool, None, &path);
            }
            let namespace = tool.get("name").and_then(Json::as_str);
            let children = array(tool, "tools").iter().enumerate();
            let children =
                children.map(|(index, child)| self.lower_tool(child, namespace, &format!("{path}.tools[{index}]")));
            let children: Vec<Json> = children.collect::<Result<_, _>>()?;
            Ok(with_tools(tool, children))
        });
        tools.collect()
    }

    /// The declarations the client made, for those the upstream repeats.
    fn restore_tools(&self, tools: &[Json]) -> Vec<Json> {
        let restore = |tool: &Json, namespace: Option<&str>| {
            let name = tool.get("name").and_then(Json::as_str);
            let name = name.filter(|_| kind(tool) == "function");
            let declaration = name.and_then(|name| self.by_wire(namespace, name)?.declaration.as_ref());
            declaration.unwrap_or(tool).clone()
        };
        let tools = tools.iter().map(|tool| match tool.get("name").and_then(Json::as_str) {
            Some(namespace) if kind(tool) == "namespace" => {
                let children = array(tool, "tools").iter();
                with_tools(tool, children.map(|child| restore(child, Some(namespace))).collect())
            }
            _ => restore(tool, None),
        });
        tools.collect()
    }

    fn lower_choice(&mut self, choice: &Json) -> Result<Json, TranslateError> {
        let Some(selectors) = allowed(choice) else {
            return self.lower_selector(choice, "tool_choice");
        };
        let selectors = selectors.iter().enumerate();
        let selectors = selectors
            .map(|(index, selector)| self.lower_selector(selector, &format!("tool_choice.tools[{index}]")))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(with_tools(choice, selectors))
    }

    fn lower_selector(&mut self, selector: &Json, path: &str) -> Result<Json, TranslateError> {
        let name = selector.get("name").and_then(Json::as_str);
        let Some(name) = name.filter(|_| is_custom(selector)) else {
            return Ok(selector.clone());
        };
        if let Some(tool) = self.by_original(None, name) {
            return Ok(select(selector, "function", &tool.wire));
        }
        match find_qualified(name, &self.tools, |tool| &tool.original) {
            Ok((tool, separator)) => {
                let namespace = tool.namespace.as_deref().unwrap_or_default();
                let wire = format!("{namespace}{separator}{}", tool.wire);
                return Ok(select(selector, "function", &wire));
            }
            Err(0) => {}
            Err(_) => {
                let message = format!("Cannot lower ambiguous custom tool selector '{name}'.");
                return Err(TranslateError::input_at(message, path));
            }
        }
        if self.declared_selectors.contains(name) {
            let message = format!(
                "Cannot lower undeclared custom tool selector '{name}' because a function tool with the same name is \
                 declared."
            );
            return Err(TranslateError::input_at(message, path));
        }
        self.undeclared_choices.insert(name.to_owned());
        Ok(select(selector, "function", name))
    }

    fn restore_choice(&self, choice: &Json) -> Json {
        let Some(selectors) = allowed(choice) else {
            return self.restore_selector(choice);
        };
        with_tools(
            choice,
            selectors
                .iter()
                .map(|selector| self.restore_selector(selector))
                .collect(),
        )
    }

    fn restore_selector(&self, selector: &Json) -> Json {
        let name = selector.get("name").and_then(Json::as_str);
        let Some(name) = name.filter(|_| kind(selector) == "function") else {
            return selector.clone();
        };
        if let Some(tool) = self.by_wire(None, name) {
            return select(selector, "custom", &tool.original);
        }
        if let Some((tool, separator)) = self.qualified(name) {
            let namespace = tool.namespace.as_deref().unwrap_or_default();
            return select(selector, "custom", &format!("{namespace}{separator}{}", tool.original));
        }
        match self.undeclared_choices.contains(name) {
            true => select(selector, "custom", name),
            false => selector.clone(),
        }
    }

    /// The tool whose namespace and name on the wire are in one name, which is
    /// no function's.
    fn qualified(&self, name: &str) -> Option<(&CustomTool, &'static str)> {
        if self.flat_functions.contains(name) {
            return None;
        }
        find_qualified(name, &self.tools, |tool| &tool.wire).ok()
    }

    /// `resolveLoweredCall`: the index of the tool a function's call is of.
    fn called(&self, name: Option<&str>, namespace: Option<&str>) -> Option<&CustomTool> {
        let direct = self.by_wire(namespace, name?);
        direct.or_else(|| match namespace {
            None => self.qualified(name?).map(|(tool, _)| tool),
            Some(_) => None,
        })
    }

    fn lower_item(&self, item: &Json, index: usize, unspiller: &mut Unspiller<'_>) -> Result<Json, TranslateError> {
        let Some(fields) = item.as_object() else {
            return Ok(item.clone());
        };
        let path = format!("input[{index}]");
        match kind(item) {
            _ if states_tools(item) => {
                let tools = self.lower_tools(array(item, "tools"), &format!("{path}.tools"))?;
                Ok(with_tools(item, tools))
            }
            "custom_tool_call" => {
                let original = name(Some(item), &path)?;
                let tool = self.by_original(item.get("namespace").and_then(Json::as_str), original);
                let input_path = format!("{path}.input");
                let input = item.get("input").ok_or_else(|| not_a_string(&input_path))?;
                let mut lowered = fields.clone();
                lowered.retain(|key, _| !matches!(key.as_str(), "type" | "input" | "id" | "name"));
                lowered.set("type", "function_call");
                lowered.set("name", tool.map_or(original, |tool| &tool.wire));
                lowered.set("arguments", wrap_input(input, &input_path, unspiller)?);
                if let Some(id) = item.get("id") {
                    let as_function = id.as_str().and_then(|id| id.strip_prefix("ctc_"));
                    let as_function = as_function.map(|id| Json::from(format!("fc_{id}")));
                    lowered.set("id", as_function.unwrap_or_else(|| id.clone()));
                }
                Ok(lowered.into())
            }
            "custom_tool_call_output" => {
                let mut lowered = fields.clone();
                lowered.shift_remove("type");
                lowered.set("type", "function_call_output");
                Ok(lowered.into())
            }
            _ => Ok(item.clone()),
        }
    }
}

fn with_tools(value: &Json, tools: Vec<Json>) -> Json {
    with(value, json_object! { "tools": tools })
}

/// `value` with `fields` set.
fn with(value: &Json, fields: JsonObject) -> Json {
    let mut out = value.as_object().cloned().unwrap_or_default();
    out.spread(&fields);
    out.into()
}

fn select(selector: &Json, kind: &str, name: &str) -> Json {
    with(selector, json_object! { "type": kind, "name": name })
}

/// `lowerOpenAIResponsesCustomTools`: the payload with its custom tools, their
/// selectors and past calls as functions, and what makes the calls in the
/// answer custom ones again. `None` for a payload without any. Reads spilled
/// texts, so it may block.
pub fn lower_responses_custom_tools(
    payload: &Json,
    files: &FileStore,
    ambient: Ambient,
) -> Result<Option<(Json, ResponsesRestorer)>, TranslateError> {
    let Some(fields) = payload.as_object().filter(|_| states_custom_tools(payload)) else {
        return Ok(None);
    };
    let mut plan = Plan::new(payload)?;
    let mut lowered = fields.clone();
    if let Some(tools) = fields.get("tools").and_then(Json::as_array) {
        lowered.set("tools", plan.lower_tools(tools, "tools")?);
    }
    if let Some(choice) = fields.get("tool_choice") {
        lowered.set("tool_choice", plan.lower_choice(choice)?);
    }
    let mut unspiller = Unspiller::new(files);
    let input = array(payload, "input").iter().enumerate();
    let input = input.map(|(index, item)| plan.lower_item(item, index, &mut unspiller));
    lowered.set("input", input.collect::<Result<Vec<_>, _>>()?);
    let restorer = ResponsesRestorer {
        plan,
        ambient,
        calls: Vec::new(),
        by_index: HashMap::new(),
        by_id: HashMap::new(),
        next_sequence: None,
    };
    Ok(Some((lowered.into(), restorer)))
}

/// Restores the custom calls in the events of one answer.
pub struct ResponsesRestorer {
    plan: Plan,
    ambient: Ambient,
    calls: Vec<Call>,
    by_index: HashMap<Option<u64>, usize>,
    by_id: HashMap<String, usize>,
    /// The number of the next event, once the upstream has stated any.
    next_sequence: Option<u64>,
}

/// A call to a custom tool, as the upstream streams it.
struct Call {
    upstream_id: Option<String>,
    client_id: String,
    original: String,
    namespace: Option<String>,
    arguments: String,
    /// The input, once it is known whole.
    input: Option<String>,
    has_sent_input: bool,
}

fn output_index(event: &Json) -> Option<u64> {
    event.get("output_index").and_then(Json::as_index)
}

fn stated<'j>(value: &'j Json, key: &str) -> &'j str {
    inline(value.get(key)).map_or("", |text| text)
}

/// `complete`, or what its deltas came to if it is empty.
fn unwrap_whole(complete: &str, deltas: &str) -> String {
    unwrap_input(if complete.is_empty() { deltas } else { complete })
}

impl Call {
    /// `toClientCustomToolCall`.
    fn item(&self, item: &Json, input: &str) -> Json {
        let mut out = item.as_object().cloned().unwrap_or_default();
        out.retain(|key, _| !matches!(key.as_str(), "type" | "arguments" | "id" | "name" | "namespace"));
        out.spread(&json_object! {
            "type": "custom_tool_call",
            "id": self.client_id.as_str(),
            "name": self.original.as_str(),
            "namespace"?: self.namespace.as_deref(),
            "input": input,
        });
        out.into()
    }
}

impl ResponsesRestorer {
    /// The call that a function's name on the wire makes, if it is a custom
    /// tool's. Function calls have ids that start with `fc_`, custom ones with
    /// `ctc_`, and both sides may insist on it.
    fn call(&self, name: Option<&str>, namespace: Option<&str>, id: Option<&str>) -> Option<Call> {
        let tool = self.plan.called(name, namespace)?;
        let client_id = match id.unwrap_or_default() {
            "" => GeneratedItem::CustomToolCall.id(self.ambient.random()),
            id if id.starts_with("ctc_") => id.to_owned(),
            id => format!("ctc_{}", id.strip_prefix("fc_").unwrap_or(id)),
        };
        Some(Call {
            upstream_id: id.map(str::to_owned),
            client_id,
            original: tool.original.clone(),
            namespace: tool.namespace.clone(),
            arguments: String::new(),
            input: None,
            has_sent_input: false,
        })
    }

    fn call_of_item(&self, item: &Json) -> Option<Call> {
        let field = |key: &str| item.get(key).and_then(Json::as_str);
        self.call(field("name"), field("namespace"), field("id"))
    }

    fn track(&mut self, index: Option<u64>, call: Call) -> usize {
        let at = self.calls.len();
        self.by_index.insert(index, at);
        if let Some(id) = call.upstream_id.as_ref().filter(|id| !id.is_empty()) {
            self.by_id.insert(id.clone(), at);
        }
        self.calls.push(call);
        at
    }

    fn tracked(&self, index: Option<u64>, id: Option<&str>) -> Option<usize> {
        let id = id.filter(|id| !id.is_empty());
        if let Some(at) = id.and_then(|id| self.by_id.get(id)) {
            return Some(*at);
        }
        let at = *self.by_index.get(&index)?;
        let own = self.calls[at].upstream_id.as_deref();
        (id.is_none() || own.is_none() || own == id).then_some(at)
    }

    fn stamp(&mut self, event: Json) -> Json {
        let Some(next) = &mut self.next_sequence else {
            return event;
        };
        let sequence = *next;
        *next += 1;
        with(&event, json_object! { "sequence_number": sequence })
    }

    fn send_input(&mut self, at: usize, input: &str, index: Option<&Json>, out: &mut Vec<Json>) {
        let id = self.calls[at].client_id.clone();
        self.calls[at].has_sent_input = true;
        let mut send = |kind: &str, key: &str| {
            let mut event = json_object! { "type": kind, "item_id": id.as_str(), "output_index"?: index };
            event.set(key, input);
            let event = self.stamp(event.into());
            out.push(event);
        };
        if !input.is_empty() {
            send("response.custom_tool_call_input.delta", "delta");
        }
        send("response.custom_tool_call_input.done", "input");
    }

    fn restore_item(&self, item: &Json, index: Option<u64>) -> Json {
        if states_tools(item) {
            return with_tools(item, self.plan.restore_tools(array(item, "tools")));
        }
        if kind(item) != "function_call" {
            return item.clone();
        }
        let arguments = stated(item, "arguments");
        if let Some(at) = self.tracked(index, item.get("id").and_then(Json::as_str)) {
            let call = &self.calls[at];
            let input = call.input.clone();
            let input = input.unwrap_or_else(|| unwrap_whole(arguments, &call.arguments));
            return call.item(item, &input);
        }
        match self.call_of_item(item) {
            Some(call) => call.item(item, &unwrap_input(arguments)),
            None => item.clone(),
        }
    }

    fn restore_response(&self, response: &Json) -> Json {
        let output = array(response, "output").iter().enumerate();
        let output = output.map(|(index, item)| self.restore_item(item, Some(index as u64)));
        let mut restored = json_object! { "output": output.collect::<Vec<_>>() };
        if let Some(tools) = response.get("tools").and_then(Json::as_array) {
            restored.set("tools", self.plan.restore_tools(tools));
        }
        if let Some(choice) = response.get("tool_choice") {
            restored.set("tool_choice", self.plan.restore_choice(choice));
        }
        with(response, restored)
    }

    /// What `event` becomes, after what is added to `out`. `None` for one that
    /// waits.
    fn restore(&mut self, event: &Json, out: &mut Vec<Json>) -> Option<Json> {
        let index = output_index(event);
        let item = event.get("item").unwrap_or(&Json::Null);
        let with_item = |item: Json| Some(with(event, json_object! { "item": item }));
        let id = event.get("item_id").and_then(Json::as_str);
        match kind(event) {
            "response.output_item.added" | "response.output_item.done" if states_tools(item) => {
                with_item(self.restore_item(item, index))
            }
            "response.output_item.added" if kind(item) == "function_call" => {
                let Some(mut call) = self.call_of_item(item) else {
                    return Some(event.clone());
                };
                call.arguments = stated(item, "arguments").to_owned();
                let restored = call.item(item, "");
                self.track(index, call);
                with_item(restored)
            }
            "response.function_call_arguments.delta" => {
                let Some(at) = self.tracked(index, id) else {
                    return Some(event.clone());
                };
                self.calls[at].arguments += stated(event, "delta");
                None
            }
            "response.function_call_arguments.done" => {
                let tracked = self.tracked(index, id).or_else(|| {
                    let call = self.call(event.get("name").and_then(Json::as_str), None, id)?;
                    Some(self.track(index, call))
                });
                let Some(at) = tracked else {
                    return Some(event.clone());
                };
                let input = unwrap_whole(stated(event, "arguments"), &self.calls[at].arguments);
                self.send_input(at, &input, event.get("output_index"), out);
                self.calls[at].input = Some(input);
                None
            }
            "response.output_item.done" if kind(item) == "function_call" => {
                let tracked = self.tracked(index, item.get("id").and_then(Json::as_str));
                let arguments = stated(item, "arguments");
                let Some(at) = tracked else {
                    let Some(call) = self.call_of_item(item) else {
                        return Some(event.clone());
                    };
                    let at = self.track(index, call);
                    let input = unwrap_input(arguments);
                    let restored = self.calls[at].item(item, &input);
                    self.calls[at].input = Some(input);
                    return with_item(restored);
                };
                let call = &self.calls[at];
                let sent = call.input.clone().filter(|_| call.has_sent_input);
                let input = sent.unwrap_or_else(|| unwrap_whole(arguments, &call.arguments));
                if !call.has_sent_input && !call.arguments.is_empty() {
                    self.send_input(at, &input, event.get("output_index"), out);
                }
                let restored = self.calls[at].item(item, &input);
                self.calls[at].input = Some(input);
                with_item(restored)
            }
            "response.output_item.interrupted" => {
                let Some(at) = self.tracked(index, id) else {
                    return Some(event.clone());
                };
                let id = self.calls[at].client_id.as_str();
                Some(with(event, json_object! { "item_id": id }))
            }
            "response.queued"
            | "response.created"
            | "response.in_progress"
            | "response.completed"
            | "response.incomplete"
            | "response.failed" => {
                let response = event.get("response")?;
                Some(with(
                    event,
                    json_object! { "response": self.restore_response(response) },
                ))
            }
            _ => Some(event.clone()),
        }
    }
}

impl StreamRestorer for ResponsesRestorer {
    fn push(&mut self, event: Json, out: &mut Vec<Json>) {
        if event.get("sequence_number").and_then(Json::as_number).is_some() {
            self.next_sequence.get_or_insert(0);
        }
        if let Some(restored) = self.restore(&event, out) {
            let restored = self.stamp(restored);
            out.push(restored);
        }
    }

    fn flush(&mut self, _out: &mut Vec<Json>) {}
}
