//! The turns of a model that calls Floway's tools, as the one response that
//! the client reads. Port of `consumeTurnStreaming`, `deferHostedCallBatch`
//! and of what they share with the loop.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{Result, anyhow, bail};
use floway_json::{Json, JsonObject, ObjectExt, json};
use floway_protocols::openai_responses::{GeneratedItem, is_terminal_event};
use indexmap::IndexMap;

use super::super::usage::sum_usage;
use super::super::{kind, text};
use super::prepare::{Active, allows, is_native};
use super::{Call, Outcome, Slot};
use crate::pipelines::common::stamp::hex_id;

/// The place of an item in the output, as events state it.
type Place = Option<u64>;

fn place(event: &Json) -> Place {
    event.get("output_index").and_then(Json::as_index)
}

fn item(event: &Json) -> Json {
    event.get("item").cloned().unwrap_or_default()
}

pub fn random_id(item: GeneratedItem) -> String {
    item.id(rand::random())
}

/// `deferHostedCallBatch`. Once the model calls one of Floway's tools, calls
/// wait until the turn is over: only a complete one says whose it is, and the
/// client gets calls in order.
#[derive(Default)]
pub struct Deferral {
    is_active: bool,
    places: HashSet<Place>,
    pending: IndexMap<Place, Vec<Json>>,
}

impl Deferral {
    pub fn flush(&mut self, out: &mut Vec<Json>) {
        out.extend(self.pending.drain(..).flat_map(|(_, events)| events));
    }

    pub fn push(&mut self, event: Json, is_hosted: impl Fn(&str) -> bool, out: &mut Vec<Json>) {
        if is_terminal_event(&event) || kind(&event) == "error" {
            self.flush(out);
            out.push(event);
            return;
        }
        if kind(&event) == "response.output_item.added"
            && let Some(item) = event.get("item")
        {
            self.is_active |= kind(item) == "function_call"
                && item.get("namespace").is_none()
                && text(item, "name").is_some_and(is_hosted);
            if self.is_active && matches!(kind(item), "function_call" | "custom_tool_call") {
                self.places.insert(place(&event));
            }
        }
        match place(&event) {
            place @ Some(_) if self.places.contains(&place) => self.pending.entry(place).or_default().push(event),
            _ => out.push(event),
        }
    }
}

/// How the upstream ended a turn.
pub enum End {
    Completed,
    Failed(Option<Json>),
    Incomplete(Option<Json>),
    /// With an error event, after which there is no response.
    Error,
    /// Before there was a response.
    Nothing,
}

impl End {
    fn describe(&self) -> &'static str {
        match self {
            Self::Completed => "response.completed",
            Self::Failed(_) => "response.failed",
            Self::Incomplete(_) => "response.incomplete",
            Self::Error => "an error event",
            Self::Nothing => "a pre-shell bare error",
        }
    }
}

/// A call that runs, and the places of its two items.
pub struct Dispatched {
    pub call: Json,
    pub slot: Slot,
    pub place: u64,
    carrier_place: u64,
    carrier_id: String,
}

/// An item of the upstream that the client sees.
struct Open {
    place: u64,
    id: Option<Json>,
}

/// A call that may be one of Floway's tools.
struct Intercepted {
    added: Json,
    events: Vec<Json>,
}

/// `TurnSummary`, as far as it is known.
#[derive(Default)]
pub struct Turn {
    pub deferral: Deferral,
    pub dispatched: Vec<Dispatched>,
    pub has_client_call: bool,
    /// A call of one of Floway's tools that the request does not allow.
    has_refused: bool,
    /// Anything but reasoning.
    has_answer: bool,
    usage: Option<Json>,
    end: Option<End>,
    has_error: bool,
    open: HashMap<Place, Open>,
    intercepted: IndexMap<Place, Intercepted>,
}

impl Turn {
    /// Whether the model did nothing but call what it may not.
    pub fn has_only_refused(&self) -> bool {
        self.has_refused && !self.has_answer && !self.has_client_call
    }
}

/// `MergeState` and `HostedToolLoopState`.
pub struct Turns {
    pub active: Vec<Active>,
    pub model: Option<String>,
    /// How often the model was asked.
    pub iteration: usize,
    /// How many calls the client still allows.
    pub remaining_calls: Option<f64>,
    response_id: String,
    sequence: u64,
    next_place: u64,
    output: BTreeMap<u64, Json>,
    usage: Option<Json>,
    snapshot: Option<JsonObject>,
    /// What the first turn said of the request.
    tools: Option<Json>,
    tool_choice: Option<Json>,
    max_tool_calls: Option<Json>,
}

