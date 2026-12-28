//! Port of `as-target/{events,usage}.ts`.

use std::sync::Arc;

use floway_json::{Json, json};
use floway_protocols::common::{Frame, split_inclusive_input_tokens};
use floway_protocols::gemini_generate_content::{
    MISSING_TERMINAL_MESSAGE, Parts, has_part_data, is_error_event, is_prompt_block_reason, is_terminal_finish_reason,
};
use indexmap::IndexMap;

use super::turn::{is_thought, read_error, read_service_tier};
use crate::compose::ToolNames;
use crate::error::TranslateError;
use crate::ir::output::{
    CallId, Citation, CitationKind, FinishReason, Ir, ItemContent, ItemPath, ItemStatus, LogprobScope, OutputCall,
    PartContent, PartPath, ReasoningField, RefusalDetails, TextPath, UsageField,
};
use crate::protocols::EventReader;
use crate::round_trip::{FieldKind, Fields, ReadField, at};
use crate::shared::coordinates::{Mapping, TextCoordinates};
use crate::shared::schema_envelope::unwrap_arguments;
use crate::shared::{array, custom_tool, inline, present, require_object, token_count};

/// Text parts that follow each other, which are one part to the client.
struct TextRun {
    part: PartPath,
    /// Its place among the upstream's parts, counting each run as one.
    logical_index: usize,
    coordinates: Option<TextCoordinates>,
    citations: Vec<Citation>,
}

impl TextRun {
    fn coordinates(&mut self, ir: &Ir) -> Result<&TextCoordinates, TranslateError> {
        let text = ir.output.text(TextPath::Part(self.part)).unwrap_or_default();
        let new = || TextCoordinates::new(Mapping::Utf8ToUtf16, text);
        let coordinates = self.coordinates.get_or_insert_with(new);
        coordinates.assert_covers(text)?;
        Ok(coordinates)
    }
}

#[derive(Default)]
struct Choice {
    index: usize,
    message: Option<ItemPath>,
    reasoning: Option<ItemPath>,
    runs: Vec<TextRun>,
    /// The last run may still grow.
    in_run: bool,
    /// The turn as the upstream states it.
    parts: Parts,
    /// The texts of `parts`, in their order.
    fields: Fields<ReadField>,
    /// The part whose text the last field is.
    text_field: Option<usize>,
    logical_parts: usize,
    in_thought: bool,
    has_calls: bool,
    logprobs: Option<usize>,
    finish: Option<FinishReason>,
}

fn non_empty<'j>(object: &'j Json, key: &str) -> Option<&'j Arc<str>> {
    inline(object.get(key)).filter(|text| !text.is_empty())
}

/// An integer that is zero when it is left out, as proto3 JSON does with zeros.
/// <https://protobuf.dev/programming-guides/json/#presence>
fn position(object: &Json, key: &str) -> Option<f64> {
    object.get(key).map_or(Some(0.0), Json::as_safe_integer)
}

