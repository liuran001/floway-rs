//! Port of `as-source/{events,usage}.ts`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use floway_json::string::trim;
use floway_json::{Json, JsonObject, ObjectExt, json, json_object};
use floway_protocols::common::Frame;
use floway_protocols::openai_responses::{GeneratedItem, to_input_item};

use super::turn;
use crate::error::TranslateError;
use crate::ir::output::{
    CallId, Citation, CitationKind, FinishReason, ItemContent, ItemPath, ItemStatus, LogprobScope, Output, PartContent,
    PartPath, ReasoningField, Record, TextPath, UsageField,
};
use crate::round_trip::{EmittedField, FieldKind, Fields, FragmentId, at, digest_of};
use crate::shared::coordinates::{Mapping, TextCoordinates};
use crate::shared::{is_complete_object, parse_object, present};
use crate::{EventWriter, WriteContext};

/// The version of the digest sidecars are made with now.
const DIGEST_VERSION: u8 = 4;

/// What becomes an output item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum UnitPath {
    Item(ItemPath),
    Part(PartPath),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnitKind {
    /// Texts and refusals next to each other in one message.
    Message,
    Image,
    Reasoning,
    Call,
}

/// How far a part's citations are written.
#[derive(Debug, Clone, Copy, Default)]
struct Cited {
    seen: usize,
    written: usize,
}

struct Unit {
    kind: UnitKind,
    /// The message, reasoning or call it is, or is part of.
    item: ItemPath,
    /// Of a message or an image, in order.
    parts: Vec<PartPath>,
    cited: HashMap<PartPath, Cited>,
    coordinates: HashMap<PartPath, TextCoordinates>,
    /// What each text is made of, for the turn's sidecar.
    fields: HashMap<TextPath, EmittedField>,
    /// Pieces of text that came before the item could open.
    pending: Vec<(TextPath, Arc<str>, Vec<FragmentId>)>,
    /// Its place in the output, once it is there.
    output_index: Option<usize>,
    id: String,
    call_id: String,
    status: Option<&'static str>,
}

/// Units by their index in [`Writer::units`].
type UnitIndex = usize;

pub(super) struct Writer {
    tools: Option<Json>,
    tool_choice: Option<Json>,
    id: String,
    created: Json,
    started: bool,
    sequence: u64,
    finish_reason: FinishReason,
    units: Vec<Unit>,
    /// The unit a change of the item or part belongs to, until it ends.
    owners: HashMap<UnitPath, UnitIndex>,
    /// The units of each open message.
    messages: HashMap<usize, Vec<UnitIndex>>,
    /// Units that are not in the output yet, in order.
    waiting: VecDeque<UnitIndex>,
    output: Vec<UnitIndex>,
    /// Calls that ended with arguments that are no object, which is only
    /// right if the response was cut off.
    unfinished: Vec<UnitIndex>,
}

fn error(message: impl Into<String>) -> TranslateError {
    TranslateError::stream(message)
}

/// `usageFromIR`, or null before any count is known.
fn usage(output: &Output) -> Json {
    let Some(usage) = &output.usage else { return Json::Null };
    let input = usage.get(UsageField::Input).unwrap_or(0);
    let output = usage.get(UsageField::Output).unwrap_or(0);
    let details = json_object! {
        "cached_tokens"?: usage.get(UsageField::CachedInput),
        "cache_write_tokens"?: usage.get(UsageField::CacheCreationInput),
    };
    let reasoning = usage.get(UsageField::Reasoning);
    json!({
        "input_tokens": input,
        "output_tokens": output,
        "total_tokens": usage.get(UsageField::Total).unwrap_or(input + output),
        "input_tokens_details"?: (!details.is_empty()).then_some(details),
        "output_tokens_details"?: reasoning.map(|tokens| json!({ "reasoning_tokens": tokens })),
    })
}

/// The names of what the two kinds of reasoning text have in common.
struct ReasoningNames {
    part_added: &'static str,
    part_done: &'static str,
    delta: &'static str,
    done: &'static str,
    index: &'static str,
    part: &'static str,
}

fn reasoning_names(field: ReasoningField) -> ReasoningNames {
    match field {
        ReasoningField::Summary => ReasoningNames {
            part_added: "response.reasoning_summary_part.added",
            part_done: "response.reasoning_summary_part.done",
            delta: "response.reasoning_summary_text.delta",
            done: "response.reasoning_summary_text.done",
            index: "summary_index",
            part: "summary_text",
        },
        ReasoningField::Content => ReasoningNames {
            part_added: "response.content_part.added",
            part_done: "response.content_part.done",
            delta: "response.reasoning_text.delta",
            done: "response.reasoning_text.done",
            index: "content_index",
            part: "reasoning_text",
        },
    }
}

