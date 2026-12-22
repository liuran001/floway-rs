//! Port of `as-source/{events,usage}.ts`.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use floway_json::string::length;
use floway_json::{Json, json};
use floway_protocols::common::{Frame, split_inclusive_output_tokens};
use floway_protocols::gemini_generate_content::GenerateContentAccumulator;

use super::turn;
use crate::error::TranslateError;
use crate::ir::output::{
    CallId, Citation, CitationKind, FinishReason, ItemContent, ItemPath, ItemStatus, Output, PartContent, PartPath,
    Record, TextPath, UsageField,
};
use crate::round_trip::{EmittedField, FieldKind, Fields, FragmentId, at, digest_of};
use crate::shared::coordinates::{Mapping, TextCoordinates};
use crate::shared::{array, is_complete_object, parse_object, present, utf16_slice, uuid_text};
use crate::{EventWriter, WriteContext};

/// Text and what it is made of.
type TextPiece = (Arc<str>, Vec<FragmentId>);

/// What becomes one part or several, in the order of the output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Unit {
    /// Reasoning or a call.
    Item(ItemPath),
    Part(PartPath),
}

#[derive(Default)]
struct UnitState {
    /// Every unit before it is written as far as it is known.
    opened: bool,
    /// Data or arguments, which are written only once they are complete.
    pieces: Vec<TextPiece>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Text,
    Thought,
    Other,
}

/// Text that waits for its unit to open.
struct PendingText {
    unit: Unit,
    at: TextPath,
    piece: TextPiece,
}

/// Where a stretch of a text went.
struct Segment {
    source: PartPath,
    source_start: usize,
    source_end: usize,
    part: usize,
    target_start: usize,
}

#[derive(Default)]
struct Choice {
    waiting: VecDeque<Unit>,
    units: HashMap<Unit, UnitState>,
    pending: VecDeque<PendingText>,
    /// How many parts the client has once it has joined the texts.
    parts: usize,
    last_kind: Option<Kind>,
    segments: Vec<Segment>,
    /// The length of the last part's text.
    last_text: usize,
    /// Where the texts of the parts come from, in their order.
    fields: Fields<EmittedField>,
    /// The part whose text the last field is.
    text_field: Option<usize>,
}

pub(super) struct Writer {
    include_thoughts: bool,
    id: Arc<str>,
    started: bool,
    choices: Vec<Choice>,
    /// The response as its client would have it with all thoughts.
    turns: GenerateContentAccumulator,
}

/// `usageFromIR`, or `None` before any count is known.
fn usage(output: &Output) -> Result<Option<Json>, TranslateError> {
    let Some(usage) = &output.usage else {
        return Ok(None);
    };
    let input = usage.get(UsageField::Input).unwrap_or(0);
    let inclusive = usage.get(UsageField::Output).unwrap_or(0);
    let reasoning = usage.get(UsageField::Reasoning);
    let split = split_inclusive_output_tokens(inclusive as f64, reasoning.map(|count| count as f64))?;
    let details = |fields: &[(&str, UsageField)]| {
        let count = |(modality, field): &(&str, UsageField)| {
            let count = usage.get(*field)?;
            Some(json!({ "modality": *modality, "tokenCount": count }))
        };
        let details: Vec<Json> = fields.iter().filter_map(count).collect();
        (!details.is_empty()).then_some(details)
    };
    let tier = output.service_tier.as_deref().map(turn::write_service_tier);
    Ok(Some(json!({
        "promptTokenCount": input,
        "candidatesTokenCount": split.output,
        "totalTokenCount": usage.get(UsageField::Total).unwrap_or(input + inclusive),
        "cachedContentTokenCount"?: usage.get(UsageField::CachedInput),
        "thoughtsTokenCount"?: reasoning,
        "promptTokensDetails"?: details(&[
            ("AUDIO", UsageField::InputAudio),
            ("IMAGE", UsageField::InputImage),
            ("TEXT", UsageField::InputText),
        ]),
        "candidatesTokensDetails"?: details(&[
            ("AUDIO", UsageField::OutputAudio),
            ("TEXT", UsageField::OutputText),
        ]),
        "serviceTier"?: tier,
    })))
}

fn grounding_chunk(citation: &Citation) -> Json {
    let title = present(citation.label.as_ref());
    if citation.kind == CitationKind::Url {
        let web = json!({ "uri"?: citation.source.as_ref(), "title"?: title });
        return json!({ "web": web });
    }
    let retrieved = json!({
        "uri"?: present(citation.source.as_ref()),
        "title"?: title,
        "text"?: citation.source_text.as_ref(),
        "pageNumber"?: citation.page_range.as_ref().map(|(first, _)| first),
    });
    json!({ "retrievedContext": retrieved })
}

