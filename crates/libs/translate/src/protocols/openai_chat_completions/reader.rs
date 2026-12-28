//! Port of `as-target/{events,usage,error}.ts`.

use std::sync::Arc;

use floway_json::{Json, JsonObject, json, json_object, string};
use floway_protocols::common::{Frame, split_inclusive_input_tokens};
use floway_protocols::openai_chat_completions::{
    ChatCompletionsAccumulator, terminal_finish_reason, to_input_assistant_message,
};
use indexmap::IndexMap;

use super::turn::REASONING_FIELDS;
use crate::compose::ToolNames;
use crate::error::TranslateError;
use crate::ir::output::{
    CallId, Citation, CitationKind, FinishReason, Ir, ItemContent, ItemPath, ItemStatus, LogprobScope, OutputCall,
    PartContent, PartPath, ReasoningField, TextPath, UsageField,
};
use crate::protocols::EventReader;
use crate::round_trip::{FieldKind, Fields, FragmentId, ReadField, at};
use crate::shared::coordinates::{Mapping, TextCoordinates};
use crate::shared::schema_envelope::unwrap_arguments;
use crate::shared::{api_error, array, inline, kind, present, token_count};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolKind {
    Function,
    /// Its arguments are in an envelope.
    Enveloped,
    Custom,
}

/// Which call of a message a delta is of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ToolKey {
    /// The message's `function_call`, which has no index or id.
    Legacy,
    Unindexed,
    Index(u64),
}

struct Tool {
    /// Opens with the call's name, which clients need first and some
    /// upstreams send late.
    ///
    /// <https://github.com/openai/openai-node/blob/7423ac3e9351c46300cd094479cded5551a72eb4/src/lib/ChatCompletionStream.ts#L2059-L2107>
    /// <https://github.com/vercel/ai/blob/ba05943b69ad070558bb5bc912da99ec66d7d263/packages/provider-utils/src/streaming-tool-call-tracker.ts#L356-L395>
    item: Option<ItemPath>,
    id: Option<String>,
    id_is_stated: bool,
    name: String,
    kind: ToolKind,
    /// Input that waits for the name, or for the end of its envelope.
    pending: String,
    pending_fragments: Vec<FragmentId>,
    /// The input as the upstream's message has it, and whether that is a
    /// custom tool's.
    field: Option<(bool, ReadField)>,
}

/// A text of the message's own, or the place of its calls among them.
enum MessageField {
    Text(&'static str, ReadField),
    LegacyArguments(ReadField),
    ToolCalls,
}

/// Where a part's text is in all of the choice's.
struct TextSegment {
    part: PartPath,
    start: usize,
    end: usize,
}

#[derive(Default)]
struct LogprobOwner {
    part: Option<PartPath>,
    group: Option<usize>,
}

#[derive(Default)]
struct Choice {
    segments: Vec<TextSegment>,
    coordinates: Option<TextCoordinates>,
    annotated: Vec<PartPath>,
    /// The first name of the field that the upstream used.
    /// <https://github.com/OpenRouterTeam/docs/blob/8593a3e9d21db4ca3d4a2d92cc80ab989430e38e/guides/best-practices/reasoning-tokens.mdx#L495-L499>
    reasoning_field: Option<&'static str>,
    message: Option<ItemPath>,
    text: Option<PartPath>,
    refusal: Option<PartPath>,
    audio: Option<PartPath>,
    reasoning: Option<ItemPath>,
    tools: IndexMap<ToolKey, Tool>,
    current_tool: Option<ToolKey>,
    /// Of `content` and `refusal`.
    logprobs: [LogprobOwner; 2],
    /// In the order they arrived.
    fields: Vec<MessageField>,
    ended: bool,
    incomplete: bool,
}

pub(super) struct Reader {
    names: ToolNames,
    choices: IndexMap<u64, Choice>,
    /// The messages as the upstream states them.
    turns: ChatCompletionsAccumulator,
    started: bool,
    has_model: bool,
}

fn error(message: impl Into<String>) -> TranslateError {
    TranslateError::stream(message)
}

/// A text delta that is not empty.
fn text<'j>(object: &'j Json, key: &str) -> Option<&'j Arc<str>> {
    inline(object.get(key)).filter(|text| !text.is_empty())
}

/// What a call's delta states of the call itself.
fn call_body(call: &Json) -> Option<&Json> {
    present(call.get("custom")).or(present(call.get("function")))
}