fn reasoning_texts(output: &Output, item: ItemPath, field: ReasoningField) -> &[String] {
    match (&output.item(item).content, field) {
        (ItemContent::Reasoning { summary: texts, .. }, ReasoningField::Summary)
        | (ItemContent::Reasoning { content: texts, .. }, ReasoningField::Content) => {
            texts.as_deref().unwrap_or_default()
        }
        _ => &[],
    }
}

impl Unit {
    fn new(kind: UnitKind, item: ItemPath) -> Self {
        Self {
            kind,
            item,
            parts: Vec::new(),
            cited: HashMap::new(),
            coordinates: HashMap::new(),
            fields: HashMap::new(),
            pending: Vec::new(),
            output_index: None,
            id: String::new(),
            call_id: String::new(),
            status: None,
        }
    }

    /// An event about the item. The members `content` adds come last.
    fn event(&self, kind: &str, content: JsonObject) -> Json {
        json!({
            "type": kind,
            "item_id": self.id.as_str(),
            "output_index": self.output_index.unwrap_or_default() as u64,
            ..&content
        })
    }

    fn content_index(&self, part: PartPath) -> u64 {
        let index = self.parts.iter().position(|known| *known == part);
        index.unwrap_or_default() as u64
    }

    fn reasoning_event(&self, kind: &str, field: ReasoningField, index: usize, key: &str, value: Json) -> Json {
        let mut content = JsonObject::new();
        content.set(reasoning_names(field).index, index as u64);
        content.set(key, value);
        self.event(kind, content)
    }

    fn reasoning_part(field: ReasoningField, text: &str) -> Json {
        json!({ "type": reasoning_names(field).part, "text": text })
    }

    fn append(
        &mut self,
        at: TextPath,
        text: &str,
        fragments: &[FragmentId],
        context: &mut WriteContext<'_>,
    ) -> Result<(), TranslateError> {
        let references = &mut context.round_trip.references;
        let field = self.fields.entry(at);
        let field = field.or_insert_with(|| references.emitted_field(FieldKind::Text));
        references.emit(field, text, fragments)
    }

    /// Notes that all of a part's citations are seen, and `added` more written.
    fn cited(&mut self, path: PartPath, written: usize, added: usize, output: &Output) {
        let seen = match &output.part(path).content {
            PartContent::Text { annotations, .. } => annotations.iter().flatten().map(Vec::len).sum(),
            _ => 0,
        };
        let written = written + added;
        self.cited.insert(path, Cited { seen, written });
    }

    /// Citations from the one at `from`, as far as the protocol has them.
    fn annotations(&mut self, output: &Output, path: PartPath, from: usize) -> Result<Vec<Json>, TranslateError> {
        let PartContent::Text { text, annotations } = &output.part(path).content else {
            return Ok(Vec::new());
        };
        let citations = annotations.iter().flatten().flatten().skip(from);
        let mut out = Vec::new();
        for Citation {
            kind,
            source,
            label,
            text_range,
            ..
        } in citations
        {
            let (Some(source), Some(range)) = (present(source.as_ref()), text_range) else {
                continue;
            };
            if *kind == CitationKind::Document {
                continue;
            }
            let coordinates = self.coordinates.entry(path);
            let coordinates = coordinates.or_insert_with(|| TextCoordinates::new(Mapping::Utf16ToCodePoints, text));
            coordinates.assert_covers(text)?;
            let (start, end) = coordinates.wire_range(*range)?;
            out.push(json!({
                "type": "url_citation",
                "url": source,
                "title": present(label.as_ref()).unwrap_or(source),
                "start_index": start as u64,
                "end_index": end as u64,
            }));
        }
        Ok(out)
    }

    fn annotation_events(&self, path: PartPath, from: usize, annotations: Vec<Json>) -> impl Iterator<Item = Json> {
        annotations.into_iter().enumerate().map(move |(offset, annotation)| {
            let content = json_object! {
                "content_index": self.content_index(path),
                "annotation_index": (from + offset) as u64,
                "annotation": annotation,
            };
            self.event("response.output_text.annotation.added", content)
        })
    }

    fn part_added(&self, path: PartPath, output: &Output) -> Json {
        let part = match &output.part(path).content {
            PartContent::Refusal(_) => json!({ "type": "refusal", "refusal": "" }),
            _ => json!({ "type": "output_text", "text": "", "annotations": json!([]), "logprobs": json!([]) }),
        };
        let content = json_object! { "content_index": self.content_index(path), "part": part };
        self.event("response.content_part.added", content)
    }

