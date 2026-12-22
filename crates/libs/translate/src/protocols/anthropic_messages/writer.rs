//! Port of `as-source/events.ts`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use floway_json::{Json, JsonObject, ObjectExt, json, json_object};
use floway_protocols::anthropic_messages::{AnthropicId, MessagesAccumulator, create_usage};
use floway_protocols::common::{Frame, split_inclusive_input_tokens};

use super::turn;
use crate::error::TranslateError;
use crate::ir::output::{
    CallId, FinishReason, ItemContent, ItemPath, ItemStatus, Output, PartContent, PartPath, ReasoningField, Record,
    TextPath, UsageField,
};
use crate::round_trip::{EmittedField, FieldKind, FragmentId, at, digest_of};
use crate::shared::{parse_object, require_object};
use crate::{EventWriter, WriteContext};

/// Clients expect a signature of base64, and the upstream gave none. This is
/// the shortest there is.
const TRANSLATED_THINKING_SIGNATURE: &str = "AA==";

/// What becomes a content block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum UnitPath {
    Item(ItemPath),
    Part(PartPath),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnitKind {
    /// The transcript, of audio.
    Text,
    Thinking,
    ToolUse,
}

struct Unit {
    kind: UnitKind,
    /// The index of its block, once that is open.
    block: Option<usize>,
    /// Text whose field is not written yet, and what it is made of.
    pending: Vec<(TextPath, Arc<str>, Vec<FragmentId>)>,
}

/// The text of a block, for the turn's sidecar.
struct BlockField {
    key: &'static str,
    field: EmittedField,
}

#[derive(Default)]
pub(super) struct Writer {
    id: String,
    started: bool,
    stop_reason: Option<&'static str>,
    units: HashMap<UnitPath, Unit>,
    /// Units that wait for their block to open, in order.
    waiting: VecDeque<UnitPath>,
    /// The turn as its client sees it.
    turn: MessagesAccumulator,
    blocks: Vec<Option<BlockField>>,
    /// The last block stays open, so that the sidecar is before its end.
    pending_stop: Option<Json>,
    /// Calls whose arguments are known to be an object.
    valid_calls: HashSet<ItemPath>,
}

pub(super) fn usage(output: &Output) -> Result<JsonObject, TranslateError> {
    let usage = output.usage.unwrap_or_default();
    let count = |field| usage.get(field).map(|count| count as f64);
    let split = split_inclusive_input_tokens(
        count(UsageField::Input).unwrap_or(0.0),
        count(UsageField::CachedInput),
        count(UsageField::CacheCreationInput),
    )?;
    let or_null = |field| count(field).map_or(Json::Null, Json::from);
    let mut out = create_usage(split.input, count(UsageField::Output).unwrap_or(0.0));
    out.set("cache_read_input_tokens", or_null(UsageField::CachedInput));
    out.set("cache_creation_input_tokens", or_null(UsageField::CacheCreationInput));
    out.set(
        "output_tokens_details",
        count(UsageField::Reasoning).map_or(Json::Null, |tokens| json!({ "thinking_tokens": tokens })),
    );
    match output.service_tier.as_deref() {
        Some("fast") => out.set("speed", "fast"),
        Some(tier) => out.set("service_tier", tier),
        None => {}
    }
    Ok(out)
}

/// The kind of the text, if its unit's block states it.
fn is_stated(kind: UnitKind, at: TextPath) -> bool {
    match kind {
        UnitKind::Text => matches!(at, TextPath::Part(_) | TextPath::AudioTranscript(_)),
        UnitKind::Thinking => matches!(at, TextPath::Reasoning(..)),
        UnitKind::ToolUse => matches!(at, TextPath::CallInput(_)),
    }
}

fn delta(kind: UnitKind, index: usize, text: &Arc<str>) -> Json {
    let delta = match kind {
        UnitKind::Text => json!({ "type": "text_delta", "text": text.clone() }),
        UnitKind::Thinking => json!({ "type": "thinking_delta", "thinking": text.clone() }),
        UnitKind::ToolUse => json!({ "type": "input_json_delta", "partial_json": text.clone() }),
    };
    json!({ "type": "content_block_delta", "index": index as u64, "delta": delta })
}

/// What a waiting unit comes to.
enum Opening {
    Wait,
    /// It states nothing.
    Skip,
    Block(Json),
}