/// `usageToIR`. The prompt and what tools added to it make up the input, and
/// candidates and thoughts the output.
/// <https://ai.google.dev/api/generate-content#UsageMetadata>
fn usage_counts(usage: &Json) -> Result<Vec<(UsageField, u64)>, TranslateError> {
    let count = |name, key: &str| {
        let count = present(usage.get(key)).map(|value| token_count(name, value));
        count.transpose().map_err(TranslateError::from)
    };
    let sum = |left: Option<u64>, right: Option<u64>| {
        (left.is_some() || right.is_some()).then(|| left.unwrap_or(0) + right.unwrap_or(0))
    };
    let mut counts: Vec<(UsageField, u64)> = Vec::new();
    let prompt = count("input_tokens_inclusive", "promptTokenCount")?;
    let tool_prompt = count("input_tokens_inclusive", "toolUsePromptTokenCount")?;
    let input = sum(prompt, tool_prompt);
    counts.extend(input.map(|count| (UsageField::Input, count)));
    let cached = count("cached_input_tokens", "cachedContentTokenCount")?;
    counts.extend(cached.map(|count| (UsageField::CachedInput, count)));
    let total = count("total_tokens", "totalTokenCount")?;
    counts.extend(total.map(|count| (UsageField::Total, count)));
    let candidates = count("output_tokens_inclusive", "candidatesTokenCount")?;
    let thoughts = count("reasoning_tokens", "thoughtsTokenCount")?;
    counts.extend(sum(candidates, thoughts).map(|count| (UsageField::Output, count)));
    counts.extend(thoughts.map(|count| (UsageField::Reasoning, count)));

    for (key, is_input) in [
        ("promptTokensDetails", true),
        ("toolUsePromptTokensDetails", true),
        ("candidatesTokensDetails", false),
    ] {
        for entry in array(usage, key) {
            let (field, name) = match (entry.get("modality").and_then(Json::as_str), is_input) {
                (Some("AUDIO"), true) => (UsageField::InputAudio, "input_audio_tokens"),
                (Some("IMAGE"), true) => (UsageField::InputImage, "input_image_tokens"),
                (Some("TEXT"), true) => (UsageField::InputText, "input_text_tokens"),
                (Some("AUDIO"), false) => (UsageField::OutputAudio, "output_audio_tokens"),
                (Some("TEXT"), false) => (UsageField::OutputText, "output_text_tokens"),
                _ => continue,
            };
            let Some(value) = present(entry.get("tokenCount")) else {
                continue;
            };
            let count = token_count(name, value)?;
            match counts.iter_mut().find(|(known, _)| *known == field) {
                Some((_, known)) => *known += count,
                None => counts.push((field, count)),
            }
        }
    }
    if let Some(input) = input {
        split_inclusive_input_tokens(input as f64, cached.map(|cached| cached as f64), None)?;
    }
    Ok(counts)
}

/// `groundingChunkToCitation`.
fn citation_of(chunk: &Json) -> Option<Citation> {
    let text = |object: &Json, key| non_empty(object, key).cloned().map(Json::from);
    let web = chunk.get("web").unwrap_or(&Json::Null);
    if let Some(source) = text(web, "uri") {
        return Some(Citation {
            kind: CitationKind::Url,
            source: Some(source),
            label: web.get("title").cloned(),
            source_text: None,
            page_range: None,
            text_range: None,
        });
    }
    let retrieved = chunk.get("retrievedContext")?;
    let (source, source_text) = (text(retrieved, "uri"), text(retrieved, "text"));
    if source.is_none() && source_text.is_none() {
        return None;
    }
    let page = retrieved.get("pageNumber").and_then(Json::as_safe_integer);
    let page = page.filter(|page| *page > 0.0);
    Some(Citation {
        kind: CitationKind::Document,
        source,
        label: retrieved.get("title").cloned(),
        source_text,
        page_range: page.map(|page| (page.into(), (page + 1.0).into())),
        text_range: None,
    })
}

impl Choice {
    fn close_text(&mut self, ir: &mut Ir) {
        if std::mem::take(&mut self.in_run)
            && let Some(run) = self.runs.last()
        {
            ir.end_part(run.part);
        }
    }

    fn close_message(&mut self, ir: &mut Ir, status: ItemStatus) {
        self.close_text(ir);
        if let Some(message) = self.message.take() {
            ir.end_item(message, Some(status));
        }
    }

    fn close_reasoning(&mut self, ir: &mut Ir, status: ItemStatus) {
        if let Some(reasoning) = self.reasoning.take() {
            ir.end_item(reasoning, Some(status));
        }
    }

    fn open_message(&mut self, ir: &mut Ir) -> ItemPath {
        self.close_reasoning(ir, ItemStatus::Completed);
        *self.message.get_or_insert_with(|| ir.message(self.index))
    }