    fn text_delta(&self, path: PartPath, text: Json, output: &Output) -> Json {
        let content_index = self.content_index(path);
        match &output.part(path).content {
            PartContent::Refusal(_) => self.event(
                "response.refusal.delta",
                json_object! { "content_index": content_index, "delta": text },
            ),
            _ => self.event(
                "response.output_text.delta",
                json_object! { "content_index": content_index, "delta": text, "logprobs": json!([]) },
            ),
        }
    }

    fn call_delta(&self, custom: bool, text: Json) -> Json {
        let kind = if custom {
            "response.custom_tool_call_input.delta"
        } else {
            "response.function_call_arguments.delta"
        };
        self.event(kind, json_object! { "delta": text })
    }

    fn call_done(&self, output: &Output) -> Json {
        let Some(call) = output.call(self.item) else {
            return Json::Null;
        };
        let input = call.input.as_str();
        if call.custom {
            self.event("response.custom_tool_call_input.done", json_object! { "input": input })
        } else {
            let content = json_object! { "arguments": input, "name": call.name.as_str() };
            self.event("response.function_call_arguments.done", content)
        }
    }

    /// `contentPart`.
    fn content_part(&mut self, path: PartPath, output: &Output) -> Result<Json, TranslateError> {
        Ok(match &output.part(path).content {
            PartContent::Refusal(refusal) => json!({ "type": "refusal", "refusal": refusal.as_str() }),
            PartContent::Text { text, .. } => {
                let scope = LogprobScope::TextPart {
                    item: path.item,
                    part: path.part,
                };
                let mut groups = output.choices[0].logprobs.iter().flatten();
                let tokens = groups.rfind(|group| group.scope == scope);
                json!({
                    "type": "output_text",
                    "text": text.as_str(),
                    "annotations": self.annotations(output, path, 0)?,
                    "logprobs": tokens.map_or_else(Vec::new, |group| group.tokens.clone()),
                })
            }
            _ => {
                return Err(error("Responses message output supports only text and refusal parts"));
            }
        })
    }

    /// `outputItem`: the item as it is when it has ended.
    fn snapshot(&mut self, output: &Output) -> Result<Json, TranslateError> {
        let status = self.status;
        let status = status.ok_or_else(|| error("Responses output snapshot requires a terminal status"))?;
        let id = self.id.clone();
        match &output.item(self.item).content {
            ItemContent::Message(_) if self.kind == UnitKind::Image => {
                let PartContent::Image { data, media_type } = &output.part(self.parts[0]).content else {
                    return Err(error("Responses image unit requires an image part"));
                };
                let format = match media_type.as_deref() {
                    Some("image/png") => Some("png"),
                    Some("image/jpeg") => Some("jpeg"),
                    Some("image/webp") => Some("webp"),
                    _ => None,
                };
                Ok(json!({
                    "type": "image_generation_call",
                    "id": id,
                    "status": status,
                    "result": data.clone(),
                    "output_format"?: format,
                }))
            }
            ItemContent::Message(_) => {
                let parts = self.parts.clone().into_iter();
                let content = parts.map(|part| self.content_part(part, output));
                let content = content.collect::<Result<Vec<_>, _>>()?;
                Ok(json!({
                    "type": "message",
                    "id": id,
                    "role": "assistant",
                    "status": status,
                    "content": content,
                }))
            }
            ItemContent::Reasoning { content, .. } => {
                let parts = |field| {
                    let texts = reasoning_texts(output, self.item, field).iter();
                    texts.map(|text| Self::reasoning_part(field, text)).collect::<Vec<_>>()
                };
                Ok(json!({
                    "type": "reasoning",
                    "id": id,
                    "status": status,
                    "summary": parts(ReasoningField::Summary),
                    "content"?: content.as_ref().map(|_| parts(ReasoningField::Content)),
                }))
            }
            ItemContent::Call(_) => Ok(self.call(status, None, output)),
        }
    }

    fn call(&self, status: &str, input: Option<&str>, output: &Output) -> Json {
        let Some(call) = output.call(self.item) else {
            return Json::Null;
        };
        let (kind, key) = if call.custom {
            ("custom_tool_call", "input")
        } else {
            ("function_call", "arguments")
        };
        let mut out = json_object! {
            "type": kind,
            "id": self.id.as_str(),
            "call_id": self.call_id.as_str(),
            "name": call.name.as_str(),
            "namespace"?: call.namespace.as_deref(),
        };
        out.set(key, input.unwrap_or(&call.input));
        out.set("status", status);
        out.into()
    }