fn has_call_content(call: &Json, body: Option<&Json>) -> bool {
    text(call, "id").is_some()
        || body.is_some_and(|body| {
            ["name", "arguments", "input"]
                .iter()
                .any(|key| text(body, key).is_some())
        })
}

fn has_content(choice: &Json, delta: &Json) -> bool {
    let reasoning = reasoning_field(delta).is_some_and(|field| text(delta, field).is_some());
    let legacy = present(delta.get("function_call"));
    let logprobs = choice.get("logprobs").unwrap_or(&Json::Null);
    reasoning
        || text(delta, "content").is_some()
        || text(delta, "refusal").is_some()
        || present(delta.get("audio")).is_some()
        || !array(delta, "annotations").is_empty()
        || array(delta, "tool_calls")
            .iter()
            .any(|call| has_call_content(call, call_body(call).or(Some(call))))
        || legacy.is_some_and(|call| has_call_content(call, Some(call)))
        || ["content", "refusal"]
            .iter()
            .any(|key| !array(logprobs, key).is_empty())
}

fn reasoning_field(delta: &Json) -> Option<&'static str> {
    REASONING_FIELDS
        .into_iter()
        .find(|field| delta.get(field).is_some_and(|text| text.as_text().is_some()))
}

/// `usageToIR`.
fn usage_counts(usage: &Json) -> Result<Vec<(UsageField, u64)>, TranslateError> {
    let field = |details: &str, key: &str| {
        let object = if details.is_empty() {
            Some(usage)
        } else {
            usage.get(details)
        };
        present(object.and_then(|object| object.get(key)))
    };
    let (input, output) = ("prompt_tokens_details", "completion_tokens_details");
    let cache_creation = field(input, "cache_creation_input_tokens").or_else(|| field(input, "cache_write_tokens"));
    let mut counts = Vec::new();
    let mut put = |kind, name, value: Option<&Json>| {
        let count = value.map(|value| token_count(name, value)).transpose()?;
        counts.extend(count.map(|count| (kind, count)));
        Ok::<_, TranslateError>(count.map(|count| count as f64))
    };
    let total_input = put(UsageField::Input, "input_tokens_inclusive", field("", "prompt_tokens"))?;
    put(
        UsageField::Output,
        "output_tokens_inclusive",
        field("", "completion_tokens"),
    )?;
    put(UsageField::Total, "total_tokens", field("", "total_tokens"))?;
    let cached = put(
        UsageField::CachedInput,
        "cached_input_tokens",
        field(input, "cached_tokens"),
    )?;
    let created = put(
        UsageField::CacheCreationInput,
        "cache_creation_input_tokens",
        cache_creation,
    )?;
    for (kind, name, details, key) in [
        (UsageField::Reasoning, "reasoning_tokens", output, "reasoning_tokens"),
        (UsageField::InputAudio, "input_audio_tokens", input, "audio_tokens"),
        (UsageField::InputText, "input_text_tokens", input, "text_tokens"),
        (UsageField::InputImage, "input_image_tokens", input, "image_tokens"),
        (UsageField::OutputAudio, "output_audio_tokens", output, "audio_tokens"),
        (UsageField::OutputText, "output_text_tokens", output, "text_tokens"),
    ] {
        put(kind, name, field(details, key))?;
    }
    if let Some(total) = total_input {
        split_inclusive_input_tokens(total, cached, created)?;
    }
    Ok(counts)
}

/// `openaiChatCompletionsErrorFromEvent`.
pub(crate) fn stated_error(error: &Json) -> JsonObject {
    if let Some(message) = error.as_text() {
        return json_object! { "message": message.clone() };
    }
    let empty = JsonObject::new();
    let (source, details) = api_error::unwrap_envelope(error.as_object().unwrap_or(&empty), &[]);
    api_error::from_standard(&source, &details)
}

impl Tool {
    fn append(&mut self, ir: &mut Ir, text: &Arc<str>, fragments: &[FragmentId]) {
        if let Some(item) = self.item {
            ir.append(TextPath::CallInput(item), text, fragments);
        }
    }

    fn close(&mut self, ir: &mut Ir, status: ItemStatus) -> Result<(), TranslateError> {
        let item = self.item.ok_or_else(|| error("Completed tool calls require a name"))?;
        if !ir.output.is_item_open(item) {
            return Ok(());
        }
        if self.kind == ToolKind::Enveloped && !self.pending.is_empty() {
            let (arguments, _) = unwrap_arguments(&self.pending)?;
            self.append(ir, &arguments.into(), &[]);
        }
        ir.end_item(item, Some(status));
        Ok(())
    }
}