    fn part(&mut self, ir: &mut Ir, names: &ToolNames, part: &Json) -> Result<(), TranslateError> {
        let index = self.parts.append(part);
        let text = inline(part.get("text"));
        if is_thought(part) {
            self.close_text(ir);
            self.logical_parts += usize::from(!self.in_thought);
            self.in_thought = true;
            let Some(text) = text.filter(|text| !text.is_empty()) else {
                return Ok(());
            };
            self.close_message(ir, ItemStatus::Completed);
            let reasoning = *self.reasoning.get_or_insert_with(|| {
                let content = ItemContent::Reasoning {
                    summary: Some(vec![String::new()]),
                    content: None,
                };
                ir.item(self.index, content)
            });
            let mut field = ReadField::new(FieldKind::Text);
            let at = TextPath::Reasoning(reasoning, ReasoningField::Summary, 0);
            append(ir, at, text, &mut field);
            self.fields.push((at![0, "parts", index, "text"], field));
            return Ok(());
        }
        if let Some(text) = text {
            if !text.is_empty() {
                self.text(ir, index, text);
            }
            return Ok(());
        }
        if let Some(call) = part.get("functionCall") {
            return self.call(ir, names, index, call);
        }
        if let Some(data) = part.get("inlineData") {
            return self.media(ir, index, data, part.get("audioTranscription"));
        }
        if part.as_object().is_some_and(has_part_data) {
            self.other_part(ir);
        }
        Ok(())
    }

    /// Counts a part that is neither text nor a thought.
    fn other_part(&mut self, ir: &mut Ir) {
        self.close_text(ir);
        self.logical_parts += 1;
        self.in_thought = false;
    }

    fn text(&mut self, ir: &mut Ir, index: usize, text: &Arc<str>) {
        let message = self.open_message(ir);
        if !self.in_run {
            self.runs.push(TextRun {
                part: ir.part(message, PartContent::text()),
                logical_index: self.logical_parts,
                coordinates: None,
                citations: Vec::new(),
            });
            self.logical_parts += 1;
            self.in_thought = false;
            self.in_run = true;
        }
        if self.text_field != Some(index) {
            self.text_field = Some(index);
            let field = ReadField::new(FieldKind::Text);
            self.fields.push((at![0, "parts", index, "text"], field));
        }
        if let (Some(run), Some((_, field))) = (self.runs.last_mut(), self.fields.last_mut()) {
            append(ir, TextPath::Part(run.part), text, field);
            if let Some(coordinates) = &mut run.coordinates {
                coordinates.append(text);
            }
        }
    }

    fn call(&mut self, ir: &mut Ir, names: &ToolNames, index: usize, call: &Json) -> Result<(), TranslateError> {
        self.logical_parts += 1;
        self.in_thought = false;
        self.close_reasoning(ir, ItemStatus::Completed);
        self.close_message(ir, ItemStatus::Completed);
        self.has_calls = true;
        let wire_name = non_empty(call, "name")
            .ok_or_else(|| TranslateError::stream("Gemini GenerateContent functionCall requires a non-empty name"))?;
        let stated = call.get("args");
        let empty = json!({});
        let arguments = require_object(present(stated).unwrap_or(&empty))?;
        let json = arguments.stringify()?;
        let (namespace, name) = names.identity(wire_name);
        let custom = names.custom.contains(&**wire_name);
        let id = non_empty(call, "id").map_or(CallId::Absent, |id| CallId::Known(id.to_string()));
        let content = OutputCall {
            custom,
            id,
            name,
            namespace,
            input: String::new(),
        };
        let item = ir.item(self.index, ItemContent::Call(content));
        let at = TextPath::CallInput(item);

        let mut path = at![0, "parts", index, "functionCall", "args"];
        let (input, field) = if custom {
            let is_empty = arguments.as_object().is_none_or(|arguments| arguments.is_empty());
            let input = if is_empty {
                String::new()
            } else {
                custom_tool::unwrap_input(&json)
            };
            let is_whole = arguments.get("input").and_then(Json::as_str) == Some(&*input);
            path.push("input".into());
            (input, is_whole.then_some(FieldKind::Text))
        } else if names.enveloped.contains(&**wire_name) {
            // The client only sees what is in the envelope.
            let (input, is_object) = unwrap_arguments(&json)?;
            path.push("arguments".into());
            (input, (stated.is_some() && is_object).then_some(FieldKind::Json))
        } else {
            (json, stated.map(|_| FieldKind::Json))
        };
        let input: Arc<str> = input.into();
        match field.filter(|_| !input.is_empty()) {
            Some(kind) => {
                let mut field = ReadField::new(kind);
                append(ir, at, &input, &mut field);
                self.fields.push((path, field));
            }
            None => ir.append(at, &input, &[]),
        }
        ir.end_item(item, Some(ItemStatus::Completed));
        Ok(())
    }