impl Turns {
    pub fn new(active: Vec<Active>, remaining_calls: Option<f64>) -> Self {
        Self {
            active,
            model: None,
            iteration: 1,
            remaining_calls,
            response_id: hex_id("resp_shim_"),
            sequence: 0,
            next_place: 0,
            output: BTreeMap::new(),
            usage: None,
            snapshot: None,
            tools: None,
            tool_choice: None,
            max_tool_calls: None,
        }
    }

    pub fn output(&self) -> impl Iterator<Item = &Json> {
        self.output.values()
    }

    /// The tool behind a function of this name.
    fn hosted(&self, name: &str) -> Option<&Active> {
        self.active
            .iter()
            .find(|entry| entry.name == name && !entry.tool.declared_as().is_empty())
    }

    pub fn is_hosted(&self, name: &str) -> bool {
        self.hosted(name).is_some()
    }

    /// `reserveHostedCall`: counts a call. False if there were too many before.
    fn reserve_call(&mut self) -> bool {
        match &mut self.remaining_calls {
            None => true,
            Some(remaining) if *remaining <= 0.0 => false,
            Some(remaining) => {
                *remaining -= 1.0;
                true
            }
        }
    }

    fn next_place(&mut self) -> u64 {
        self.next_place += 1;
        self.next_place - 1
    }

    pub fn stamp(&mut self, mut event: Json) -> Json {
        if let Some(event) = event.as_object_mut() {
            event.set("sequence_number", self.sequence);
        }
        self.sequence += 1;
        event
    }

    fn model(&self) -> Result<&str> {
        self.model.as_deref().ok_or_else(|| {
            anyhow!(
                "Server-tool shim cannot synthesize an OpenAI Responses envelope because upstream `response.created` did not report a `model` field."
            )
        })
    }

    /// `captureUpstreamSnapshot`.
    fn capture(&mut self, response: Option<&Json>) {
        let response = response.and_then(Json::as_object).cloned().unwrap_or_default();
        if self.iteration == 1 {
            if self.tools.is_none() {
                self.tools = response.get("tools").filter(|tools| !tools.is_null()).cloned();
            }
            self.tool_choice = response.get("tool_choice").cloned();
            self.max_tool_calls = response.get("max_tool_calls").cloned();
        }
        self.snapshot = Some(response);
    }

    fn capture_model(&mut self, response: Option<&Json>) {
        let model = response.and_then(|response| text(response, "model"));
        if let Some(model) = model.filter(|model| !model.is_empty()) {
            self.model = Some(model.to_owned());
        }
    }

    /// `restoreEchoedTools`: the tools as the client declared them. Later turns
    /// may have fewer.
    fn restore_tools(&self, response: &mut JsonObject) {
        if let Some(tools) = &self.tools {
            response.set("tools", tools.clone());
        }
        let Some(tools) = response.get_mut("tools").and_then(Json::as_array_mut) else {
            return;
        };
        for tool in tools {
            if kind(tool) != "function" || tool.get("namespace").is_some() {
                continue;
            }
            let name = text(tool, "name");
            let canonical = self
                .active
                .iter()
                .find(|entry| entry.canonical.is_some() && Some(entry.name.as_str()) == name)
                .and_then(|entry| entry.canonical.clone());
            if let Some(canonical) = canonical {
                *tool = canonical;
            }
        }
    }

    /// `restoreEchoedToolChoice`.
    fn restored_choice(&self, stated: Option<&Json>) -> Option<Json> {
        let own = self.active.iter().find_map(|entry| entry.choice.as_ref());
        own.or(stated).cloned()
    }

    /// `syntheticPrologueResponse`.
    fn prologue(&self, status: &str) -> Result<JsonObject> {
        let model = self.model()?;
        let Some(mut response) = self.snapshot.clone() else {
            bail!(
                "Server-tool shim cannot synthesize an OpenAI Responses prologue envelope before an upstream response snapshot is captured."
            );
        };
        response.set("id", self.response_id.as_str());
        response.set("object", "response");
        response.set("model", model);
        response.set("output", Vec::new());
        response.set("status", status);
        response.set("error", Json::Null);
        response.set("incomplete_details", Json::Null);
        self.restore_tools(&mut response);
        if let Some(choice) = self.restored_choice(response.get("tool_choice")) {
            response.set("tool_choice", choice);
        }
        Ok(response)
    }