impl Choice {
    /// Notes a piece of one of the message's own texts.
    fn read(&mut self, ir: &mut Ir, key: &'static str, text: &Arc<str>) -> FragmentId {
        let known = self.fields.iter().position(|field| match field {
            MessageField::Text(known, _) => *known == key,
            _ => false,
        });
        let index = known.unwrap_or_else(|| {
            let field = ReadField::new(FieldKind::Text);
            self.fields.push(MessageField::Text(key, field));
            self.fields.len() - 1
        });
        match &mut self.fields[index] {
            MessageField::Text(_, field) => ir.round_trip.references.read(field, text),
            _ => unreachable!("the field is a text"),
        }
    }

    fn close_message(&mut self, ir: &mut Ir, status: ItemStatus) {
        if let Some(message) = self.message.take() {
            ir.end_item(message, Some(status));
        }
        (self.text, self.refusal, self.audio) = (None, None, None);
    }

    fn close_reasoning(&mut self, ir: &mut Ir) {
        if let Some(reasoning) = self.reasoning.take() {
            ir.end_item(reasoning, Some(ItemStatus::Completed));
        }
    }

    /// The choice's open message, which ends what it reasoned before.
    fn open_message(&mut self, ir: &mut Ir, index: usize) -> ItemPath {
        self.close_reasoning(ir);
        *self.message.get_or_insert_with(|| ir.message(index))
    }

    fn reasoning(&mut self, ir: &mut Ir, index: usize, delta: &Json) {
        let Some((field, piece)) = self
            .reasoning_field
            .and_then(|field| Some((field, text(delta, field)?)))
        else {
            return;
        };
        self.close_message(ir, ItemStatus::Completed);
        let item = *self.reasoning.get_or_insert_with(|| {
            let content = ItemContent::Reasoning {
                summary: Some(vec![String::new()]),
                content: None,
            };
            ir.item(index, content)
        });
        let fragment = self.read(ir, field, piece);
        ir.append(
            TextPath::Reasoning(item, ReasoningField::Summary, 0),
            piece,
            &[fragment],
        );
    }

    fn message(&mut self, ir: &mut Ir, index: usize, delta: &Json) -> Result<(), TranslateError> {
        if let Some(piece) = text(delta, "content") {
            let message = self.open_message(ir, index);
            let part = *self.text.get_or_insert_with(|| ir.part(message, PartContent::text()));
            self.logprobs[0].own(part);
            let fragment = self.read(ir, "content", piece);
            ir.append(TextPath::Part(part), piece, &[fragment]);
            let end = self.segments.last().map_or(0, |segment| segment.end);
            if self.segments.last().is_none_or(|segment| segment.part != part) {
                self.segments.push(TextSegment { part, start: end, end });
            }
            if let Some(segment) = self.segments.last_mut() {
                segment.end += string::length(piece);
            }
            if let Some(coordinates) = &mut self.coordinates {
                coordinates.append(piece);
            }
        }
        if let Some(piece) = text(delta, "refusal") {
            let message = self.open_message(ir, index);
            let refusal = &mut self.refusal;
            let part = *refusal.get_or_insert_with(|| ir.part(message, PartContent::Refusal(String::new())));
            self.logprobs[1].own(part);
            let fragment = self.read(ir, "refusal", piece);
            ir.append(TextPath::Part(part), piece, &[fragment]);
        }
        if let Some(audio) = present(delta.get("audio")) {
            let message = self.open_message(ir, index);
            let part = *self.audio.get_or_insert_with(|| {
                let content = PartContent::Audio {
                    data: None,
                    transcript: None,
                    media_type: None,
                };
                ir.part(message, content)
            });
            for (key, at) in [
                ("data", TextPath::AudioData(part)),
                ("transcript", TextPath::AudioTranscript(part)),
            ] {
                if let Some(piece) = inline(audio.get(key)) {
                    ir.ensure_text(at);
                    ir.append(at, piece, &[]);
                }
            }
        }
        match delta.get("annotations").and_then(Json::as_array) {
            Some(annotations) => self.annotations(ir, index, annotations),
            None => Ok(()),
        }
    }