    fn media(
        &mut self,
        ir: &mut Ir,
        index: usize,
        inline_data: &Json,
        transcription: Option<&Json>,
    ) -> Result<(), TranslateError> {
        self.other_part(ir);
        let media_type = inline_data.get("mimeType").and_then(Json::as_str);
        let media_type = media_type
            .ok_or_else(|| TranslateError::stream("Gemini GenerateContent inlineData requires a mimeType"))?;
        let essence = media_type.to_lowercase();
        let is_audio = essence.starts_with("audio/") || transcription.is_some();
        if !is_audio && !essence.starts_with("image/") {
            return Ok(());
        }
        let message = self.open_message(ir);
        if !is_audio {
            let data = inline_data.get("data").and_then(Json::as_text);
            let content = PartContent::Image {
                data: data.cloned().unwrap_or_else(|| "".into()),
                media_type: Some(media_type.to_owned()),
            };
            let part = ir.part(message, content);
            ir.end_part(part);
            return Ok(());
        }
        let transcript = transcription.and_then(|transcription| inline(transcription.get("text")));
        let content = PartContent::Audio {
            data: Some(String::new()),
            transcript: transcript.map(|_| String::new()),
            media_type: Some(media_type.to_owned()),
        };
        let part = ir.part(message, content);
        for (text, at, path) in [
            (
                inline(inline_data.get("data")),
                TextPath::AudioData(part),
                at![0, "parts", index, "inlineData", "data"],
            ),
            (
                transcript,
                TextPath::AudioTranscript(part),
                at![0, "parts", index, "audioTranscription", "text"],
            ),
        ] {
            if let Some(text) = text.filter(|text| !text.is_empty()) {
                let mut field = ReadField::new(FieldKind::Text);
                append(ir, at, text, &mut field);
                self.fields.push((path, field));
            }
        }
        ir.end_part(part);
        Ok(())
    }

    /// The run of text a segment is in, and the byte it starts at.
    ///
    /// Google leaves out `partIndex` and counts bytes of UTF-8 through all
    /// parts of visible text, also where thoughts or tools are between them. A
    /// `partIndex` that is stated is of the parts.
    /// <https://ai.google.dev/api/generate-content#Segment>
    /// <https://github.com/googleapis/python-genai/issues/961#issuecomment-3134170829>
    fn grounded_run(&mut self, ir: &Ir, segment: &Json) -> Result<Option<(usize, f64)>, TranslateError> {
        let Some(part_index) = position(segment, "partIndex") else {
            return Ok(None);
        };
        if part_index != 0.0 {
            let run = self.runs.iter().position(|run| run.logical_index as f64 == part_index);
            return Ok(run.map(|run| (run, 0.0)));
        }
        let Some(last) = self.runs.len().checked_sub(1) else {
            return Ok(None);
        };
        let end = segment.get("endIndex").and_then(Json::as_safe_integer);
        let start = position(segment, "startIndex").filter(|start| end.is_some_and(|end| end > *start));
        let Some(start) = start.filter(|_| last > 0) else {
            return Ok(Some((last, 0.0)));
        };
        let mut offset = 0.0;
        for (index, run) in self.runs.iter_mut().enumerate() {
            let length = run.coordinates(ir)?.length() as f64;
            if start < offset + length || index == last {
                return Ok(Some((index, offset)));
            }
            offset += length;
        }
        Ok(None)
    }

