//! Port of `as-source/{events,usage}.ts`.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use floway_json::string::length;
use floway_json::{Json, JsonObject, ObjectExt, json, json_object};
use floway_protocols::common::Frame;
use floway_protocols::openai_chat_completions::{ChatCompletionsAccumulator, to_input_assistant_message};

use super::turn;
use crate::error::TranslateError;
use crate::ir::output::{
    CallId, CitationKind, FinishReason, ItemContent, ItemPath, Output, PartContent, PartPath, Record, TextPath,
    UsageField,
};
use crate::round_trip::{EmittedField, FieldKind, Fields, FragmentId, TextPlacements, at, digest_of};
use crate::shared::coordinates::{Mapping, TextCoordinates};
use crate::shared::inline;
use crate::{EventWriter, WriteContext};

/// Text and what it is made of.
type TextPiece = (Arc<str>, Vec<FragmentId>);

#[derive(Default)]
struct Choice {
    /// The message as its client sees it.
    turn: ChatCompletionsAccumulator,
    /// The message's own texts, by the name of the field.
    fields: BTreeMap<&'static str, EmittedField>,
    /// The index of each call among the message's.
    calls: HashMap<ItemPath, usize>,
    /// The inputs of the calls, by that index.
    inputs: BTreeMap<usize, (Input, EmittedField)>,
    /// Transcripts so far, which become text when they are complete.
    transcripts: HashMap<PartPath, Vec<TextPiece>>,
}

/// The two kinds of calls: where the input is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Input {
    body: &'static str,
    key: &'static str,
}

impl Input {
    fn of(custom: bool) -> Self {
        if custom {
            Self {
                body: "custom",
                key: "input",
            }
        } else {
            Self {
                body: "function",
                key: "arguments",
            }
        }
    }
}

pub(super) struct Writer {
    /// Every chunk states the usage so far.
    continuous_usage: bool,
    id: Arc<str>,
    created: Json,
    started: bool,
    choices: Vec<Choice>,
}

/// `usageFromIR`, or `None` before any count is known.
fn usage(output: &Output) -> Option<Json> {
    let usage = output.usage.as_ref()?;
    let input = usage.get(UsageField::Input).unwrap_or(0);
    let output = usage.get(UsageField::Output).unwrap_or(0);
    let details = |fields: &[(&str, UsageField)]| {
        let mut details = JsonObject::new();
        for (key, field) in fields {
            if let Some(count) = usage.get(*field) {
                details.insert((*key).to_owned(), count.into());
            }
        }
        (!details.is_empty()).then_some(details)
    };
    Some(json!({
        "prompt_tokens": input,
        "completion_tokens": output,
        "total_tokens": usage.get(UsageField::Total).unwrap_or(input + output),
        "prompt_tokens_details"?: details(&[
            ("cached_tokens", UsageField::CachedInput),
            ("cache_creation_input_tokens", UsageField::CacheCreationInput),
            ("audio_tokens", UsageField::InputAudio),
            ("image_tokens", UsageField::InputImage),
            ("text_tokens", UsageField::InputText),
        ]),
        "completion_tokens_details"?: details(&[
            ("reasoning_tokens", UsageField::Reasoning),
            ("audio_tokens", UsageField::OutputAudio),
            ("text_tokens", UsageField::OutputText),
        ]),
    }))
}

/// An id like OpenAI's, of a random UUID.
fn random_id(mut bytes: [u8; 16]) -> String {
    bytes[6] = bytes[6] & 0x0f | 0x40;
    bytes[8] = bytes[8] & 0x3f | 0x80;
    let mut id = "chatcmpl-".to_owned();
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            id.push('-');
        }
        id.push_str(&format!("{byte:02x}"));
    }
    id
}

/// One token's log probability, with only the fields the protocol has.
fn logprob(token: &Json) -> Result<Json, TranslateError> {
    fn entry(token: &Json) -> JsonObject {
        json_object! {
            "token"?: token.get("token"),
            "logprob"?: token.get("logprob"),
            "bytes"?: token.get("bytes"),
        }
    }
    let is_text = token.get("token").is_some_and(|token| token.as_text().is_some());
    if !is_text || token.get("logprob").and_then(Json::as_number).is_none() {
        return Err(TranslateError::stream("ChatCompletions logprob token requires a token"));
    }
    let mut out = entry(token);
    if let Some(top) = token.get("top_logprobs").and_then(Json::as_array) {
        out.set(
            "top_logprobs",
            top.iter().map(entry).map(Json::from).collect::<Vec<_>>(),
        );
    }
    Ok(out.into())
}