fn logprobs_result(tokens: &[&Json]) -> Json {
    let entry = |token: &&Json| json!({ "token"?: token.get("token"), "logProbability"?: token.get("logprob") });
    let chosen: Vec<Json> = tokens.iter().map(entry).collect();
    let top = tokens.iter().map(|token| {
        let alternatives = array(token, "top_logprobs").iter();
        let candidates: Vec<Json> = alternatives.map(|token| entry(&token)).collect();
        json!({ "candidates": candidates })
    });
    json!({ "chosenCandidates": chosen, "topCandidates": top.collect::<Vec<_>>() })
}

impl Choice {
    /// The index of the part that `kind` goes to. Clients join texts that
    /// follow each other.
    fn occupy(&mut self, kind: Kind) -> usize {
        if kind == Kind::Text && self.last_kind == Some(Kind::Text) {
            return self.parts - 1;
        }
        self.parts += 1;
        self.last_kind = Some(kind);
        self.last_text = 0;
        self.parts - 1
    }

    /// Notes a piece of text that is written now, and returns its part.
    fn text(
        &mut self,
        at: TextPath,
        piece: &TextPiece,
        context: &mut WriteContext<'_>,
    ) -> Result<Json, TranslateError> {
        let (text, fragments) = piece;
        if let TextPath::Reasoning(..) = at {
            self.occupy(Kind::Thought);
            return Ok(json!({ "text": text.clone(), "thought": true }));
        }
        let part = self.occupy(Kind::Text);
        let size = length(text);
        if let TextPath::Part(source) = at {
            let mut known = self.segments.iter_mut().rev();
            let previous = known.find(|segment| segment.source == source);
            let source_start = previous.as_ref().map_or(0, |segment| segment.source_end);
            let target_start = self.last_text;
            match previous.filter(|segment| {
                segment.part == part && segment.target_start + source_start - segment.source_start == target_start
            }) {
                Some(previous) => previous.source_end += size,
                None => self.segments.push(Segment {
                    source,
                    source_start,
                    source_end: source_start + size,
                    part,
                    target_start,
                }),
            }
        }
        self.last_text += size;

        let references = &mut context.round_trip.references;
        if self.text_field != Some(part) {
            self.text_field = Some(part);
            let field = references.emitted_field(FieldKind::Text);
            self.fields.push((at![0, "parts", part, "text"], field));
        }
        if let Some((_, field)) = self.fields.last_mut() {
            references.emit(field, text, fragments)?;
        }
        Ok(json!({ "text": text.clone() }))
    }

    /// Notes the pieces of a text that is written as a whole.
    fn field(
        &mut self,
        path: crate::round_trip::Path,
        kind: FieldKind,
        pieces: &[TextPiece],
        context: &mut WriteContext<'_>,
    ) -> Result<(), TranslateError> {
        let references = &mut context.round_trip.references;
        let mut field = references.emitted_field(kind);
        for (text, fragments) in pieces {
            references.emit(&mut field, text, fragments)?;
        }
        self.fields.push((path, field));
        Ok(())
    }

    /// An image or audio as a part. Audio may be a transcript alone, which is
    /// text to this protocol.
    fn media(&mut self, path: PartPath, context: &mut WriteContext<'_>) -> Result<Option<Json>, TranslateError> {
        let (data, media_type, transcript) = match &context.output.part(path).content {
            PartContent::Image { data, media_type } => (Json::from(data.clone()), media_type, None),
            PartContent::Audio {
                data: Some(data),
                transcript,
                media_type,
            } => (data.as_str().into(), media_type, transcript.as_deref()),
            _ => return Ok(None),
        };
        let media_type = media_type
            .as_deref()
            .ok_or_else(|| TranslateError::stream("GenerateContent inline data requires a MIME type"))?;
        let unit = Unit::Part(path);
        let part = self.occupy(Kind::Other);
        let pieces = self.units.get_mut(&unit).map(|unit| std::mem::take(&mut unit.pieces));
        // An image's data comes from no text of the upstream's.
        let pieces = match (pieces, &data) {
            (Some(pieces), _) if !pieces.is_empty() => pieces,
            (_, Json::Text(floway_json::Text::Inline(data))) => vec![(data.clone(), Vec::new())],
            _ => Vec::new(),
        };
        self.field(
            at![0, "parts", part, "inlineData", "data"],
            FieldKind::Text,
            &pieces,
            context,
        )?;
        if transcript.is_some() {
            let (own, others) = std::mem::take(&mut self.pending)
                .into_iter()
                .partition::<VecDeque<_>, _>(|pending| pending.unit == unit);
            self.pending = others;
            let pieces: Vec<TextPiece> = own.into_iter().map(|pending| pending.piece).collect();
            let path = at![0, "parts", part, "audioTranscription", "text"];
            self.field(path, FieldKind::Text, &pieces, context)?;
        }
        let inline_data = json!({ "mimeType": media_type, "data": data });
        Ok(Some(json!({
            "inlineData": inline_data,
            "audioTranscription"?: transcript.map(|text| json!({ "text": text })),
        })))
    }