    /// Where the item's texts are in the turn.
    fn take_fields(&mut self, index: usize, output: &Output, out: &mut Fields<EmittedField>) {
        for (at, field) in std::mem::take(&mut self.fields) {
            out.push(match at {
                TextPath::Part(part) => {
                    let content = self.content_index(part) as usize;
                    let is_refusal = matches!(output.part(part).content, PartContent::Refusal(_));
                    let key = if is_refusal { "refusal" } else { "text" };
                    (at![index, "content", content, key], field)
                }
                TextPath::Reasoning(_, ReasoningField::Summary, text) => (at![index, "summary", text, "text"], field),
                TextPath::Reasoning(_, ReasoningField::Content, text) => (at![index, "content", text, "text"], field),
                TextPath::CallInput(call) => {
                    let is_custom = output.call(call).is_some_and(|call| call.custom);
                    (at![index, if is_custom { "input" } else { "arguments" }], field)
                }
                TextPath::AudioData(_) | TextPath::AudioTranscript(_) => continue,
            });
        }
    }
}

impl Writer {
    pub(super) fn new(tools: Option<Json>, tool_choice: Option<Json>) -> Self {
        Self {
            tools,
            tool_choice,
            id: String::new(),
            created: Json::Null,
            started: false,
            sequence: 0,
            finish_reason: FinishReason::Stop,
            units: Vec::new(),
            owners: HashMap::new(),
            messages: HashMap::new(),
            waiting: VecDeque::new(),
            output: Vec::new(),
            unfinished: Vec::new(),
        }
    }

    fn emit(&mut self, mut event: Json, out: &mut Vec<Frame>) {
        if let Some(event) = event.as_object_mut() {
            event.set("sequence_number", self.sequence);
        }
        self.sequence += 1;
        out.push(Frame::Event(event));
    }

    fn snapshots(&mut self, output: &Output) -> Result<Vec<Json>, TranslateError> {
        let units = &mut self.units;
        self.output.iter().map(|&unit| units[unit].snapshot(output)).collect()
    }

    fn response(&self, status: &str, items: Vec<Json>, output: &Output) -> JsonObject {
        let reason = match self.finish_reason {
            FinishReason::ContentFilter => "content_filter",
            _ => "max_output_tokens",
        };
        json_object! {
            "id": self.id.as_str(),
            "object": "response",
            "created_at": &self.created,
            "model": output.model.clone().unwrap_or_default(),
            "status": status,
            "output": items,
            "usage": usage(output),
            "error": Json::Null,
            "incomplete_details": if status == "incomplete" { json!({ "reason": reason }) } else { Json::Null },
            "service_tier"?: output.service_tier.clone(),
            "tools"?: self.tools.as_ref(),
            "tool_choice"?: self.tool_choice.as_ref(),
        }
    }

    fn start(&mut self, created: Option<&Json>, context: &mut WriteContext<'_>) -> Result<(), TranslateError> {
        if context.output.model.is_none() {
            return Err(error("Responses output requires an IR model before start"));
        }
        // An upstream's id is not one a client could refer to.
        self.id = turn::response_id(context.ambient.random());
        self.created = present(created)
            .cloned()
            .unwrap_or_else(|| (context.ambient.now)().into());
        self.started = true;
        for kind in ["response.created", "response.in_progress"] {
            let response = self.response("in_progress", Vec::new(), context.output);
            self.emit(json!({ "type": kind, "response": response }), context.out);
        }
        Ok(())
    }

    fn add(&mut self, path: UnitPath, unit: Unit) -> UnitIndex {
        let index = self.units.len();
        self.units.push(unit);
        self.owners.insert(path, index);
        self.waiting.push_back(index);
        index
    }