impl Writer {
    fn emit(&mut self, event: Json, out: &mut Vec<Frame>) -> Result<(), TranslateError> {
        self.accept(&event)?;
        out.push(Frame::Event(event));
        Ok(())
    }

    fn accept(&mut self, event: &Json) -> Result<(), TranslateError> {
        self.turn
            .accept(event)
            .map_err(|error| TranslateError::stream(error.to_string()))
    }

    fn unit_of(&self, record: &Record<'_>) -> Option<UnitPath> {
        let part = record.part().map(UnitPath::Part);
        let item = record.item().map(UnitPath::Item);
        [part, item]
            .into_iter()
            .flatten()
            .find(|path| self.units.contains_key(path))
    }

    /// Queues the block that something new will become.
    fn register(&mut self, record: &Record<'_>, output: &Output) -> Result<(), TranslateError> {
        let (path, kind) = match *record {
            Record::ItemStart(item) => match &output.item(item).content {
                ItemContent::Message(_) => return Ok(()),
                ItemContent::Reasoning { .. } => (UnitPath::Item(item), UnitKind::Thinking),
                ItemContent::Call(call) if call.custom => {
                    return Err(TranslateError::stream("Messages cannot represent custom tool calls"));
                }
                ItemContent::Call(_) => (UnitPath::Item(item), UnitKind::ToolUse),
            },
            Record::PartStart(part) => (UnitPath::Part(part), UnitKind::Text),
            _ => return Ok(()),
        };
        let unit = Unit {
            kind,
            block: None,
            pending: Vec::new(),
        };
        self.units.insert(path, unit);
        self.waiting.push_back(path);
        Ok(())
    }

    fn opening(&self, path: UnitPath, output: &Output) -> Result<Opening, TranslateError> {
        let or_wait = |block: Option<Json>, open: bool| match block {
            Some(block) => Opening::Block(block),
            None if open => Opening::Wait,
            None => Opening::Skip,
        };
        let text = || json!({ "type": "text", "text": "", "citations": json!([]) });
        Ok(match path {
            UnitPath::Part(path) => {
                let part = output.part(path);
                match &part.content {
                    PartContent::Text { .. } | PartContent::Refusal(_) => Opening::Block(text()),
                    PartContent::Audio { transcript, .. } => or_wait(transcript.as_ref().map(|_| text()), part.open),
                    PartContent::Image { .. } => Opening::Skip,
                }
            }
            UnitPath::Item(path) => {
                let item = output.item(path);
                match &item.content {
                    ItemContent::Reasoning { summary, content } => {
                        let has_text = summary.is_some() || content.is_some();
                        let block = || json!({ "type": "thinking", "thinking": "", "signature": "" });
                        or_wait(has_text.then(block), item.open)
                    }
                    ItemContent::Call(call) => {
                        if call.name.is_empty() {
                            return Err(TranslateError::stream("Completed tool calls require a name"));
                        }
                        let id = match output.settled_call_id(path) {
                            Some(CallId::Known(id)) => id,
                            Some(_) => format!("{}_{}", self.id, path.item),
                            None => return Ok(Opening::Wait),
                        };
                        Opening::Block(json!({
                            "type": "tool_use",
                            "id": id,
                            "name": call.name.as_str(),
                            "input": json!({}),
                        }))
                    }
                    ItemContent::Message(_) => Opening::Skip,
                }
            }
        })
    }

    /// Opens waiting blocks in order, up to one that cannot open yet.
    fn open_blocks(&mut self, context: &mut WriteContext<'_>) -> Result<(), TranslateError> {
        while let Some(&path) = self.waiting.front() {
            let block = match self.opening(path, context.output)? {
                Opening::Wait => break,
                Opening::Skip => None,
                Opening::Block(block) => Some(block),
            };
            self.waiting.pop_front();
            let Some(block) = block else {
                self.units.remove(&path);
                continue;
            };
            if let Some(stop) = self.pending_stop.take() {
                context.out.push(Frame::Event(stop));
            }
            let index = self.blocks.len();
            let start = json!({ "type": "content_block_start", "index": index as u64, "content_block": block });
            self.emit(start, context.out)?;
            self.blocks.push(None);

            let Some(unit) = self.units.get_mut(&path) else {
                continue;
            };
            unit.block = Some(index);
            let kind = unit.kind;
            let text: String = match kind {
                UnitKind::ToolUse => unit.pending.iter().map(|(_, text, _)| &**text).collect(),
                UnitKind::Text | UnitKind::Thinking => {
                    let mut pending = std::mem::take(&mut unit.pending);
                    pending.sort_by_key(|(at, ..)| match at {
                        TextPath::Reasoning(_, field, index) => (*field, *index),
                        _ => (ReasoningField::Summary, 0),
                    });
                    let mut field = context.round_trip.references.emitted_field(FieldKind::Text);
                    for (_, text, fragments) in &pending {
                        context.round_trip.references.emit(&mut field, text, fragments)?;
                    }
                    let key = if kind == UnitKind::Text { "text" } else { "thinking" };
                    self.blocks[index] = Some(BlockField { key, field });
                    pending.iter().map(|(_, text, _)| &**text).collect()
                }
            };
            if !text.is_empty() {
                self.emit(delta(kind, index, &text.into()), context.out)?;
            }
        }
        Ok(())
    }