    /// A call that has ended, or `None` if it has to wait: only the choice's
    /// end tells whether arguments that are no JSON were cut off. Those that
    /// were are left out.
    fn call(
        &mut self,
        path: ItemPath,
        record: &Record<'_>,
        context: &mut WriteContext<'_>,
    ) -> Result<Option<Option<Json>>, TranslateError> {
        let Some(call) = context.output.call(path) else {
            return Ok(Some(None));
        };
        let is_truncated = match record {
            Record::ItemEnd { item, status } => *item == path && *status == Some(ItemStatus::Incomplete),
            Record::ChoiceEnd { reason, .. } => *reason == FinishReason::Length,
            _ => false,
        };
        if is_truncated {
            return Ok(Some(None));
        }
        if !matches!(record, Record::ChoiceEnd { .. }) && !is_complete_object(&call.input) {
            return Ok(None);
        }
        let arguments = parse_object(&call.input)?;
        let id = match &call.id {
            CallId::Known(id) => Some(id.as_str()),
            CallId::Unknown | CallId::Absent => None,
        };
        let part = self.occupy(Kind::Other);
        let written = arguments.stringify()?;
        let pieces = self
            .units
            .get_mut(&Unit::Item(path))
            .map(|unit| std::mem::take(&mut unit.pieces));
        let pieces = match pieces {
            Some(pieces) if written == call.input => pieces,
            _ => vec![(written.into(), Vec::new())],
        };
        let field = at![0, "parts", part, "functionCall", "args"];
        self.field(field, FieldKind::Json, &pieces, context)?;
        let function = json!({ "name": call.name.as_str(), "id"?: id, "args": arguments });
        Ok(Some(Some(json!({ "functionCall": function }))))
    }

    /// The part a unit is once it opens, if it is one, or `None` if it has to
    /// wait. Texts are parts of their own.
    fn open(
        &mut self,
        unit: Unit,
        record: &Record<'_>,
        context: &mut WriteContext<'_>,
    ) -> Result<Option<Option<Json>>, TranslateError> {
        match unit {
            Unit::Part(path) => {
                let part = context.output.part(path);
                match &part.content {
                    PartContent::Text { .. } | PartContent::Refusal(_) => Ok(Some(None)),
                    _ if part.open => Ok(None),
                    _ => self.media(path, context).map(Some),
                }
            }
            Unit::Item(path) => {
                let item = context.output.item(path);
                match &item.content {
                    ItemContent::Reasoning {
                        summary: None,
                        content: None,
                    } if item.open => Ok(None),
                    ItemContent::Call(_) if item.open => Ok(None),
                    ItemContent::Call(_) => self.call(path, record, context),
                    _ => Ok(Some(None)),
                }
            }
        }
    }

    /// Opens what waits in order, until something still lacks what its part
    /// needs.
    fn advance(
        &mut self,
        record: &Record<'_>,
        context: &mut WriteContext<'_>,
        out: &mut Vec<Json>,
    ) -> Result<(), TranslateError> {
        while let Some(&unit) = self.waiting.front() {
            let Some(part) = self.open(unit, record, context)? else {
                break;
            };
            self.waiting.pop_front();
            self.units.entry(unit).or_default().opened = true;
            out.extend(part);
            while let Some(pending) = self.pending.front()
                && self.is_open(pending.unit)
                && let Some(pending) = self.pending.pop_front()
            {
                out.push(self.text(pending.at, &pending.piece, context)?);
            }
        }
        Ok(())
    }

    fn is_open(&self, unit: Unit) -> bool {
        self.units.get(&unit).is_some_and(|unit| unit.opened)
    }