    /// Queues the output item that something new will become, or be part of.
    fn register(&mut self, record: &Record<'_>, output: &Output) {
        match *record {
            Record::ItemStart(item) => {
                let kind = match &output.item(item).content {
                    ItemContent::Message(_) => return,
                    ItemContent::Reasoning { .. } => UnitKind::Reasoning,
                    ItemContent::Call(_) => UnitKind::Call,
                };
                self.add(UnitPath::Item(item), Unit::new(kind, item));
            }
            Record::PartStart(path) => {
                let is_text = |path| {
                    let content = &output.part(path).content;
                    matches!(content, PartContent::Text { .. } | PartContent::Refusal(_))
                };
                if is_text(path) {
                    let last = self.messages.get(&path.item).and_then(|units| units.last().copied());
                    let previous = path.part.checked_sub(1).map(|part| PartPath { part, ..path });
                    let index = match last.filter(|_| previous.is_some_and(is_text)) {
                        Some(index) => index,
                        None => {
                            let index = self.add(UnitPath::Part(path), Unit::new(UnitKind::Message, path.item()));
                            self.messages.entry(path.item).or_default().push(index);
                            index
                        }
                    };
                    self.units[index].parts.push(path);
                    self.owners.insert(UnitPath::Part(path), index);
                } else if matches!(output.part(path).content, PartContent::Image { .. }) {
                    let mut unit = Unit::new(UnitKind::Image, path.item());
                    unit.parts.push(path);
                    self.add(UnitPath::Part(path), unit);
                }
            }
            _ => {}
        }
    }

    fn owner(&self, record: &Record<'_>) -> Option<UnitIndex> {
        let part = record.part().map(UnitPath::Part);
        let item = record.item().map(UnitPath::Item);
        let mut paths = part.into_iter().chain(item);
        paths.find_map(|path| self.owners.get(&path).copied())
    }

    /// The item as it is announced, and the events that state what is known
    /// of its content.
    fn open(&mut self, index: UnitIndex, context: &mut WriteContext<'_>) -> Result<(Json, Vec<Json>), TranslateError> {
        let output = context.output;
        let unit = &mut self.units[index];
        let mut events = Vec::new();
        for (at, text, fragments) in std::mem::take(&mut unit.pending) {
            unit.append(at, &text, &fragments, context)?;
        }
        let id = |item: GeneratedItem| item.id(context.ambient.random());
        let added = match unit.kind {
            UnitKind::Message => {
                unit.id = id(GeneratedItem::Message);
                for path in unit.parts.clone() {
                    events.push(unit.part_added(path, output));
                    let text = output.text(TextPath::Part(path)).unwrap_or_default();
                    if !text.is_empty() {
                        events.push(unit.text_delta(path, text.into(), output));
                    }
                    let annotations = unit.annotations(output, path, 0)?;
                    unit.cited(path, 0, annotations.len(), output);
                    events.extend(unit.annotation_events(path, 0, annotations));
                }
                json!({
                    "type": "message",
                    "id": unit.id.as_str(),
                    "role": "assistant",
                    "status": "in_progress",
                    "content": json!([]),
                })
            }
            UnitKind::Image => {
                unit.id = id(GeneratedItem::ImageGenerationCall);
                json!({
                    "type": "image_generation_call",
                    "id": unit.id.as_str(),
                    "status": "in_progress",
                    "result": Json::Null,
                })
            }
            UnitKind::Reasoning => {
                unit.id = id(GeneratedItem::Reasoning);
                for field in [ReasoningField::Summary, ReasoningField::Content] {
                    let names = reasoning_names(field);
                    for (part, text) in reasoning_texts(output, unit.item, field).iter().enumerate() {
                        let empty = Unit::reasoning_part(field, "");
                        events.push(unit.reasoning_event(names.part_added, field, part, "part", empty));
                        if !text.is_empty() {
                            let text = text.as_str().into();
                            events.push(unit.reasoning_event(names.delta, field, part, "delta", text));
                        }
                    }
                }
                let has_content = matches!(
                    output.item(unit.item).content,
                    ItemContent::Reasoning { content: Some(_), .. }
                );
                json!({
                    "type": "reasoning",
                    "id": unit.id.as_str(),
                    "status": "in_progress",
                    "summary": json!([]),
                    "content"?: has_content.then(|| json!([])),
                })
            }
            UnitKind::Call => {
                let call = output
                    .call(unit.item)
                    .ok_or_else(|| error("Responses tool opening requires a tool unit"))?;
                unit.id = id(if call.custom {
                    GeneratedItem::CustomToolCall
                } else {
                    GeneratedItem::FunctionCall
                });
                unit.call_id = match output.settled_call_id(unit.item) {
                    Some(CallId::Known(call_id)) => call_id,
                    _ => id(GeneratedItem::FunctionCall),
                };
                if !call.input.is_empty() {
                    events.push(unit.call_delta(call.custom, call.input.as_str().into()));
                }
                unit.call("in_progress", Some(""), output)
            }
        };
        Ok((added, events))
    }