    fn end_unit(
        &mut self,
        path: UnitPath,
        status: Option<ItemStatus>,
        context: &mut WriteContext<'_>,
    ) -> Result<(), TranslateError> {
        // One that still waits opens later, and as in TypeScript never stops.
        let Some(index) = self.units.get(&path).and_then(|unit| unit.block) else {
            return Ok(());
        };
        let Some(Unit { kind, pending, .. }) = self.units.remove(&path) else {
            return Ok(());
        };
        let call = match path {
            UnitPath::Item(item) => context.output.call(item).map(|call| (item, call)),
            UnitPath::Part(_) => None,
        };
        let mut input = None;
        if let Some((item, call)) = call
            && status != Some(ItemStatus::Incomplete)
        {
            input = Some(parse_object(&call.input)?.stringify()?);
            self.valid_calls.insert(item);
        }
        if kind == UnitKind::Thinking {
            let signature = json!({ "type": "signature_delta", "signature": TRANSLATED_THINKING_SIGNATURE });
            let event = json!({ "type": "content_block_delta", "index": index as u64, "delta": signature });
            self.emit(event, context.out)?;
        }
        let stop = json!({ "type": "content_block_stop", "index": index as u64 });
        self.accept(&stop)?;
        if let Some((_, call)) = call {
            let input = match input {
                Some(input) => input,
                None => {
                    let block = self.turn.content_block(index as u64).unwrap_or(Json::Null);
                    require_object(block.get("input").unwrap_or(&Json::Null))?.stringify()?
                }
            };
            let references = &mut context.round_trip.references;
            let mut field = references.emitted_field(FieldKind::Json);
            if input == call.input {
                for (_, text, fragments) in &pending {
                    references.emit(&mut field, text, fragments)?;
                }
            } else {
                references.emit(&mut field, &input, &[])?;
            }
            self.blocks[index] = Some(BlockField { key: "input", field });
        }
        if self.blocks.len() > index + 1 {
            context.out.push(Frame::Event(stop));
        } else if self.pending_stop.replace(stop).is_some() {
            return Err(TranslateError::stream(
                "Messages cannot defer more than one content block stop",
            ));
        }
        Ok(())
    }

    fn finish(&mut self, context: &mut WriteContext<'_>) -> Result<(), TranslateError> {
        let result = self
            .turn
            .result()
            .map_err(|error| TranslateError::stream(error.to_string()))?;
        let content = result.get("content").and_then(Json::as_array).unwrap_or_default();
        for block in content.iter().filter(|block| turn::kind(block) == "tool_use") {
            require_object(block.get("input").unwrap_or(&Json::Null))?;
        }
        let turn = json!({ "role": "assistant", "content": content.to_vec() });
        let digest = digest_of(&turn::digest_material(&json!([turn.clone()]))?)?;
        let blocks = std::mem::take(&mut self.blocks);
        let index = blocks.len() as u64;
        let fields = blocks.into_iter().enumerate().filter_map(|(index, block)| {
            let BlockField { key, field } = block?;
            Some((at!["content", index, key], field))
        });
        let placements = turn::text_placements(&turn);
        let sidecar = context
            .round_trip
            .encode_sidecar(0, digest, &turn, &fields.collect(), &placements)?;
        let mut event = |event| context.out.push(Frame::Event(event));
        event(json!({
            "type": "content_block_start",
            "index": index,
            "content_block": turn::sidecar_block(sidecar),
        }));
        event(json!({ "type": "content_block_stop", "index": index }));
        if let Some(stop) = self.pending_stop.take() {
            event(stop);
        }
        let choice = context.output.choices.first();
        let refusal = choice.and_then(|choice| choice.refusal_details.as_ref());
        let refusal = refusal.map(|details| {
            json!({
                "type": "refusal",
                "category": &details.category,
                "explanation": &details.explanation,
            })
        });
        event(message_delta(
            self.stop_reason.or(Some("end_turn")),
            refusal,
            usage(context.output)?,
        ));
        event(json!({ "type": "message_stop" }));
        Ok(())
    }
}