    /// Citations of the text so far. Only the message that is still open can
    /// have them.
    fn annotations(&mut self, ir: &mut Ir, choice: usize, annotations: &[Json]) -> Result<(), TranslateError> {
        let coordinates = self.coordinates.get_or_insert_with(|| {
            let mut coordinates = TextCoordinates::new(Mapping::CodePointsToUtf16, "");
            for segment in &self.segments {
                coordinates.append(ir.output.text(TextPath::Part(segment.part)).unwrap_or_default());
            }
            coordinates
        });
        let mut citations = Vec::with_capacity(annotations.len());
        for annotation in annotations {
            let native = annotation.get("url_citation").unwrap_or(&Json::Null);
            let (range, is_longer) =
                coordinates.clamped_utf16_range(native.get("start_index"), native.get("end_index"))?;
            citations.push((native, range, is_longer));
        }
        let within = |segment: &TextSegment, (start, end): (usize, usize)| {
            let (start, end) = (start.max(segment.start), end.min(segment.end));
            (start < end).then(|| (start - segment.start, end - segment.start))
        };
        let open: Vec<&TextSegment> = match self.message {
            Some(message) => {
                let segments = self.segments.iter();
                segments.filter(|segment| segment.part.item() == message).collect()
            }
            None => Vec::new(),
        };
        for segment in &open {
            let citation = |(native, range, _): &(&Json, _, _)| {
                Some(Citation {
                    kind: CitationKind::Url,
                    source: native.get("url").cloned(),
                    label: native.get("title").cloned(),
                    source_text: None,
                    page_range: None,
                    text_range: Some(within(segment, *range)?),
                })
            };
            let converted: Vec<Citation> = citations.iter().filter_map(citation).collect();
            let was_annotated = self.annotated.contains(&segment.part);
            if !converted.is_empty() || was_annotated {
                ir.annotations(segment.part, converted);
                if !was_annotated {
                    self.annotated.push(segment.part);
                }
            }
        }
        for (_, range, is_longer) in citations {
            let kept: usize = open
                .iter()
                .filter_map(|segment| within(segment, range))
                .map(|(start, end)| end - start)
                .sum();
            if kept == range.1 - range.0 && !is_longer {
                continue;
            }
            if kept == 0 {
                tracing::warn!(choice, "Dropping ChatCompletions citation outside open text");
            } else {
                tracing::warn!(choice, "Clamping ChatCompletions citation to open text");
            }
        }
        Ok(())
    }

    fn logprobs(&mut self, ir: &mut Ir, index: usize, logprobs: &Json) -> Result<(), TranslateError> {
        ir.ensure_logprobs(index);
        for (key, owner) in ["content", "refusal"].into_iter().zip(&mut self.logprobs) {
            let tokens = array(logprobs, key);
            if tokens.is_empty() {
                continue;
            }
            let part = owner
                .part
                .ok_or_else(|| error("ChatCompletions logprobs require a matching text part"))?;
            let group = *owner.group.get_or_insert_with(|| {
                let scope = LogprobScope::TextPart {
                    item: part.item,
                    part: part.part,
                };
                ir.logprob_group(index, scope)
            });
            for token in tokens {
                ir.logprob(index, group, token.clone());
            }
        }
        Ok(())
    }

    /// Opens a call. Only this ends the one before it: the protocol does not
    /// say when a call is complete, and complete JSON does not either, as
    /// models have written several objects after each other. What follows a
    /// custom tool's input is not known to be another call, so that one stays
    /// open.
    ///
    /// <https://github.com/openai/openai-node/blob/2b12eabd29733c8de495bb183b41632e091b4994/src/lib/ChatCompletionStream.ts#L1457-L1475>
    /// <https://github.com/openai/openai-node/blob/2b12eabd29733c8de495bb183b41632e091b4994/src/lib/ChatCompletionStream.ts#L1564-L1575>
    /// <https://github.com/openai/openai-node/issues/265>
    fn open_tool(&mut self, ir: &mut Ir, key: ToolKey) -> Result<(), TranslateError> {
        if let Some(current) = self.current_tool.and_then(|current| self.tools.get_mut(&current))
            && current.kind != ToolKind::Custom
        {
            current.close(ir, ItemStatus::Completed)?;
        }
        self.close_message(ir, ItemStatus::Completed);
        self.close_reasoning(ir);
        let has_calls = self.fields.iter().any(|field| matches!(field, MessageField::ToolCalls));
        if matches!(key, ToolKey::Index(_)) && !has_calls {
            self.fields.push(MessageField::ToolCalls);
        }
        self.current_tool = Some(key);
        let tool = Tool {
            item: None,
            id: None,
            id_is_stated: false,
            name: String::new(),
            kind: ToolKind::Function,
            pending: String::new(),
            pending_fragments: Vec::new(),
            field: None,
        };
        self.tools.insert(key, tool);
        Ok(())
    }