/// The citations of a choice's text parts, which are one text to the client.
fn annotations(items: &[crate::ir::output::Item]) -> Result<Vec<Json>, TranslateError> {
    let mut content = String::new();
    let mut coordinates: Option<TextCoordinates> = None;
    let mut out = Vec::new();
    let parts = items.iter().filter_map(|item| match &item.content {
        ItemContent::Message(parts) => Some(parts),
        _ => None,
    });
    for part in parts.flatten() {
        let PartContent::Text { text, annotations } = &part.content else {
            continue;
        };
        let start = length(&content);
        content.push_str(text);
        if let Some(coordinates) = &mut coordinates {
            coordinates.append(text);
        }
        for citation in annotations.iter().flatten().flatten() {
            let (Some(range), Some(source)) = (citation.text_range, &citation.source) else {
                continue;
            };
            if citation.kind == CitationKind::Document || source.is_null() {
                continue;
            }
            let coordinates =
                coordinates.get_or_insert_with(|| TextCoordinates::new(Mapping::Utf16ToCodePoints, &content));
            let (from, to) = coordinates.wire_range((start + range.0, start + range.1))?;
            let label = citation.label.as_ref().filter(|label| !label.is_null());
            let url_citation = json!({
                "start_index": from as u64,
                "end_index": to as u64,
                "title": label.unwrap_or(source),
                "url": source,
            });
            out.push(json!({ "type": "url_citation", "url_citation": url_citation }));
        }
    }
    Ok(out)
}

impl Writer {
    pub(super) fn new(continuous_usage: bool) -> Self {
        Self {
            continuous_usage,
            id: "".into(),
            created: Json::Null,
            started: false,
            choices: Vec::new(),
        }
    }

    fn chunk(&self, choices: Vec<Json>, usage: Option<Json>, output: &Output) -> Json {
        json!({
            "id": self.id.clone(),
            "object": "chat.completion.chunk",
            "model": output.model.clone().unwrap_or_default(),
            "created": &self.created,
            "choices": choices,
            "usage"?: usage,
            "service_tier"?: output.service_tier.clone(),
        })
    }

    /// Writes `choice`, which states its own index, and keeps it for the
    /// message's sidecar.
    fn emit(&mut self, index: usize, choice: Json, context: &mut WriteContext<'_>) -> Result<(), TranslateError> {
        let output = context.output;
        let usage = self.continuous_usage.then(|| usage(output).unwrap_or(Json::Null));
        let chunk = self.chunk(vec![choice], usage, output);
        let turn = &mut self.choices[index].turn;
        turn.accept(&chunk)
            .map_err(|error| TranslateError::stream(error.to_string()))?;
        context.out.push(Frame::Event(chunk));
        Ok(())
    }

    fn delta(&mut self, index: usize, delta: Json, context: &mut WriteContext<'_>) -> Result<(), TranslateError> {
        let choice = json!({ "index": index as u64, "delta": delta, "finish_reason": Json::Null });
        self.emit(index, choice, context)
    }

    fn open_choice(&mut self, index: usize, context: &mut WriteContext<'_>) -> Result<(), TranslateError> {
        if index < self.choices.len() {
            return Ok(());
        }
        self.choices.push(Choice::default());
        self.delta(index, json!({ "role": "assistant", "content": "" }), context)
    }

    /// Writes text of a field of the message's own.
    fn text(
        &mut self,
        index: usize,
        key: &'static str,
        text: &Arc<str>,
        pieces: &[TextPiece],
        context: &mut WriteContext<'_>,
    ) -> Result<(), TranslateError> {
        let references = &mut context.round_trip.references;
        let field = self.choices[index].fields.entry(key);
        let field = field.or_insert_with(|| references.emitted_field(FieldKind::Text));
        for (text, fragments) in pieces {
            references.emit(field, text, fragments)?;
        }
        let mut delta = JsonObject::new();
        delta.insert(key.to_owned(), text.clone().into());
        self.delta(index, delta.into(), context)
    }