    /// The range of a run that a segment states. Protobuf leaves out a start of
    /// zero.
    /// <https://protobuf.dev/programming-guides/json/#presence>
    fn grounded_range(
        &mut self,
        ir: &Ir,
        run: usize,
        base: f64,
        segment: &Json,
    ) -> Result<Option<(usize, usize)>, TranslateError> {
        let end = segment.get("endIndex").and_then(Json::as_safe_integer);
        let Some((start, end)) = position(segment, "startIndex")
            .zip(end)
            .filter(|(start, end)| end > start)
        else {
            return Ok(None);
        };
        let coordinates = self.runs[run].coordinates(ir)?;
        let available = coordinates.length() as f64;
        let (from, to) = ((start - base).min(available), (end - base).min(available));
        if end - base > available {
            let choice = self.index;
            if from >= to {
                tracing::warn!(
                    choice,
                    "Dropping Gemini GenerateContent grounding range outside streamed text"
                );
            } else {
                tracing::warn!(
                    choice,
                    "Clamping Gemini GenerateContent grounding range to streamed text"
                );
            }
        }
        if from >= to {
            return Ok(None);
        }
        let range = coordinates.utf16_range(Some(&from.into()), Some(&to.into()))?;
        Ok(Some(range))
    }

    /// `applyGroundingMetadata`. Upstreams repeat what they have said before,
    /// but clients only take additions.
    fn grounding(&mut self, ir: &mut Ir, metadata: &Json) -> Result<(), TranslateError> {
        let chunks = array(metadata, "groundingChunks");
        if chunks.is_empty() {
            return Ok(());
        }
        let mut touched: Vec<usize> = Vec::new();
        for support in array(metadata, "groundingSupports") {
            let segment = support.get("segment").unwrap_or(&Json::Null);
            let Some((run, base)) = self.grounded_run(ir, segment)? else {
                continue;
            };
            let is_open = ir.output.is_part_open(self.runs[run].part);
            let mut range = None;
            let indices = array(support, "groundingChunkIndices").iter();
            let chunks = indices.filter_map(|index| chunks.get(usize::try_from(index.as_index()?).ok()?));
            for citation in chunks.filter_map(citation_of) {
                if is_open || !self.runs[run].citations.is_empty() {
                    let range = match range {
                        Some(range) => range,
                        None => *range.insert(self.grounded_range(ir, run, base, segment)?),
                    };
                    let citation = Citation {
                        text_range: range,
                        ..citation
                    };
                    let known = &mut self.runs[run].citations;
                    if known.contains(&citation) {
                        continue;
                    }
                    if is_open {
                        known.push(citation);
                        if !touched.contains(&run) {
                            touched.push(run);
                        }
                        continue;
                    }
                }
                tracing::warn!(
                    choice = self.index,
                    "Dropping Gemini GenerateContent grounding citation for closed text part"
                );
                break;
            }
        }
        for run in touched {
            let run = &self.runs[run];
            ir.annotations(run.part, run.citations.clone());
        }
        Ok(())
    }

    fn logprobs(&mut self, ir: &mut Ir, result: &Json) {
        let top = array(result, "topCandidates");
        let token = |entry: &Json| {
            let token = entry.get("token").filter(|token| token.as_text().is_some())?;
            let logprob = entry
                .get("logProbability")
                .filter(|value| value.as_number().is_some())?;
            Some((token.clone(), logprob.clone()))
        };
        for (index, entry) in array(result, "chosenCandidates").iter().enumerate() {
            let Some((chosen, logprob)) = token(entry) else {
                continue;
            };
            let alternatives = top.get(index).map_or(&[][..], |top| array(top, "candidates"));
            let alternatives = alternatives.iter().filter_map(token);
            let alternatives: Vec<Json> = alternatives
                .map(|(token, logprob)| json!({ "token": token, "logprob": logprob }))
                .collect();
            let group = *self
                .logprobs
                .get_or_insert_with(|| ir.logprob_group(self.index, LogprobScope::Choice));
            let token = json!({
                "token": chosen,
                "logprob": logprob,
                "top_logprobs"?: (!alternatives.is_empty()).then_some(alternatives),
            });
            ir.logprob(self.index, group, token);
        }
    }