    /// The parts a change of the choice completes.
    fn record(
        &mut self,
        record: &Record<'_>,
        context: &mut WriteContext<'_>,
        out: &mut Vec<Json>,
    ) -> Result<(), TranslateError> {
        let started = match *record {
            Record::PartStart(part) => Some(Unit::Part(part)),
            Record::ItemStart(item) => match &context.output.item(item).content {
                ItemContent::Message(_) => None,
                ItemContent::Call(call) if call.custom => {
                    return Err(TranslateError::stream(
                        "GenerateContent cannot represent custom tool calls",
                    ));
                }
                _ => Some(Unit::Item(item)),
            },
            _ => None,
        };
        if let Some(unit) = started {
            self.waiting.push_back(unit);
            self.units.insert(unit, UnitState::default());
        }
        let Record::Append { at, text, fragments } = *record else {
            return self.advance(record, context, out);
        };
        let piece = (text.clone(), fragments.to_vec());
        let unit = at.part().map_or(Unit::Item(at.item()), Unit::Part);
        if matches!(at, TextPath::AudioData(_) | TextPath::CallInput(_)) {
            self.units.entry(unit).or_default().pieces.push(piece);
        } else if self.is_open(unit) {
            out.push(self.text(at, &piece, context)?);
        } else {
            self.pending.push_back(PendingText { unit, at, piece });
        }
        Ok(())
    }

    /// The citations of the choice's texts, with the parts and bytes that they
    /// are of.
    fn grounding(&self, output: &Output, index: usize, turn: &Json) -> Result<Option<Json>, TranslateError> {
        let mut chunks = Vec::new();
        let mut supports = Vec::new();
        let mut coordinates = HashMap::<usize, TextCoordinates>::new();
        let parts = turn
            .as_array()
            .and_then(<[Json]>::first)
            .map_or(&[][..], |content| array(content, "parts"));
        for (item_index, item) in output.choices[index].items.iter().enumerate() {
            let ItemContent::Message(contents) = &item.content else {
                continue;
            };
            for (part_index, part) in contents.iter().enumerate() {
                let PartContent::Text { annotations, .. } = &part.content else {
                    continue;
                };
                let source = PartPath {
                    choice: index,
                    item: item_index,
                    part: part_index,
                };
                for citation in annotations.iter().flatten().flatten() {
                    let Some((from, to)) = citation.text_range else {
                        continue;
                    };
                    let chunk = chunks.len() as u64;
                    chunks.push(grounding_chunk(citation));
                    for segment in self.segments.iter().filter(|segment| segment.source == source) {
                        let (start, end) = (segment.source_start.max(from), segment.source_end.min(to));
                        if end <= start {
                            continue;
                        }
                        let text = parts.get(segment.part).and_then(|part| part.get("text")?.as_str());
                        let text = text.ok_or_else(|| {
                            TranslateError::stream(format!("GenerateContent text part {} is missing", segment.part))
                        })?;
                        let shift = |at: usize| segment.target_start + at - segment.source_start;
                        let range = (shift(start), shift(end));
                        let known = coordinates.entry(segment.part);
                        let known = known.or_insert_with(|| TextCoordinates::new(Mapping::Utf16ToUtf8, text));
                        let (first, last) = known.wire_range(range)?;
                        let segment = json!({
                            "partIndex": segment.part as u64,
                            "startIndex": first as u64,
                            "endIndex": last as u64,
                            "text": utf16_slice(text, range.0, range.1),
                        });
                        supports.push(json!({ "groundingChunkIndices": json!([chunk]), "segment": segment }));
                    }
                }
            }
        }
        Ok((!chunks.is_empty()).then(|| json!({ "groundingChunks": chunks, "groundingSupports": supports })))
    }
}

impl Writer {
    pub(super) fn new(include_thoughts: bool) -> Self {
        Self {
            include_thoughts,
            id: "".into(),
            started: false,
            choices: Vec::new(),
            turns: GenerateContentAccumulator::default(),
        }
    }

    fn event(&self, key: &str, value: Json, output: &Output) -> Json {
        let mut event = floway_json::json_object! {
            "responseId": self.id.clone(),
            "modelVersion": output.model.clone().unwrap_or_default(),
        };
        event.insert(key.to_owned(), value);
        event.into()
    }

    fn accept(&mut self, event: &Json) -> Result<(), TranslateError> {
        let accepted = self.turns.accept(event);
        accepted.map_err(|error| TranslateError::stream(error.to_string()))
    }