    /// Notes a piece of a call's input.
    fn read_input(&mut self, ir: &mut Ir, key: ToolKey, is_custom: bool, piece: &Arc<str>) -> Option<FragmentId> {
        let new = || ReadField::new(FieldKind::Text);
        let field = if key == ToolKey::Legacy {
            let known = self
                .fields
                .iter()
                .position(|field| matches!(field, MessageField::LegacyArguments(_)));
            let index = known.unwrap_or_else(|| {
                self.fields.push(MessageField::LegacyArguments(new()));
                self.fields.len() - 1
            });
            match &mut self.fields[index] {
                MessageField::LegacyArguments(field) => field,
                _ => unreachable!("the field is the legacy call's"),
            }
        } else {
            let field = &mut self.tools.get_mut(&key)?.field;
            if field.as_ref().is_none_or(|(known, _)| *known != is_custom) {
                *field = None;
            }
            &mut field.get_or_insert_with(|| (is_custom, new())).1
        };
        Some(ir.round_trip.references.read(field, piece))
    }

    fn call(
        &mut self,
        ir: &mut Ir,
        names: &ToolNames,
        index: usize,
        key: ToolKey,
        call: &Json,
        body: Option<&Json>,
    ) -> Result<(), TranslateError> {
        match self.tools.get(&key).map(|tool| tool.item) {
            Some(Some(item)) if !ir.output.is_item_open(item) => {
                tracing::warn!(choice = index, tool = ?key, "Ignoring ChatCompletions update for a closed tool call");
                return Ok(());
            }
            Some(_) => {}
            None => self.open_tool(ir, key)?,
        }
        let is_custom = present(call.get("custom")).is_some();
        let body = body.unwrap_or(&Json::Null);
        let piece = inline(body.get("arguments")).or(inline(body.get("input")));
        let piece = piece.filter(|piece| !piece.is_empty());
        let fragment = piece.and_then(|piece| self.read_input(ir, key, is_custom, piece));
        let fragments = fragment.as_slice();
        let tool = &mut self.tools[&key];

        if let Some(id) = call.get("id").and_then(Json::as_str) {
            tool.id = Some(id.to_owned());
        }
        // Some upstreams repeat an empty name in later deltas. It is no name.
        // https://github.com/openai/openai-node/blob/7423ac3e9351c46300cd094479cded5551a72eb4/src/lib/ChatCompletionStream.ts#L2104-L2106
        let name = text(body, "name").filter(|name| *tool.name != ***name);
        if let Some(name) = name {
            name.as_ref().clone_into(&mut tool.name);
        }

        if let Some(item) = tool.item {
            if name.is_some() {
                let (namespace, name) = names.identity(&tool.name);
                ir.call_name(item, &name);
                ir.call_namespace(item, namespace.as_deref());
            }
            if let Some(id) = &tool.id
                && !tool.id_is_stated
            {
                ir.call_id(item, CallId::Known(id.clone()));
                tool.id_is_stated = true;
            }
            match piece {
                Some(piece) if tool.kind == ToolKind::Enveloped => tool.pending.push_str(piece),
                Some(piece) => tool.append(ir, piece, fragments),
                None => {}
            }
            return Ok(());
        }

        if is_custom || kind(call) == "custom" {
            tool.kind = ToolKind::Custom;
        } else if tool.kind != ToolKind::Custom {
            tool.kind = if names.enveloped.contains(&tool.name) {
                ToolKind::Enveloped
            } else {
                ToolKind::Function
            };
        }
        tool.pending.push_str(piece.map_or("", |piece| piece));
        tool.pending_fragments.extend(fragments);
        if tool.name.is_empty() {
            return Ok(());
        }
        let id = match (&key, &tool.id) {
            (ToolKey::Legacy, _) => CallId::Absent,
            (_, Some(id)) => CallId::Known(id.clone()),
            (_, None) => CallId::Unknown,
        };
        tool.id_is_stated = id != CallId::Unknown;
        let (namespace, name) = names.identity(&tool.name);
        let call = OutputCall {
            custom: tool.kind == ToolKind::Custom,
            id,
            name,
            namespace,
            input: String::new(),
        };
        tool.item = Some(ir.item(index, ItemContent::Call(call)));
        let fragments = std::mem::take(&mut tool.pending_fragments);
        if tool.kind != ToolKind::Enveloped && !tool.pending.is_empty() {
            let pending = std::mem::take(&mut tool.pending).into();
            tool.append(ir, &pending, &fragments);
        }
        Ok(())
    }