    /// Puts waiting items into the output in order, up to a call whose id may
    /// still come. Returns those it added.
    fn open_waiting(&mut self, context: &mut WriteContext<'_>) -> Result<HashSet<UnitIndex>, TranslateError> {
        let mut opened = HashSet::new();
        let mut events = Vec::new();
        while let Some(&index) = self.waiting.front() {
            let unit = &mut self.units[index];
            if unit.kind == UnitKind::Call {
                let call = context.output.call(unit.item);
                if call.is_none_or(|call| call.name.is_empty()) {
                    return Err(error("Completed tool calls require a name"));
                }
                if context.output.settled_call_id(unit.item).is_none() {
                    break;
                }
            }
            self.waiting.pop_front();
            let output_index = self.output.len();
            unit.output_index = Some(output_index);
            let (added, content) = self.open(index, context)?;
            events.push(json!({
                "type": "response.output_item.added",
                "output_index": output_index as u64,
                "item": added,
            }));
            events.extend(content);
            self.output.push(index);
            opened.insert(index);
        }
        for event in events {
            self.emit(event, context.out);
        }
        Ok(opened)
    }

    /// Writes a change of an item that was in the output before it.
    fn change(
        &mut self,
        index: UnitIndex,
        record: &Record<'_>,
        context: &mut WriteContext<'_>,
    ) -> Result<(), TranslateError> {
        let output = context.output;
        let unit = &mut self.units[index];
        match (unit.kind, *record) {
            (UnitKind::Message, Record::PartStart(path)) => {
                let event = unit.part_added(path, output);
                self.emit(event, context.out);
            }
            (
                UnitKind::Message,
                Record::Append {
                    at: TextPath::Part(path),
                    text,
                    ..
                },
            ) => {
                if let Some(coordinates) = unit.coordinates.get_mut(&path) {
                    coordinates.append(text);
                }
                let event = unit.text_delta(path, text.clone().into(), output);
                self.emit(event, context.out);
            }
            (UnitKind::Message, Record::Annotations(path) | Record::Annotation(path, _)) => {
                let Cited { seen, written } = unit.cited.get(&path).copied().unwrap_or_default();
                let annotations = unit.annotations(output, path, seen)?;
                unit.cited(path, written, annotations.len(), output);
                let events: Vec<Json> = unit.annotation_events(path, written, annotations).collect();
                for event in events {
                    self.emit(event, context.out);
                }
            }
            (UnitKind::Reasoning, Record::TextStart(TextPath::Reasoning(_, field, part))) => {
                let empty = Unit::reasoning_part(field, "");
                let event = unit.reasoning_event(reasoning_names(field).part_added, field, part, "part", empty);
                self.emit(event, context.out);
            }
            (
                UnitKind::Reasoning,
                Record::Append {
                    at: TextPath::Reasoning(_, field, part),
                    text,
                    ..
                },
            ) => {
                let text = text.clone().into();
                let event = unit.reasoning_event(reasoning_names(field).delta, field, part, "delta", text);
                self.emit(event, context.out);
            }
            (UnitKind::Call, Record::Append { text, .. }) => {
                let custom = output.call(unit.item).is_some_and(|call| call.custom);
                let event = unit.call_delta(custom, text.clone().into());
                self.emit(event, context.out);
            }
            _ => {}
        }
        Ok(())
    }

    /// Writes the end of an item, and forgets it.
    fn end(
        &mut self,
        index: UnitIndex,
        status: &'static str,
        context: &mut WriteContext<'_>,
    ) -> Result<(), TranslateError> {
        let unit = &mut self.units[index];
        unit.status = Some(status);
        let item = unit.snapshot(context.output)?;
        let event = json!({
            "type": "response.output_item.done",
            "output_index": unit.output_index.unwrap_or_default() as u64,
            "item": item,
        });
        self.owners.remove(&UnitPath::Item(unit.item));
        for part in &unit.parts {
            self.owners.remove(&UnitPath::Part(*part));
        }
        self.emit(event, context.out);
        Ok(())
    }