    fn end(&mut self, ir: &mut Ir, reason: FinishReason) {
        let status = match reason {
            FinishReason::Length => ItemStatus::Incomplete,
            _ => ItemStatus::Completed,
        };
        self.close_reasoning(ir, status);
        self.close_message(ir, status);
        let content = json!({ "role": "model", "parts": self.parts.to_json() });
        let fields = std::mem::take(&mut self.fields);
        ir.round_trip.assistant_turn(self.index, json!([content]), fields);
        ir.end_choice(self.index, reason);
        self.finish = Some(reason);
    }
}

/// Adds `text`, which is a piece of the upstream's `field`.
fn append(ir: &mut Ir, at: TextPath, text: &Arc<str>, field: &mut ReadField) {
    let fragment = ir.round_trip.references.read(field, text);
    ir.append(at, text, &[fragment]);
}

/// Output nobody can use, or a request that lacks a signature. An agent has to
/// see that the response failed.
/// <https://ai.google.dev/api/generate-content#FinishReason>
fn is_failure(reason: &str) -> bool {
    matches!(
        reason,
        "MALFORMED_FUNCTION_CALL"
            | "UNEXPECTED_TOOL_CALL"
            | "TOO_MANY_TOOL_CALLS"
            | "MISSING_THOUGHT_SIGNATURE"
            | "MALFORMED_RESPONSE"
    )
}

/// `mapFinishReason`.
fn finish_reason(reason: &str, has_calls: bool) -> FinishReason {
    match reason {
        "MAX_TOKENS" => FinishReason::Length,
        "SAFETY"
        | "RECITATION"
        | "BLOCKLIST"
        | "PROHIBITED_CONTENT"
        | "SPII"
        | "IMAGE_SAFETY"
        | "IMAGE_PROHIBITED_CONTENT"
        | "IMAGE_RECITATION" => FinishReason::ContentFilter,
        "STOP" if has_calls => FinishReason::ToolCalls,
        _ => FinishReason::Stop,
    }
}

type Choices = IndexMap<u64, Choice>;

fn open_choice<'c>(choices: &'c mut Choices, ir: &mut Ir, wire_index: u64) -> Result<&'c mut Choice, TranslateError> {
    let index = choices.len();
    let choice = choices.entry(wire_index).or_insert_with(|| Choice {
        index,
        ..Choice::default()
    });
    ir.choice(choice.index)?;
    Ok(choice)
}

pub(super) struct Reader {
    names: ToolNames,
    fallback_model: Option<Arc<str>>,
    /// By the upstream's index, and in the order they came.
    choices: Choices,
    started: bool,
}

impl Reader {
    pub(super) fn new(names: ToolNames, fallback_model: Option<&str>) -> Self {
        Self {
            names,
            fallback_model: fallback_model.filter(|model| !model.is_empty()).map(Arc::from),
            choices: IndexMap::new(),
            started: false,
        }
    }

    fn metadata(&mut self, ir: &mut Ir, event: &Json) -> Result<(), TranslateError> {
        let fallback = self.fallback_model.as_ref().filter(|_| !self.started);
        match non_empty(event, "modelVersion").or(fallback) {
            Some(model) => ir.model(model),
            None if self.started => {}
            None => {
                return Err(TranslateError::stream(
                    "Gemini GenerateContent stream arrived before a non-empty model",
                ));
            }
        }
        if let Some(usage) = present(event.get("usageMetadata")) {
            ir.usage(&usage_counts(usage)?);
            let tier = usage.get("serviceTier").filter(|tier| tier.as_str().is_some());
            if let Some(tier) = inline(tier.map(read_service_tier).as_ref()) {
                ir.service_tier(tier);
            }
        }
        if !self.started {
            ir.start(non_empty(event, "responseId").map(|id| &**id), None);
            self.started = true;
        }
        Ok(())
    }