    /// The name and id of a call, again if either comes late.
    fn call(&mut self, path: ItemPath, context: &mut WriteContext<'_>) -> Result<(), TranslateError> {
        let Some(call) = context.output.call(path) else {
            return Ok(());
        };
        let calls = &mut self.choices[path.choice].calls;
        let next = calls.len();
        let index = *calls.entry(path).or_insert(next);
        let id = match &call.id {
            CallId::Known(id) => id.clone(),
            CallId::Unknown | CallId::Absent => format!("{}_{}_{}", self.id, path.choice, path.item),
        };
        let Input { body, .. } = Input::of(call.custom);
        let mut stated = json_object! { "index": index as u64, "id": id, "type": body };
        stated.insert(body.to_owned(), json!({ "name": call.name.as_str() }));
        self.delta(path.choice, json!({ "tool_calls": json!([stated]) }), context)
    }

    fn call_input(
        &mut self,
        path: ItemPath,
        text: &Arc<str>,
        fragments: &[FragmentId],
        context: &mut WriteContext<'_>,
    ) -> Result<(), TranslateError> {
        let Some(call) = context.output.call(path) else {
            return Ok(());
        };
        let choice = &mut self.choices[path.choice];
        let index = choice.calls[&path];
        let input = Input::of(call.custom);
        let references = &mut context.round_trip.references;
        let field = choice.inputs.entry(index);
        let (_, field) = field.or_insert_with(|| (input, references.emitted_field(FieldKind::Text)));
        references.emit(field, text, fragments)?;
        let mut body = JsonObject::new();
        body.insert(input.key.to_owned(), text.clone().into());
        let mut stated = json_object! { "index": index as u64 };
        stated.insert(input.body.to_owned(), body.into());
        self.delta(path.choice, json!({ "tool_calls": json!([stated]) }), context)
    }

    fn append(
        &mut self,
        at: TextPath,
        text: &Arc<str>,
        fragments: &[FragmentId],
        context: &mut WriteContext<'_>,
    ) -> Result<(), TranslateError> {
        let choice = at.item().choice;
        let piece = || (text.clone(), fragments.to_vec());
        match at {
            TextPath::Part(part) => {
                let is_refusal = matches!(context.output.part(part).content, PartContent::Refusal(_));
                let key = if is_refusal { "refusal" } else { "content" };
                self.text(choice, key, text, &[piece()], context)
            }
            TextPath::Reasoning(..) => self.text(choice, "reasoning_text", text, &[piece()], context),
            TextPath::CallInput(call) => self.call_input(call, text, fragments, context),
            TextPath::AudioTranscript(part) => {
                let transcripts = &mut self.choices[choice].transcripts;
                transcripts.entry(part).or_default().push(piece());
                Ok(())
            }
            // OpenAI's audio has an id by which a later request refers to it,
            // and none is there to give.
            TextPath::AudioData(_) => Err(TranslateError::stream(
                "ChatCompletions audio requires replay ID and expiry metadata",
            )),
        }
    }

    fn logprob(
        &mut self,
        (choice, group, token): (usize, usize, usize),
        context: &mut WriteContext<'_>,
    ) -> Result<(), TranslateError> {
        use crate::ir::output::LogprobScope;
        let Some(group) = context.output.choices[choice]
            .logprobs
            .as_ref()
            .map(|groups| &groups[group])
        else {
            return Ok(());
        };
        let is_refusal = match group.scope {
            LogprobScope::Choice => false,
            LogprobScope::TextPart { item, part } => {
                let part = PartPath { choice, item, part };
                matches!(context.output.part(part).content, PartContent::Refusal(_))
            }
        };
        let tokens = json!([logprob(&group.tokens[token])?]);
        let logprobs = if is_refusal {
            json!({ "content": Json::Null, "refusal": tokens })
        } else {
            json!({ "content": tokens, "refusal": Json::Null })
        };
        let stated = json!({
            "index": choice as u64,
            "delta": json!({}),
            "logprobs": logprobs,
            "finish_reason": Json::Null,
        });
        self.emit(choice, stated, context)
    }

    fn message(&self, index: usize) -> Result<Json, TranslateError> {
        let message = self.choices[index].turn.message(index as u64);
        let message = message.map_err(|error| TranslateError::stream(error.to_string()))?;
        message.ok_or_else(|| TranslateError::stream(format!("Missing Chat Completions choice {index} at choice_end")))
    }