    fn end_part(
        &mut self,
        path: PartPath,
        owner: Option<UnitIndex>,
        context: &mut WriteContext<'_>,
    ) -> Result<(), TranslateError> {
        let output = context.output;
        if let PartContent::Audio { data, transcript, .. } = &output.part(path).content {
            let ends = [
                (data, "response.audio.done"),
                (transcript, "response.audio.transcript.done"),
            ];
            for (_, kind) in ends.into_iter().filter(|(text, _)| text.is_some()) {
                self.emit(json!({ "type": kind }), context.out);
            }
            return Ok(());
        }
        let Some(index) = owner.filter(|&index| self.units[index].output_index.is_some()) else {
            return Ok(());
        };
        let unit = &mut self.units[index];
        match unit.kind {
            UnitKind::Image => return self.end(index, "completed", context),
            UnitKind::Message => {}
            UnitKind::Reasoning | UnitKind::Call => return Ok(()),
        }
        let content_index = unit.content_index(path);
        let part = unit.content_part(path, output)?;
        let (kind, content) = match part.get("refusal") {
            Some(refusal) => (
                "response.refusal.done",
                json_object! { "content_index": content_index, "refusal": refusal },
            ),
            None => (
                "response.output_text.done",
                json_object! {
                    "content_index": content_index,
                    "text"?: part.get("text"),
                    "logprobs"?: part.get("logprobs"),
                },
            ),
        };
        let text_done = unit.event(kind, content);
        let part_done = unit.event(
            "response.content_part.done",
            json_object! { "content_index": content_index, "part": part },
        );
        self.emit(text_done, context.out);
        self.emit(part_done, context.out);
        Ok(())
    }

    fn end_item(
        &mut self,
        item: ItemPath,
        status: Option<ItemStatus>,
        owner: Option<UnitIndex>,
        context: &mut WriteContext<'_>,
    ) -> Result<(), TranslateError> {
        let output = context.output;
        let ending = match &output.item(item).content {
            ItemContent::Message(_) => self.messages.remove(&item.item).unwrap_or_default(),
            _ => owner.into_iter().collect(),
        };
        for index in ending {
            let unit = &self.units[index];
            if unit.output_index.is_none() {
                continue;
            }
            match unit.kind {
                UnitKind::Call => {
                    let is_unfinished =
                        |call: &crate::ir::output::OutputCall| !call.custom && !is_complete_object(&call.input);
                    if status.is_none() && output.call(item).is_some_and(is_unfinished) {
                        self.unfinished.push(index);
                        continue;
                    }
                    let event = unit.call_done(output);
                    self.emit(event, context.out);
                }
                UnitKind::Reasoning => {
                    let mut events = Vec::new();
                    for field in [ReasoningField::Summary, ReasoningField::Content] {
                        let names = reasoning_names(field);
                        for (part, text) in reasoning_texts(output, item, field).iter().enumerate() {
                            let stated = text.as_str().into();
                            events.push(unit.reasoning_event(names.done, field, part, "text", stated));
                            let stated = Unit::reasoning_part(field, text);
                            events.push(unit.reasoning_event(names.part_done, field, part, "part", stated));
                        }
                    }
                    for event in events {
                        self.emit(event, context.out);
                    }
                }
                UnitKind::Message | UnitKind::Image => {}
            }
            let status = match status {
                Some(ItemStatus::Incomplete) => "incomplete",
                _ => "completed",
            };
            self.end(index, status, context)?;
        }
        Ok(())
    }

    fn end_choice(&mut self, reason: FinishReason, context: &mut WriteContext<'_>) -> Result<(), TranslateError> {
        self.finish_reason = reason;
        let was_cut_off = reason == FinishReason::Length;
        for index in std::mem::take(&mut self.unfinished) {
            let unit = &self.units[index];
            if let Some(call) = context.output.call(unit.item)
                && !was_cut_off
            {
                parse_object(&call.input)?;
            }
            let event = unit.call_done(context.output);
            self.emit(event, context.out);
            self.end(index, if was_cut_off { "incomplete" } else { "completed" }, context)?;
        }
        Ok(())
    }

    /// Writes a token's log probability of text that is written already.
    fn logprob(
        &mut self,
        (choice, group, token): (usize, usize, usize),
        context: &mut WriteContext<'_>,
    ) -> Result<(), TranslateError> {
        let Some(group) = context.output.choices[choice]
            .logprobs
            .as_ref()
            .map(|groups| &groups[group])
        else {
            return Ok(());
        };
        let LogprobScope::TextPart { item, part } = group.scope else {
            return Ok(());
        };
        let path = PartPath { choice, item, part };
        let owner = self.owners.get(&UnitPath::Part(path)).map(|&index| &self.units[index]);
        let is_written = |unit: &&Unit| unit.output_index.is_some() && unit.kind == UnitKind::Message;
        let Some(unit) = owner.filter(is_written) else {
            return Ok(());
        };
        let token = &group.tokens[token];
        let is_text = token.get("token").is_some_and(|token| token.as_text().is_some());
        if !is_text || token.get("logprob").and_then(Json::as_number).is_none() {
            return Err(error("Responses logprob token requires a token"));
        }
        if !context.output.is_part_open(path) {
            return Err(error("output IR log probability arrived after its part"));
        }
        let content = json_object! {
            "content_index": unit.content_index(path),
            "delta": "",
            "logprobs": json!([token]),
        };
        let event = unit.event("response.output_text.delta", content);
        self.emit(event, context.out);
        Ok(())
    }