    fn candidate(&mut self, ir: &mut Ir, candidate: &Json) -> Result<(), TranslateError> {
        let wire_index = match present(candidate.get("index")) {
            None => 0,
            Some(index) => index
                .as_index()
                .ok_or_else(|| TranslateError::stream("Gemini GenerateContent candidate requires a valid index"))?,
        };
        let stated = candidate.get("finishReason");
        let reason = stated
            .filter(|_| is_terminal_finish_reason(stated))
            .and_then(Json::as_str);
        let message = candidate.get("finishMessage");
        let failure = reason.filter(|reason| is_failure(reason));
        let parts = candidate
            .get("content")
            .map_or(&[][..], |content| array(content, "parts"));
        if let Some(reason) = failure
            && parts.is_empty()
            && !self.choices.contains_key(&wire_index)
        {
            fail(ir, reason, message);
            return Ok(());
        }

        let choice = open_choice(&mut self.choices, ir, wire_index)?;
        for part in parts {
            choice.part(ir, &self.names, part)?;
        }
        if let Some(grounding) = candidate.get("groundingMetadata") {
            choice.grounding(ir, grounding)?;
        }
        if let Some(logprobs) = present(candidate.get("logprobsResult")) {
            choice.logprobs(ir, logprobs);
        }
        if let Some(reason) = failure {
            fail(ir, reason, message);
        } else if let Some(reason) = reason {
            let mapped = finish_reason(reason, choice.has_calls);
            if mapped == FinishReason::ContentFilter {
                let details = RefusalDetails {
                    category: reason.into(),
                    explanation: message.cloned().unwrap_or(Json::Null),
                };
                ir.refusal_details(choice.index, details);
            }
            choice.end(ir, mapped);
        }
        Ok(())
    }
}

fn fail(ir: &mut Ir, reason: &str, message: Option<&Json>) {
    let details = message.and_then(Json::as_str).filter(|message| !message.is_empty());
    let suffix = details.map(|message| format!(": {message}")).unwrap_or_default();
    let error = floway_json::json_object! {
        "message": format!("GenerateContent ended the response with {reason}{suffix}"),
        "type": "api_error",
        "code": reason,
    };
    ir.error(&error);
}

impl EventReader for Reader {
    fn frame(&mut self, ir: &mut Ir, frame: &Frame) -> Result<(), TranslateError> {
        let Frame::Event(event) = frame else {
            return self.end(ir);
        };
        if is_error_event(event) {
            ir.error(&read_error(event));
            return Ok(());
        }
        self.metadata(ir, event)?;
        let feedback = event.get("promptFeedback").unwrap_or(&Json::Null);
        let block_reason = feedback.get("blockReason");
        if is_prompt_block_reason(block_reason) {
            let choice = open_choice(&mut self.choices, ir, 0)?;
            let explanation = present(feedback.get("blockReasonMessage"));
            let details = RefusalDetails {
                category: block_reason.cloned().unwrap_or(Json::Null),
                explanation: explanation.cloned().unwrap_or(Json::Null),
            };
            ir.refusal_details(choice.index, details);
            choice.end(ir, FinishReason::ContentFilter);
            return self.end(ir);
        }
        for candidate in array(event, "candidates") {
            self.candidate(ir, candidate)?;
            if ir.is_finished() {
                break;
            }
        }
        Ok(())
    }

    fn end(&mut self, ir: &mut Ir) -> Result<(), TranslateError> {
        let reasons = self.choices.values().map(|choice| choice.finish);
        let reasons = reasons
            .collect::<Option<Vec<_>>>()
            .filter(|reasons| !reasons.is_empty());
        let reasons = reasons.ok_or_else(|| TranslateError::stream(MISSING_TERMINAL_MESSAGE))?;
        ir.finish(if reasons.contains(&FinishReason::Length) {
            ItemStatus::Incomplete
        } else {
            ItemStatus::Completed
        });
        Ok(())
    }
}