    /// `synthesizeTerminalEnvelope`.
    pub fn finish(&mut self, end: End) -> Result<Json> {
        let Some(model) = self.model.clone() else {
            bail!(
                "Server-tool shim cannot synthesize an OpenAI Responses terminal envelope before upstream `response.created` reports a model."
            );
        };
        let Some(mut response) = self.snapshot.clone() else {
            bail!(
                "Server-tool shim cannot synthesize an OpenAI Responses terminal envelope before upstream `response.created` is captured."
            );
        };
        let (kind, status, reason) = match end {
            End::Incomplete(details) => (
                "response.incomplete",
                "incomplete",
                Some(("incomplete_details", details)),
            ),
            End::Completed => ("response.completed", "completed", None),
            End::Failed(error) => ("response.failed", "failed", Some(("error", error))),
            End::Error | End::Nothing => bail!("There is no response after an error"),
        };
        response.shift_remove("tool_choice");
        response.shift_remove("max_tool_calls");
        response.set("id", self.response_id.as_str());
        response.set("object", "response");
        response.set("model", model);
        response.set("status", status);
        response.set("output", self.output().cloned().collect::<Vec<_>>());
        self.restore_tools(&mut response);
        if let Some(choice) = self.restored_choice(self.tool_choice.as_ref()) {
            response.set("tool_choice", choice);
        }
        for (name, value) in [("max_tool_calls", &self.max_tool_calls), ("usage", &self.usage)] {
            if let Some(value) = value {
                response.set(name, value.clone());
            }
        }
        match reason {
            Some((name, Some(value))) => {
                response.set(name, value);
            }
            Some((name, None)) => {
                response.shift_remove(name);
            }
            None => {}
        }
        // The sequence number comes before the response.
        let mut event = self.stamp(json!({ "type": kind }));
        if let Some(event) = event.as_object_mut() {
            event.set("response", response);
        }
        Ok(event)
    }

    /// `rewriteOutputIndex`: puts an event of an item where the client has the
    /// item. False if it is of none.
    fn move_event(&mut self, turn: &mut Turn, event: &mut Json) -> bool {
        let upstream_place @ Some(_) = place(event) else {
            return false;
        };
        let open = turn.open.entry(upstream_place).or_insert_with(|| Open {
            place: self.next_place(),
            id: None,
        });
        if let Some(event) = event.as_object_mut() {
            event.set("output_index", open.place);
            if let Some(id) = &open.id
                && event.get("item_id").is_some_and(|id| id.as_str().is_some())
            {
                event.set("item_id", id.clone());
            }
        }
        true
    }

    fn item_event(&mut self, kind: &str, place: u64, item: Json) -> Json {
        self.stamp(json!({ "type": kind, "output_index": place, "item": item }))
    }

    /// An item that is complete.
    fn done(&mut self, place: u64, item: Json) -> Json {
        self.output.insert(place, item.clone());
        self.item_event("response.output_item.done", place, item)
    }

    /// An event of one of Floway's calls.
    pub fn lifecycle(&mut self, dispatched: &Dispatched, mut event: JsonObject) -> Json {
        event.set("output_index", dispatched.place);
        event.set("item_id", dispatched.slot.id.as_str());
        self.stamp(event.into())
    }

    /// The items of a call that has run.
    pub fn settle(&mut self, dispatched: &Dispatched, outcome: Outcome, sealed: &str, out: &mut Vec<Json>) {
        let carrier = json!({
            "type": "reasoning",
            "id": dispatched.carrier_id.as_str(),
            "summary": Vec::new(),
            "encrypted_content": sealed,
        });
        out.push(self.done(dispatched.carrier_place, carrier));
        for kind in outcome.end_events {
            let mut event = JsonObject::new();
            event.set("type", *kind);
            out.push(self.lifecycle(dispatched, event));
        }
        let mut item = outcome.item;
        item.set("id", dispatched.slot.id.as_str());
        out.push(self.done(dispatched.place, item.into()));
    }