    fn end_choice(
        &mut self,
        index: usize,
        reason: FinishReason,
        context: &mut WriteContext<'_>,
    ) -> Result<(), TranslateError> {
        let choice = &context.output.choices[index];
        let annotations = annotations(&choice.items)?;
        if !annotations.is_empty() {
            self.delta(index, json!({ "annotations": annotations }), context)?;
        }
        let refusal = choice.refusal_details.as_ref().map(|details| &details.explanation);
        if let Some(explanation) = inline(refusal) {
            let pieces = [(explanation.clone(), Vec::new())];
            self.text(index, "refusal", explanation, &pieces, context)?;
        }
        let message = self.message(index)?;
        let summary = message.get("reasoning_text").filter(|text| text.is_truthy());
        if let Some(summary) = summary {
            let detail = json!({
                "type": "reasoning.summary",
                "summary": summary,
                "format": "unknown",
                "index": 0.0,
            });
            self.delta(index, json!({ "reasoning_details": json!([detail]) }), context)?;
        }

        let message = self.message(index)?;
        let digest = digest_of(&turn::digest_material(&message, 2))?;
        let turn = message.as_object().map(to_input_assistant_message).unwrap_or_default();
        let choice = &mut self.choices[index];
        let mut fields: Fields<EmittedField> = Vec::new();
        for (key, field) in std::mem::take(&mut choice.fields) {
            fields.push((at![key], field));
        }
        for (index, (Input { body, key }, field)) in std::mem::take(&mut choice.inputs) {
            fields.push((at!["tool_calls", index, body, key], field));
        }
        let sidecar =
            context
                .round_trip
                .encode_sidecar(index, digest, &turn.into(), &fields, &TextPlacements::new())?;
        let details = json!([turn::sidecar_detail(sidecar)]);
        self.delta(index, json!({ "reasoning_details": details }), context)?;
        let reason = match reason {
            FinishReason::Stop => "stop",
            FinishReason::Length => "length",
            FinishReason::ToolCalls => "tool_calls",
            FinishReason::ContentFilter => "content_filter",
        };
        let last = json!({ "index": index as u64, "delta": json!({}), "finish_reason": reason });
        self.emit(index, last, context)
    }

    fn start(
        &mut self,
        id: Option<&str>,
        created: Option<&Json>,
        context: &mut WriteContext<'_>,
    ) -> Result<(), TranslateError> {
        if context.output.model.is_none() {
            return Err(TranslateError::stream(
                "ChatCompletions output requires an IR model before start",
            ));
        }
        self.id = match id {
            Some(id) if !id.is_empty() => id.into(),
            _ => random_id(context.ambient.random()).into(),
        };
        self.created = created.cloned().unwrap_or_else(|| (context.ambient.now)().into());
        self.started = true;
        (0..context.output.choices.len()).try_for_each(|choice| self.open_choice(choice, context))
    }
}

impl EventWriter for Writer {
    fn record(&mut self, context: &mut WriteContext<'_>, record: &Record<'_>) -> Result<(), TranslateError> {
        match *record {
            Record::Error(error) => {
                let event = json!({ "error": turn::write_error(error) });
                context.out.push(Frame::Event(event));
                return Ok(());
            }
            Record::Start { id, created } => return self.start(id, created, context),
            _ if !self.started => return Ok(()),
            _ => {}
        }
        if let Some(choice) = record.written_choice() {
            self.open_choice(choice, context)?;
        }
        match *record {
            Record::ItemStart(item) | Record::CallId(item) | Record::CallName(item) => self.call(item, context),
            Record::Append { at, text, fragments } => self.append(at, text, fragments, context),
            Record::Logprob { choice, group, token } => self.logprob((choice, group, token), context),
            Record::PartEnd(part) => {
                let transcript = context.output.text(TextPath::AudioTranscript(part)).map(Arc::from);
                let Some(transcript) = transcript else {
                    return Ok(());
                };
                let transcripts = &mut self.choices[part.choice].transcripts;
                let pieces = transcripts.remove(&part).unwrap_or_default();
                self.text(part.choice, "content", &transcript, &pieces, context)
            }
            Record::ChoiceEnd { choice, reason } => self.end_choice(choice, reason, context),
            Record::Finish(_) => {
                if let Some(usage) = usage(context.output) {
                    let chunk = self.chunk(Vec::new(), Some(usage), context.output);
                    context.out.push(Frame::Event(chunk));
                }
                context.out.push(Frame::Done);
                Ok(())
            }
            _ => Ok(()),
        }
    }
}