    fn finish(&mut self, status: ItemStatus, context: &mut WriteContext<'_>) -> Result<(), TranslateError> {
        let output = context.output;
        let mut items = self.snapshots(output)?;
        let choice = output.choices.first();
        let refusal = choice.and_then(|choice| choice.refusal_details.as_ref());
        let policy = refusal.and_then(|details| Some((details.category.as_str()?, details.explanation.as_str())));
        if let Some((category @ ("cyber" | "bio"), explanation)) = policy {
            let stated = explanation.filter(|text| !trim(text).is_empty());
            let message = stated.map_or_else(
                || format!("The upstream declined this request under the {category} policy category."),
                str::to_owned,
            );
            let mut response = self.response("failed", items, output);
            let code = format!("{category}_policy");
            response.set("error", json!({ "code": code, "message": message }));
            self.emit(json!({ "type": "response.failed", "response": response }), context.out);
            return Ok(());
        }
        let is_complete = status == ItemStatus::Completed && self.finish_reason != FinishReason::ContentFilter;
        let status = if is_complete { "completed" } else { "incomplete" };

        let native: Json = items.clone().into();
        let digest = digest_of(&turn::digest_material(&native, DIGEST_VERSION))?;
        let input: Json = items.iter().filter_map(to_input_item).collect::<Vec<_>>().into();
        let mut fields = Fields::new();
        for (index, &unit) in self.output.iter().enumerate() {
            self.units[unit].take_fields(index, output, &mut fields);
        }
        let placements = turn::text_placements(&input);
        let sidecar = context
            .round_trip
            .encode_sidecar(0, digest, &input, &fields, &placements)?;
        let id = GeneratedItem::Reasoning.id(context.ambient.random());
        let sidecar = turn::sidecar_item(id, sidecar);
        let output_index = items.len() as u64;
        for kind in ["response.output_item.added", "response.output_item.done"] {
            let event = json!({ "type": kind, "output_index": output_index, "item": &sidecar });
            self.emit(event, context.out);
        }
        items.push(sidecar);
        let response = self.response(status, items, output);
        let event = json!({ "type": format!("response.{status}"), "response": response });
        self.emit(event, context.out);
        Ok(())
    }
}

impl EventWriter for Writer {
    fn record(&mut self, context: &mut WriteContext<'_>, record: &Record<'_>) -> Result<(), TranslateError> {
        match *record {
            Record::Error(stated) => {
                self.emit(turn::write_error(stated).into(), context.out);
                return Ok(());
            }
            Record::Start { created, .. } => return self.start(created, context),
            _ if !self.started => return Ok(()),
            _ => {}
        }
        let choice = match record {
            Record::ChoiceEnd { choice, .. } => Some(*choice),
            record => record.written_choice(),
        };
        if choice.is_some_and(|choice| choice != 0) {
            return Err(error("Responses cannot represent multiple choices"));
        }
        if let Record::ChoiceEnd { reason, .. } = *record {
            return self.end_choice(reason, context);
        }

        self.register(record, context.output);
        let owner = self.owner(record);
        if let (Some(index), Record::Append { at, text, fragments }) = (owner, *record) {
            let unit = &mut self.units[index];
            if unit.output_index.is_some() {
                unit.append(at, text, fragments, context)?;
            } else {
                unit.pending.push((at, text.clone(), fragments.to_vec()));
            }
        }
        let opened = self.open_waiting(context)?;
        if let Some(index) = owner.filter(|index| !opened.contains(index))
            && self.units[index].output_index.is_some()
        {
            self.change(index, record, context)?;
        }
        match *record {
            Record::Logprob { choice, group, token } => self.logprob((choice, group, token), context),
            Record::PartEnd(path) => self.end_part(path, owner, context),
            Record::ItemEnd { item, status } => self.end_item(item, status, owner, context),
            Record::Append { at, text, .. } => {
                let kind = match at {
                    TextPath::AudioData(_) => "response.audio.delta",
                    TextPath::AudioTranscript(_) => "response.audio.transcript.delta",
                    _ => return Ok(()),
                };
                self.emit(json!({ "type": kind, "delta": text.clone() }), context.out);
                Ok(())
            }
            Record::Finish(status) => self.finish(status, context),
            _ => Ok(()),
        }
    }
}