    /// Takes the next event of `turn` and puts what the client sees of it into
    /// `out`.
    pub fn accept(
        &mut self,
        turn: &mut Turn,
        mut event: Json,
        input: &Json,
        choice: Option<&Json>,
        out: &mut Vec<Json>,
    ) -> Result<()> {
        let is_first = self.iteration == 1;
        let kind_of_event = kind(&event).to_owned();
        match kind_of_event.as_str() {
            "response.queued" | "response.created" => {
                let response = event.get("response");
                self.capture_model(response);
                self.capture(response);
                self.model()?;
                if is_first {
                    let status = if kind_of_event == "response.queued" {
                        "queued"
                    } else {
                        "in_progress"
                    };
                    let response = self.prologue(status)?;
                    out.push(self.stamp(json!({ "type": kind_of_event, "response": response })));
                }
            }
            "response.in_progress" => {
                if is_first {
                    let response = self.prologue("in_progress")?;
                    out.push(self.stamp(json!({ "type": kind_of_event, "response": response })));
                }
            }
            "error" => {
                turn.has_error = true;
                out.push(self.stamp(event));
            }
            "response.completed" | "response.failed" | "response.incomplete" => {
                let response = event.get("response");
                let field = |name: &str| response.and_then(|response| response.get(name)).cloned();
                turn.end = Some(match kind_of_event.as_str() {
                    "response.completed" => End::Completed,
                    "response.failed" => End::Failed(field("error")),
                    _ => End::Incomplete(field("incomplete_details")),
                });
                turn.usage = field("usage").filter(|usage| !usage.is_null());
                if self.model.is_none() && !matches!(turn.end, Some(End::Completed)) {
                    self.capture_model(response);
                }
                self.capture(response);
            }
            "response.output_item.added" => {
                let added = item(&event);
                let kind_of_item = kind(&added).to_owned();
                if is_native(&added) {
                    self.reserve_call();
                }
                if kind_of_item == "function_call" && text(&added, "name").is_some_and(|name| self.is_hosted(name)) {
                    let intercepted = Intercepted {
                        added,
                        events: Vec::new(),
                    };
                    turn.intercepted.insert(place(&event), intercepted);
                    return Ok(());
                }
                turn.has_client_call |= matches!(kind_of_item.as_str(), "function_call" | "custom_tool_call");
                turn.has_answer |= kind_of_item != "reasoning";
                let next = self.next_place();
                let mut added = added;
                let own = added
                    .get("id")
                    .filter(|id| id.as_str().is_some_and(|id| !id.is_empty()))
                    .cloned();
                let id = own.or_else(|| {
                    (kind_of_item == "message").then(|| {
                        let id = Json::from(random_id(GeneratedItem::Message));
                        if let Some(added) = added.as_object_mut() {
                            added.set("id", id.clone());
                        }
                        id
                    })
                });
                turn.open.insert(place(&event), Open { place: next, id });
                out.push(self.item_event("response.output_item.added", next, added));
            }
            "response.output_item.done" => {
                let mut done = item(&event);
                let upstream_place = place(&event);
                if let Some(intercepted) = turn.intercepted.shift_remove(&upstream_place) {
                    return self.close(turn, upstream_place, intercepted, done, input, choice, out);
                }
                let Some(open) = turn.open.get(&upstream_place) else {
                    return Ok(());
                };
                if let Some(id) = &open.id
                    && done.get("id") != Some(id)
                    && let Some(done) = done.as_object_mut()
                {
                    done.set("id", id.clone());
                }
                out.push(self.done(open.place, done));
            }
            _ => {
                let pending @ Some(_) = place(&event) else {
                    let is_noise = matches!(
                        kind_of_event.as_str(),
                        // https://github.com/openai/openai-node/blob/d77cf24d9f3885739c6cba76bc009abf0ab97428/src/lib/responses/ResponseAccumulator.ts#L382-L386
                        "ping"
                            | "keepalive"
                            | "response.function_call_arguments.delta"
                            | "response.function_call_arguments.done"
                    );
                    if !is_noise {
                        out.push(self.stamp(event));
                    }
                    return Ok(());
                };
                if let Some(intercepted) = turn.intercepted.get_mut(&pending) {
                    intercepted.events.push(event);
                    return Ok(());
                }
                if matches!(kind_of_event.as_str(), "ping" | "keepalive") {
                    return Ok(());
                }
                self.move_event(turn, &mut event);
                if (kind_of_event.ends_with(".added") || kind_of_event.ends_with(".done"))
                    && let (Some(item), Some(place)) = (event.get("item"), place(&event))
                {
                    self.output.insert(place, item.clone());
                }
                out.push(self.stamp(event));
            }
        }
        Ok(())
    }