    /// Where the message's texts are in it, as far as pieces of them are known.
    fn take_fields(&mut self) -> Fields<ReadField> {
        let mut tools: Vec<(u64, Option<(bool, ReadField)>)> = std::mem::take(&mut self.tools)
            .into_iter()
            .filter_map(|(key, tool)| match key {
                ToolKey::Index(index) => Some((index, tool.field)),
                _ => None,
            })
            .collect();
        tools.sort_by_key(|(index, _)| *index);
        let mut out = Vec::new();
        for field in std::mem::take(&mut self.fields) {
            match field {
                MessageField::Text(key, field) => out.push((at![key], field)),
                MessageField::LegacyArguments(field) => out.push((at!["function_call", "arguments"], field)),
                MessageField::ToolCalls => {
                    for (index, (_, field)) in std::mem::take(&mut tools).into_iter().enumerate() {
                        out.extend(field.map(|(is_custom, field)| match is_custom {
                            true => (at!["tool_calls", index, "custom", "input"], field),
                            false => (at!["tool_calls", index, "function", "arguments"], field),
                        }));
                    }
                }
            }
        }
        out
    }
}

impl LogprobOwner {
    fn own(&mut self, part: PartPath) {
        if self.part != Some(part) {
            *self = Self {
                part: Some(part),
                group: None,
            };
        }
    }
}

impl Reader {
    pub(super) fn new(names: ToolNames) -> Self {
        Self {
            names,
            choices: IndexMap::new(),
            turns: ChatCompletionsAccumulator::new(),
            started: false,
            has_model: false,
        }
    }

    fn start(&mut self, ir: &mut Ir, chunk: &Json) {
        let created = chunk.get("created").and_then(Json::as_safe_integer).map(Json::from);
        ir.start(text(chunk, "id").map(|id| &**id), created.as_ref());
        self.started = true;
    }

    fn choice(&mut self, ir: &mut Ir, chunk: &Json, entry: &Json, is_only: bool) -> Result<(), TranslateError> {
        let index = entry.get("index").and_then(Json::as_index);
        let empty = json!({});
        let stated = entry.get("delta").unwrap_or(&Json::Null);
        let delta = if stated.as_object().is_some() { stated } else { &empty };
        let has_content = has_content(entry, delta);
        let known = index.and_then(|index| self.choices.get(&index));
        if known.is_some_and(|choice| choice.ended) {
            if has_content {
                tracing::warn!(choice = index, "Ignoring ChatCompletions content for a closed choice");
            }
            return Ok(());
        }
        if stated.as_object().is_none() && !stated.is_null() {
            return Err(error("ChatCompletions choice delta must be an object"));
        }
        let accepted = if is_only {
            self.turns.accept(chunk)
        } else {
            self.turns.accept(&json!({ "choices": json!([entry]) }))
        };
        accepted.map_err(|failure| error(failure.to_string()))?;

        let index = index.ok_or_else(|| error("ChatCompletions choice requires an index"))?;
        let choice = self.choices.entry(index).or_default();
        choice.reasoning_field = choice.reasoning_field.or_else(|| reasoning_field(delta));
        let reason = terminal_finish_reason(entry);
        if !has_content && reason.is_none() {
            return Ok(());
        }
        if !self.started {
            // A chunk that names a model has started the response already.
            return Err(error("ChatCompletions content arrived before a non-empty model"));
        }

        let at = index as usize;
        ir.choice(at)?;
        choice.reasoning(ir, at, delta);
        choice.message(ir, at, delta)?;
        if let Some(logprobs) = present(entry.get("logprobs")) {
            choice.logprobs(ir, at, logprobs)?;
        }
        for call in array(delta, "tool_calls") {
            let key = call.get("index").and_then(Json::as_index);
            let key = key.map_or(ToolKey::Unindexed, ToolKey::Index);
            choice.call(ir, &self.names, at, key, call, call_body(call))?;
        }
        if let Some(call) = present(delta.get("function_call")) {
            choice.call(ir, &self.names, at, ToolKey::Legacy, &Json::Null, Some(call))?;
        }
        match reason {
            Some(reason) => self.end_choice(ir, index, reason),
            None => Ok(()),
        }
    }