    fn part_event(&self, index: usize, part: Json, output: &Output) -> Json {
        let content = json!({ "role": "model", "parts": json!([part]) });
        let candidate = json!({ "index": index as u64, "content": content });
        self.event("candidates", json!([candidate]), output)
    }

    fn part(&mut self, index: usize, part: Json, context: &mut WriteContext<'_>) -> Result<(), TranslateError> {
        let is_hidden = !self.include_thoughts && turn::is_thought(&part);
        let mut event = self.part_event(index, part, context.output);
        self.accept(&event)?;
        if is_hidden {
            // Only says that the model is thinking.
            let thinking = json!({ "text": "", "thought": true });
            event = self.part_event(index, thinking, context.output);
        }
        context.out.push(Frame::Event(event));
        Ok(())
    }

    fn end_choice(
        &mut self,
        index: usize,
        reason: FinishReason,
        context: &mut WriteContext<'_>,
    ) -> Result<(), TranslateError> {
        let candidate = self.turns.candidate(index as u64);
        let parts = candidate.as_ref().map_or(&[][..], |candidate| {
            candidate
                .get("content")
                .map_or(&[][..], |content| array(content, "parts"))
        });
        let turn = json!([json!({ "role": "model", "parts": parts.to_vec() })]);
        let digest = digest_of(&turn::digest_material(&turn)?)?;
        let fields = std::mem::take(&mut self.choices[index].fields);
        let placements = turn::text_placements(&turn);
        let sidecar = context
            .round_trip
            .encode_sidecar(index, digest, &turn, &fields, &placements)?;
        self.part(index, json!({ "thoughtSignature": sidecar }), context)?;

        let output = context.output;
        let choice = &output.choices[index];
        let explanation = choice.refusal_details.as_ref().map(|details| &details.explanation);
        let logprobs = choice.logprobs.as_ref().map(|groups| {
            let tokens: Vec<&Json> = groups.iter().flat_map(|group| &group.tokens).collect();
            logprobs_result(&tokens)
        });
        let last = json!({
            "finishMessage"?: present(explanation),
            "index": index as u64,
            "finishReason": match reason {
                FinishReason::Length => "MAX_TOKENS",
                FinishReason::ContentFilter => "SAFETY",
                FinishReason::Stop | FinishReason::ToolCalls => "STOP",
            },
            "groundingMetadata"?: self.choices[index].grounding(output, index, &turn)?,
            "logprobsResult"?: logprobs,
        });
        let event = self.event("candidates", json!([last]), output);
        context.out.push(Frame::Event(event));
        Ok(())
    }
}

/// The choice a change is of.
fn choice_of(record: &Record<'_>) -> Option<usize> {
    match record {
        Record::ChoiceEnd { choice, .. } => Some(*choice),
        _ => record
            .item()
            .map(|item| item.choice)
            .or_else(|| record.written_choice()),
    }
}

impl EventWriter for Writer {
    fn record(&mut self, context: &mut WriteContext<'_>, record: &Record<'_>) -> Result<(), TranslateError> {
        match *record {
            Record::Error(error) => {
                let (_, error) = turn::write_error(error, None);
                context.out.push(Frame::Event(json!({ "error": error })));
                return Ok(());
            }
            Record::Start { id, .. } => {
                if context.output.model.is_none() {
                    return Err(TranslateError::stream(
                        "GenerateContent output requires an IR model before start",
                    ));
                }
                self.id = match id {
                    Some(id) if !id.is_empty() => id.into(),
                    _ => uuid_text(context.ambient.random()).into(),
                };
                self.started = true;
                return Ok(());
            }
            _ if !self.started => return Ok(()),
            Record::Finish(_) => {
                if let Some(usage) = usage(context.output)? {
                    let event = self.event("usageMetadata", usage, context.output);
                    context.out.push(Frame::Event(event));
                }
                return Ok(());
            }
            _ => {}
        }
        let Some(index) = choice_of(record) else {
            return Ok(());
        };
        if self.choices.len() <= index {
            self.choices.resize_with(index + 1, Choice::default);
        }
        // Parts that precede what fails still reach the client.
        let mut parts = Vec::new();
        let choice = &mut self.choices[index];
        let recorded = choice.record(record, context, &mut parts);
        for part in parts {
            self.part(index, part, context)?;
        }
        recorded?;
        match *record {
            Record::ChoiceEnd { choice, reason } => self.end_choice(choice, reason, context),
            _ => Ok(()),
        }
    }
}