    /// A call is complete, and it is known whether it is one of Floway's.
    #[allow(clippy::too_many_arguments)]
    fn close(
        &mut self,
        turn: &mut Turn,
        upstream_place: Place,
        intercepted: Intercepted,
        mut done: Json,
        input: &Json,
        choice: Option<&Json>,
        out: &mut Vec<Json>,
    ) -> Result<()> {
        let Intercepted { added, events } = intercepted;
        let is_same = |name: &str| done.get(name) == added.get(name);
        if kind(&done) != "function_call" || !["name", "call_id", "id"].into_iter().all(is_same) {
            bail!("Upstream changed a server-tool function identity before closing its call.");
        }
        if done.get("namespace").is_some() {
            let place = self.next_place();
            let id = done.get("id").cloned();
            turn.open.insert(upstream_place, Open { place, id });
            turn.has_client_call = true;
            let mut started = done.clone();
            if let Some(started) = started.as_object_mut() {
                started.set("arguments", "");
                started.set("status", "in_progress");
            }
            out.push(self.item_event("response.output_item.added", place, started));
            for mut event in events {
                if self.move_event(turn, &mut event) {
                    out.push(self.stamp(event));
                }
            }
            out.push(self.done(place, std::mem::take(&mut done)));
            return Ok(());
        }

        let name = text(&done, "name").unwrap_or_default();
        // Several calls may come at once, so each is counted before it runs. One
        // that is refused has no place in the output.
        if !allows(choice, name) || !self.reserve_call() {
            turn.has_refused = true;
            return Ok(());
        }
        let entry = self.hosted(name).expect("the call was intercepted for its name");
        let slot = entry.tool.start(Call {
            name,
            arguments: text(&done, "arguments").and_then(parse_arguments),
            iteration: self.iteration,
            input,
        })?;
        let place = self.next_place();
        let dispatched = Dispatched {
            call: done,
            carrier_place: place,
            place: self.next_place(),
            carrier_id: random_id(GeneratedItem::Reasoning),
            slot,
        };
        let carrier = json!({ "type": "reasoning", "id": dispatched.carrier_id.as_str(), "summary": Vec::new() });
        out.push(self.item_event("response.output_item.added", place, carrier));
        let slot = &dispatched.slot;
        let started = json!({ "type": slot.kind, "status": "in_progress", "id": slot.id.as_str() });
        out.push(self.item_event("response.output_item.added", dispatched.place, started));
        for kind in slot.start_events {
            let mut event = JsonObject::new();
            event.set("type", kind);
            out.push(self.lifecycle(&dispatched, event));
        }
        turn.dispatched.push(dispatched);
        Ok(())
    }

    /// The upstream has said all of `turn`.
    pub fn end(&mut self, turn: &mut Turn) -> Result<End> {
        self.usage = sum_usage(self.usage.as_ref(), turn.usage.as_ref());
        let failed = |message: String| {
            let error = json!({ "message": message, "code": "server_error" });
            End::Failed(Some(error))
        };
        let end = match turn.end.take() {
            Some(end) => end,
            None if turn.has_error => End::Error,
            None if self.model.is_none() => End::Nothing,
            None => failed("Upstream stream ended without a terminal event.".to_owned()),
        };
        if turn.intercepted.is_empty() {
            return Ok(end);
        }
        self.model()?;
        let places = turn.intercepted.keys();
        let places: Vec<_> = places
            .map(|place| place.map_or("undefined".to_owned(), |place| place.to_string()))
            .collect();
        Ok(failed(format!(
            "Upstream emitted {} without closing shim call items at upstream output_index {}.",
            end.describe(),
            places.join(", "),
        )))
    }

    /// The upstream broke off after the client saw a part of the response.
    pub fn is_shown(&self) -> bool {
        self.model.is_some()
    }
}

/// `parseServerToolArguments`: what the model says a tool should do, or `None`
/// if it makes no sense.
fn parse_arguments(arguments: &str) -> Option<JsonObject> {
    if arguments.is_empty() {
        return Some(JsonObject::new());
    }
    let parsed = floway_json::parse(arguments).ok();
    let parsed = parsed.or_else(|| floway_json::parse(&floway_json_repair::repair(arguments)?).ok());
    parsed?.as_object().cloned()
}