    fn end_choice(&mut self, ir: &mut Ir, index: u64, reason: &str) -> Result<(), TranslateError> {
        let Some(choice) = self.choices.get_mut(&index) else {
            return Ok(());
        };
        choice.incomplete = reason == "length";
        let status = if choice.incomplete {
            ItemStatus::Incomplete
        } else {
            ItemStatus::Completed
        };
        choice.close_message(ir, status);
        for tool in choice.tools.values_mut() {
            tool.close(ir, status)?;
        }
        let at = index as usize;
        for item in 0..ir.output.choices[at].items.len() {
            ir.end_item(ItemPath { choice: at, item }, Some(status));
        }

        let message = self
            .turns
            .message(index)
            .map_err(|failure| error(failure.to_string()))?;
        let message = message.ok_or_else(|| error(format!("Missing Chat Completions choice {index} at choice_end")))?;
        let turn = message.as_object().map(to_input_assistant_message).unwrap_or_default();
        ir.round_trip.assistant_turn(at, turn.into(), choice.take_fields());
        choice.ended = true;
        let reason = match reason {
            "length" => FinishReason::Length,
            "tool_calls" | "function_call" => FinishReason::ToolCalls,
            "content_filter" => FinishReason::ContentFilter,
            _ => FinishReason::Stop,
        };
        ir.end_choice(at, reason);
        Ok(())
    }
}

impl EventReader for Reader {
    fn frame(&mut self, ir: &mut Ir, frame: &Frame) -> Result<(), TranslateError> {
        let Frame::Event(chunk) = frame else {
            return self.end(ir);
        };
        let failure = present(chunk.get("error")).filter(|error| error.as_str() != Some(""));
        if let Some(failure) = failure {
            ir.error(&stated_error(failure));
            return Ok(());
        }
        if chunk.get("choices").is_none() {
            return Ok(());
        }
        let model = text(chunk, "model");
        if let Some(model) = model {
            ir.model(model);
            self.has_model = true;
        }
        if let Some(tier) = inline(chunk.get("service_tier")) {
            ir.service_tier(tier);
        }
        if let Some(usage) = present(chunk.get("usage")) {
            let counts = usage_counts(usage)?;
            if !self.has_model {
                return Err(error("ChatCompletions usage arrived before a non-empty model"));
            }
            ir.usage(&counts);
        }
        if !self.started && model.is_some() {
            self.start(ir, chunk);
        }

        // OpenAI gives every chunk the same id and time, and every choice a
        // delta. Azure starts with chunks of blank ids that only state filter
        // results, and has choices without a delta. Copilot leaves out
        // `object`, varies the time and starts with a chunk without an id.
        // https://learn.microsoft.com/en-us/azure/foundry/openai/concepts/content-streaming
        // https://github.com/dotnet/extensions/issues/7812
        // https://github.com/dotnet/extensions/issues/7790
        // https://github.com/Menci/Floway/pull/594#issuecomment-6129531836
        let choices = array(chunk, "choices");
        for entry in choices {
            self.choice(ir, chunk, entry, choices.len() == 1)?;
        }
        Ok(())
    }

    fn end(&mut self, ir: &mut Ir) -> Result<(), TranslateError> {
        if !self.started {
            return Err(error("ChatCompletions stream ended without a response"));
        }
        if let Some((index, _)) = self.choices.iter().find(|(_, choice)| !choice.ended) {
            return Err(error(format!(
                "ChatCompletions choice {index} ended without finish_reason"
            )));
        }
        let is_incomplete = self.choices.values().any(|choice| choice.incomplete);
        ir.finish(if is_incomplete {
            ItemStatus::Incomplete
        } else {
            ItemStatus::Completed
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use floway_json::{Json, json};

    use super::usage_counts;

    #[test]
    fn a_usage_without_its_counts_is_no_error() {
        for usage in [
            json!({}),
            json!({ "prompt_tokens": Json::Null, "prompt_tokens_details": json!({ "cached_tokens": Json::Null }) }),
        ] {
            assert!(usage_counts(&usage).expect("counts that are absent").is_empty());
        }
    }
}