fn message_delta(stop_reason: Option<&str>, stop_details: Option<Json>, usage: JsonObject) -> Json {
    json!({
        "type": "message_delta",
        "delta": json_object! {
            "stop_reason": stop_reason.map_or(Json::Null, Json::from),
            "stop_sequence": Json::Null,
            "stop_details": stop_details.unwrap_or(Json::Null),
            "container": Json::Null,
        },
        "usage": usage,
    })
}

impl EventWriter for Writer {
    fn record(&mut self, context: &mut WriteContext<'_>, record: &Record<'_>) -> Result<(), TranslateError> {
        match record {
            Record::Error(error) => {
                let event = json!({ "type": "error", "error": super::write_error(error) });
                context.out.push(Frame::Event(event));
                return Ok(());
            }
            Record::Start { id, .. } => {
                let Some(model) = &context.output.model else {
                    return Err(TranslateError::stream(
                        "Messages output requires an IR model before start",
                    ));
                };
                self.id = match id {
                    Some(id) if !id.is_empty() => (*id).to_owned(),
                    _ => AnthropicId::Message.id(context.ambient.random()),
                };
                let message = json!({
                    "id": self.id.as_str(),
                    "type": "message",
                    "role": "assistant",
                    "model": model.clone(),
                    "content": json!([]),
                    "stop_reason": Json::Null,
                    "stop_sequence": Json::Null,
                    "stop_details": Json::Null,
                    "container": Json::Null,
                    "usage": usage(context.output)?,
                });
                self.emit(json!({ "type": "message_start", "message": message }), context.out)?;
                self.started = true;
                return Ok(());
            }
            _ if !self.started => return Ok(()),
            _ => {}
        }
        let choice = match record {
            Record::ChoiceEnd { choice, .. } => Some(*choice),
            record => record.written_choice(),
        };
        if choice.is_some_and(|choice| choice != 0) {
            return Err(TranslateError::stream("Messages cannot represent multiple choices"));
        }
        match *record {
            Record::Ping => return self.emit(json!({ "type": "ping" }), context.out),
            Record::ChoiceEnd { reason, .. } => {
                self.stop_reason = Some(match reason {
                    FinishReason::Length => "max_tokens",
                    FinishReason::ToolCalls => "tool_use",
                    FinishReason::ContentFilter => "refusal",
                    FinishReason::Stop => "end_turn",
                });
                for (index, item) in context.output.choices[0].items.iter().enumerate() {
                    let path = ItemPath { choice: 0, item: index };
                    if let ItemContent::Call(call) = &item.content
                        && reason != FinishReason::Length
                        && !self.valid_calls.contains(&path)
                    {
                        parse_object(&call.input)?;
                    }
                }
                return Ok(());
            }
            Record::Usage => {
                let event = message_delta(None, None, usage(context.output)?);
                return self.emit(event, context.out);
            }
            Record::Finish(_) => return self.finish(context),
            _ => {}
        }

        self.register(record, context.output)?;
        if let Record::Append { at, text, fragments } = *record
            && let Some(path) = self.unit_of(record)
            && let Some(unit) = self.units.get_mut(&path)
            && is_stated(unit.kind, at)
        {
            match unit.block.and_then(|index| self.blocks[index].as_mut()) {
                Some(BlockField { field, .. }) => context.round_trip.references.emit(field, text, fragments)?,
                None => unit.pending.push((at, text.clone(), fragments.to_vec())),
            }
            let (kind, block) = (unit.kind, unit.block);
            if let Some(index) = block {
                self.emit(delta(kind, index, text), context.out)?;
            }
        }
        self.open_blocks(context)?;
        let status = match *record {
            Record::ItemEnd { status, .. } => status,
            Record::PartEnd(_) => None,
            _ => return Ok(()),
        };
        match self.unit_of(record) {
            Some(path) => self.end_unit(path, status, context),
            None => Ok(()),
        }
    }
}
