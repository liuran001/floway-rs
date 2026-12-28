//! Port of `as-target/{events,usage,error,assistant-turn}.ts`.

use std::sync::Arc;

use floway_json::{Json, JsonObject, json_object};
use floway_protocols::common::{Frame, interpolate, split_inclusive_input_tokens};
use floway_protocols::openai_responses::{ResponsesAccumulator, is_terminal_event, to_input_item};
use indexmap::IndexMap;

use super::turn::is_call;
use crate::error::TranslateError;
use crate::ir::output::{
    CallId, Citation, CitationKind, FinishReason, Ir, ItemContent, ItemPath, ItemStatus, LogprobScope, OutputCall,
    PartContent, PartPath, ReasoningField, RefusalDetails, TextPath, UsageField,
};
use crate::protocols::EventReader;
use crate::round_trip::{FieldKind, Fields, ReadField, at};
use crate::shared::coordinates::{Mapping, TextCoordinates};
use crate::shared::{api_error, array, inline, kind, present, string, token_count};

fn error(message: impl Into<String>) -> TranslateError {
    TranslateError::stream(message)
}

/// The text of a field, and where it goes.
struct TextTarget {
    at: TextPath,
    field: ReadField,
}

/// What was made of an annotation at each of the upstream's indices.
#[derive(Default)]
struct Annotations {
    ordinals: Vec<Option<usize>>,
    next: usize,
}

enum MessagePart {
    Text {
        part: PartPath,
        target: TextTarget,
        coordinates: Option<TextCoordinates>,
        annotations: Annotations,
        logprobs: Option<usize>,
    },
    Refusal {
        part: PartPath,
        target: TextTarget,
    },
}

enum ItemState {
    Message {
        item: ItemPath,
        parts: Vec<MessagePart>,
    },
    Reasoning {
        /// Opens with its first text.
        item: Option<ItemPath>,
        /// Of the summary and the content.
        texts: [Vec<TextTarget>; 2],
    },
    Call {
        item: ItemPath,
        target: TextTarget,
    },
    Image {
        item: ItemPath,
        part: Option<PartPath>,
    },
    /// Nothing another protocol could state.
    Other,
}

struct OutputItem {
    kind: String,
    id: String,
    /// The group of a call, which is part of what names it.
    namespace: Option<Json>,
    state: ItemState,
    closed: bool,
}

#[derive(Default)]
struct Audio {
    part: Option<PartPath>,
    /// Of the bytes and the transcript.
    stated: [bool; 2],
    done: [bool; 2],
}

#[derive(Default)]
pub(super) struct Reader {
    items: IndexMap<u64, OutputItem>,
    accumulator: ResponsesAccumulator,
    model: Option<Arc<str>>,
    started: bool,
    audio: Audio,
    has_calls: bool,
}

/// `usageToIR`.
fn usage_counts(usage: &Json) -> Result<Vec<(UsageField, u64)>, TranslateError> {
    let field = |details: Option<&str>, key: &str| {
        let object = details.map_or(Some(usage), |details| usage.get(details));
        present(object.and_then(|object| object.get(key)))
    };
    let (input, output) = (Some("input_tokens_details"), Some("output_tokens_details"));
    let cache_creation = field(input, "cache_creation_input_tokens").or_else(|| field(input, "cache_write_tokens"));
    let mut counts = Vec::new();
    for (kind, name, value) in [
        (UsageField::Input, "input_tokens_inclusive", field(None, "input_tokens")),
        (
            UsageField::Output,
            "output_tokens_inclusive",
            field(None, "output_tokens"),
        ),
        (UsageField::Total, "total_tokens", field(None, "total_tokens")),
        (
            UsageField::CachedInput,
            "cached_input_tokens",
            field(input, "cached_tokens"),
        ),
        (
            UsageField::CacheCreationInput,
            "cache_creation_input_tokens",
            cache_creation,
        ),
        (
            UsageField::Reasoning,
            "reasoning_tokens",
            field(output, "reasoning_tokens"),
        ),
        (
            UsageField::InputAudio,
            "input_audio_tokens",
            field(input, "audio_tokens"),
        ),
        (UsageField::InputText, "input_text_tokens", field(input, "text_tokens")),
        (
            UsageField::InputImage,
            "input_image_tokens",
            field(input, "image_tokens"),
        ),
        (
            UsageField::OutputAudio,
            "output_audio_tokens",
            field(output, "audio_tokens"),
        ),
        (
            UsageField::OutputText,
            "output_text_tokens",
            field(output, "text_tokens"),
        ),
    ] {
        if let Some(value) = value {
            counts.push((kind, token_count(name, value)?));
        }
    }
    let count = |wanted| {
        let count = counts.iter().find(|(kind, _)| *kind == wanted);
        count.map(|(_, count)| *count as f64)
    };
    if let Some(total) = count(UsageField::Input) {
        split_inclusive_input_tokens(
            total,
            count(UsageField::CachedInput),
            count(UsageField::CacheCreationInput),
        )?;
    }
    Ok(counts)
}

/// How messages spell the place of a text.
fn spelled(ir: &Ir, at: TextPath) -> String {
    let ItemPath { choice, item } = at.item();
    let rest = match at {
        TextPath::Part(path) => {
            let key = match &ir.output.part(path).content {
                PartContent::Refusal(_) => "refusal",
                _ => "text",
            };
            format!("\"content\",{},\"{key}\"", path.part)
        }
        TextPath::AudioData(path) => format!("\"content\",{},\"audio\",\"data\"", path.part),
        TextPath::AudioTranscript(path) => format!("\"content\",{},\"audio\",\"transcript\"", path.part),
        TextPath::Reasoning(_, ReasoningField::Summary, index) => format!("\"summary\",{index}"),
        TextPath::Reasoning(_, ReasoningField::Content, index) => format!("\"content\",{index}"),
        TextPath::CallInput(call) => match ir.output.call(call) {
            Some(call) if call.custom => "\"input\"".to_owned(),
            _ => "\"arguments\"".to_owned(),
        },
    };
    format!("[\"choices\",{choice},\"items\",{item},{rest}]")
}

fn conflict(path: impl std::fmt::Display) -> TranslateError {
    error(format!("Responses snapshot conflicts with streamed value at {path}"))
}

impl TextTarget {
    fn new(at: TextPath) -> Self {
        Self {
            at,
            field: ReadField::new(FieldKind::Text),
        }
    }

    fn append(&mut self, ir: &mut Ir, text: &Arc<str>) {
        if text.is_empty() {
            return;
        }
        if self.field.is_valid() {
            let fragment = ir.round_trip.references.read(&mut self.field, text);
            ir.append(self.at, text, &[fragment]);
        } else {
            ir.append(self.at, text, &[]);
        }
    }

    /// Adds what a complete text has beyond the text so far, and returns it.
    /// Some upstreams state an empty text where they have streamed one, which
    /// is no text to replace it with.
    ///
    /// <https://github.com/openai/openai-node/blob/7423ac3e9351c46300cd094479cded5551a72eb4/src/internal/responses/response-accumulator.ts#L836-L858>
    /// <https://github.com/langchain-ai/langchain/issues/37625>
    /// <https://github.com/can1357/oh-my-pi/issues/5146>
    /// <https://github.com/can1357/oh-my-pi/pull/5149>
    fn reconcile(&mut self, ir: &mut Ir, snapshot: Option<&Json>) -> Result<Option<Arc<str>>, TranslateError> {
        let Some(snapshot) = inline(snapshot) else {
            return Err(error(format!(
                "Responses text snapshot must be a string at {}",
                spelled(ir, self.at)
            )));
        };
        let current = ir.output.text(self.at).unwrap_or_default();
        if snapshot.is_empty() || **snapshot == *current {
            return Ok(None);
        }
        let Some(rest) = snapshot.strip_prefix(current) else {
            return Err(error(format!(
                "Responses snapshot cannot replace streamed text at {}",
                spelled(ir, self.at)
            )));
        };
        let rest = if current.is_empty() {
            snapshot.clone()
        } else {
            // What was missing is no piece the upstream streamed.
            self.field.invalidate();
            rest.into()
        };
        self.append(ir, &rest);
        Ok(Some(rest))
    }
}

/// `annotationToIR`.
fn citation(
    coordinates: &mut Option<TextCoordinates>,
    text: &str,
    annotation: &Json,
) -> Result<Option<Citation>, TranslateError> {
    let field = |key: &str| annotation.get(key).cloned();
    let mut range = || {
        let coordinates = coordinates.get_or_insert_with(|| TextCoordinates::new(Mapping::CodePointsToUtf16, text));
        coordinates.assert_covers(text)?;
        coordinates.utf16_range(annotation.get("start_index"), annotation.get("end_index"))
    };
    let (kind, source, label, text_range) = match kind(annotation) {
        "url_citation" => (CitationKind::Url, "url", Some("title"), Some(range()?)),
        "file_citation" => (CitationKind::Document, "file_id", Some("filename"), None),
        "container_file_citation" => (CitationKind::Document, "file_id", Some("filename"), Some(range()?)),
        "file_path" => (CitationKind::Document, "file_id", None, None),
        _ => return Ok(None),
    };
    Ok(Some(Citation {
        kind,
        source: field(source),
        label: label.and_then(field),
        source_text: None,
        page_range: None,
        text_range,
    }))
}

fn ensure_annotations(ir: &mut Ir, part: PartPath) {
    if let PartContent::Text { annotations: None, .. } = &ir.output.part(part).content {
        ir.annotations(part, Vec::new());
    }
}

/// Adds the citation, unless it is there and the same.
fn state_citation(ir: &mut Ir, part: PartPath, index: usize, citation: Citation) -> Result<(), TranslateError> {
    let PartContent::Text { annotations, .. } = &ir.output.part(part).content else {
        return Ok(());
    };
    let known = annotations.iter().flatten().flatten();
    match known.clone().nth(index) {
        Some(known) if *known == citation => {}
        Some(_) => {
            let PartPath { choice, item, part } = part;
            return Err(conflict(format!(
                "[\"choices\",{choice},\"items\",{item},\"content\",{part},\"annotations\",{index}]"
            )));
        }
        None if index == known.count() => ir.annotation(part, citation),
        None => return Err(error("output IR array insertion must use the next index")),
    }
    Ok(())
}

impl MessagePart {
    fn path(&self) -> PartPath {
        match self {
            Self::Text { part, .. } | Self::Refusal { part, .. } => *part,
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Text { .. } => "output_text",
            Self::Refusal { .. } => "refusal",
        }
    }

    fn append(&mut self, ir: &mut Ir, text: &Arc<str>) {
        match self {
            Self::Text {
                target, coordinates, ..
            } => {
                target.append(ir, text);
                if let Some(coordinates) = coordinates {
                    coordinates.append(text);
                }
            }
            Self::Refusal { target, .. } => target.append(ir, text),
        }
    }

    fn reconcile(&mut self, ir: &mut Ir, snapshot: Option<&Json>) -> Result<(), TranslateError> {
        match self {
            Self::Text {
                target, coordinates, ..
            } => {
                let added = target.reconcile(ir, snapshot)?;
                if let (Some(coordinates), Some(added)) = (coordinates, added) {
                    coordinates.append(&added);
                }
            }
            Self::Refusal { target, .. } => {
                target.reconcile(ir, snapshot)?;
            }
        }
        Ok(())
    }

    /// One annotation as it is streamed.
    fn annotation(&mut self, ir: &mut Ir, event: &Json) -> Result<(), TranslateError> {
        let Self::Text {
            part,
            coordinates,
            annotations,
            ..
        } = self
        else {
            return Err(error("Responses output-text annotation requires an output-text part"));
        };
        let index = event.get("annotation_index");
        let index = index.and_then(Json::as_index).ok_or_else(|| {
            error(format!(
                "Responses annotation_index must be a nonnegative safe integer: {}",
                interpolate(index)
            ))
        })?;
        let text = ir.output.text(TextPath::Part(*part)).unwrap_or_default();
        let stated = event.get("annotation").unwrap_or(&Json::Null);
        let citation = citation(coordinates, text, stated)?;
        let ordinal = match annotations.ordinals.get(index as usize) {
            Some(ordinal) if ordinal.is_some() != citation.is_some() => {
                return Err(error(format!(
                    "Responses annotation changed projection at index {index}"
                )));
            }
            Some(ordinal) => *ordinal,
            None if index != annotations.ordinals.len() as u64 => {
                return Err(error("Responses annotation indexes must be contiguous"));
            }
            None => {
                let ordinal = citation.is_some().then_some(annotations.next);
                annotations.next += usize::from(ordinal.is_some());
                annotations.ordinals.push(ordinal);
                ordinal
            }
        };
        if let (Some(citation), Some(ordinal)) = (citation, ordinal) {
            ensure_annotations(ir, *part);
            state_citation(ir, *part, ordinal, citation)?;
        }
        Ok(())
    }

    /// All annotations of `text`, the part's as the snapshot has it.
    fn annotations(&mut self, ir: &mut Ir, text: &str, stated: Option<&[Json]>) -> Result<(), TranslateError> {
        let Self::Text {
            part,
            coordinates,
            annotations,
            ..
        } = self
        else {
            return Ok(());
        };
        let Some(stated) = stated else { return Ok(()) };
        ensure_annotations(ir, *part);
        let citations = stated.iter().map(|annotation| citation(coordinates, text, annotation));
        let citations: Vec<_> = citations.collect::<Result<_, _>>()?;
        for (index, citation) in citations.into_iter().flatten().enumerate() {
            state_citation(ir, *part, index, citation)?;
        }
        if annotations.ordinals.is_empty() {
            let mut ordinals = 0..;
            annotations.ordinals = stated
                .iter()
                .map(|annotation| if annotation.is_null() { None } else { ordinals.next() })
                .collect();
            annotations.next = ordinals.start;
        }
        Ok(())
    }

    /// Token log probabilities: more of them, or all if they are of a snapshot.
    fn logprobs(&mut self, ir: &mut Ir, tokens: &[Json], is_snapshot: bool) -> Result<(), TranslateError> {
        let Self::Text { part, logprobs, .. } = self else {
            return Ok(());
        };
        if tokens.is_empty() {
            return Ok(());
        }
        let scope = LogprobScope::TextPart {
            item: part.item,
            part: part.part,
        };
        let group = *logprobs.get_or_insert_with(|| ir.logprob_group(0, scope));
        for (index, token) in tokens.iter().enumerate() {
            let groups = ir.output.choices[0].logprobs.as_ref();
            let known = groups.and_then(|groups| groups[group].tokens.get(index));
            match known.filter(|_| is_snapshot) {
                Some(known) if known == token => {}
                Some(_) => {
                    return Err(conflict(format!(
                        "[\"choices\",0,\"logprobs\",{group},\"tokens\",{index}]"
                    )));
                }
                None => ir.logprob(0, group, token.clone()),
            }
        }
        Ok(())
    }
}

/// The part of a message at an index the upstream states, new if it comes next.
fn message_part<'s>(
    state: &'s mut ItemState,
    ir: &mut Ir,
    index: Option<u64>,
    content: PartContent,
) -> Result<&'s mut MessagePart, TranslateError> {
    let ItemState::Message { item, parts } = state else {
        return Err(error("Responses content part requires a message item"));
    };
    let index = index.map(|index| index as usize).filter(|index| *index <= parts.len());
    let index = index.ok_or_else(|| error("Responses content indexes must be contiguous"))?;
    let is_refusal = matches!(content, PartContent::Refusal(_));
    if index == parts.len() {
        let part = ir.part(*item, content);
        let target = TextTarget::new(TextPath::Part(part));
        parts.push(if is_refusal {
            MessagePart::Refusal { part, target }
        } else {
            MessagePart::Text {
                part,
                target,
                coordinates: None,
                annotations: Annotations::default(),
                logprobs: None,
            }
        });
    }
    let part = &mut parts[index];
    let wanted = if is_refusal { "refusal" } else { "output_text" };
    if part.name() != wanted {
        return Err(error(format!(
            "Responses content part type changed from {} to {wanted}",
            part.name()
        )));
    }
    Ok(part)
}

fn text_content(has_annotations: bool) -> PartContent {
    PartContent::Text {
        text: String::new(),
        annotations: has_annotations.then(|| Some(Vec::new())),
    }
}

fn reasoning_text<'s>(
    state: &'s mut ItemState,
    ir: &mut Ir,
    field: ReasoningField,
    index: Option<u64>,
) -> Result<&'s mut TextTarget, TranslateError> {
    let ItemState::Reasoning { item, texts } = state else {
        return Err(error("Responses reasoning text requires a reasoning item"));
    };
    let (texts, name) = match field {
        ReasoningField::Summary => (&mut texts[0], "summary"),
        ReasoningField::Content => (&mut texts[1], "content"),
    };
    let item = *item.get_or_insert_with(|| {
        let content = ItemContent::Reasoning {
            summary: None,
            content: None,
        };
        ir.item(0, content)
    });
    let index = index.map(|index| index as usize).filter(|index| *index <= texts.len());
    let index = index.ok_or_else(|| error(format!("Responses {name} index is not contiguous")))?;
    if index == texts.len() {
        let at = TextPath::Reasoning(item, field, index);
        ir.ensure_text(at);
        texts.push(TextTarget::new(at));
    }
    Ok(&mut texts[index])
}

/// The input of a call, which `custom` says the kind of.
fn call_text<'s>(
    state: &'s mut ItemState,
    ir: &Ir,
    custom: bool,
    what: &str,
) -> Result<&'s mut TextTarget, TranslateError> {
    let ItemState::Call { item, target } = state else {
        return Err(error("Responses tool text requires a tool item"));
    };
    if ir.output.call(*item).is_none_or(|call| call.custom != custom) {
        return Err(error(format!("Responses tool {what} does not match its native item")));
    }
    Ok(target)
}

impl OutputItem {
    fn open(ir: &mut Ir, item: &Json) -> Result<Self, TranslateError> {
        let id = string(item, "id").ok_or_else(|| error("Responses output items require an id"))?;
        let state = match kind(item) {
            "message" => ItemState::Message {
                item: ir.message(0),
                parts: Vec::new(),
            },
            "image_generation_call" => ItemState::Image {
                item: ir.message(0),
                part: None,
            },
            "reasoning" => ItemState::Reasoning {
                item: None,
                texts: Default::default(),
            },
            kind @ ("function_call" | "custom_tool_call") => {
                let name = string(item, "name").ok_or_else(|| error("output IR calls require a name"))?;
                let call = OutputCall {
                    custom: kind == "custom_tool_call",
                    id: string(item, "call_id").map_or(CallId::Unknown, CallId::Known),
                    name,
                    namespace: string(item, "namespace"),
                    input: String::new(),
                };
                let item = ir.item(0, ItemContent::Call(call));
                let target = TextTarget::new(TextPath::CallInput(item));
                ItemState::Call { item, target }
            }
            _ => ItemState::Other,
        };
        Ok(Self {
            kind: kind(item).to_owned(),
            id,
            namespace: item.get("namespace").filter(|_| is_call(item)).cloned(),
            state,
            closed: false,
        })
    }

    /// Fails unless the item is still the one it was opened as.
    fn assert_same(&self, item: &Json) -> Result<(), TranslateError> {
        if kind(item) != self.kind {
            return Err(error(format!(
                "Responses output item type changed from {} to {}",
                self.kind,
                kind(item)
            )));
        }
        if item.get("id").and_then(Json::as_str) != Some(&self.id) {
            return Err(error(format!(
                "Responses output item id changed from {} to {}",
                self.id,
                interpolate(item.get("id"))
            )));
        }
        let namespace = item.get("namespace").filter(|_| is_call(item));
        if namespace != self.namespace.as_ref() {
            return Err(error(format!(
                "Responses output item namespace changed from {} to {}",
                interpolate(self.namespace.as_ref()),
                interpolate(namespace)
            )));
        }
        Ok(())
    }

    /// `reconcilePart`.
    fn part(&mut self, ir: &mut Ir, index: Option<u64>, part: &Json) -> Result<(), TranslateError> {
        match (&self.state, kind(part)) {
            (ItemState::Message { .. }, "output_text") => {
                let annotations = part.get("annotations").and_then(Json::as_array);
                let content = text_content(annotations.is_some());
                let text = message_part(&mut self.state, ir, index, content)?;
                text.reconcile(ir, part.get("text"))?;
                let snapshot = part.get("text").and_then(Json::as_str).unwrap_or_default();
                text.annotations(ir, snapshot, annotations)?;
                text.logprobs(ir, array(part, "logprobs"), true)
            }
            (ItemState::Message { .. }, "refusal") => {
                let content = PartContent::Refusal(String::new());
                message_part(&mut self.state, ir, index, content)?.reconcile(ir, part.get("refusal"))
            }
            (ItemState::Message { .. }, other) => Err(error(format!("Responses message cannot contain {other}"))),
            (ItemState::Reasoning { .. }, "reasoning_text") => {
                let text = reasoning_text(&mut self.state, ir, ReasoningField::Content, index)?;
                text.reconcile(ir, part.get("text")).map(|_| ())
            }
            (ItemState::Reasoning { .. }, other) => Err(error(format!("Responses reasoning cannot contain {other}"))),
            _ => Ok(()),
        }
    }

    /// `reconcileItem`: adds what the item has beyond what was streamed of it.
    fn reconcile(&mut self, ir: &mut Ir, item: &Json) -> Result<(), TranslateError> {
        self.assert_same(item)?;
        let list = |key: &str| item.get(key).and_then(Json::as_array);
        match &mut self.state {
            ItemState::Reasoning { .. } => {
                let summary = list("summary").ok_or_else(|| error("Responses reasoning snapshot requires summary"))?;
                let lists = [
                    (ReasoningField::Summary, summary),
                    (ReasoningField::Content, list("content").unwrap_or_default()),
                ];
                for (field, parts) in lists {
                    for (index, part) in parts.iter().enumerate() {
                        let text = reasoning_text(&mut self.state, ir, field, Some(index as u64))?;
                        text.reconcile(ir, part.get("text"))?;
                    }
                }
            }
            ItemState::Message { .. } => {
                let parts = list("content").ok_or_else(|| error("Responses message snapshot requires content"))?;
                for (index, part) in parts.iter().enumerate() {
                    self.part(ir, Some(index as u64), part)?;
                }
            }
            ItemState::Call { item: call, target } => {
                let (call, choice, index) = (*call, call.choice, call.item);
                let path = |key: &str| format!("[\"choices\",{choice},\"items\",{index},\"{key}\"]");
                let Some(known) = ir.output.call(call) else {
                    return Ok(());
                };
                let custom = known.custom;
                let is_renamed = item.get("name").is_some_and(|name| name.as_str() != Some(&known.name));
                match (string(item, "call_id"), &known.id) {
                    (Some(id), CallId::Known(known)) if id != *known => return Err(conflict(path("call_id"))),
                    (Some(id), CallId::Unknown) => ir.call_id(call, CallId::Known(id)),
                    _ => {}
                }
                if is_renamed {
                    return Err(conflict(path("name")));
                }
                target.reconcile(ir, item.get(if custom { "input" } else { "arguments" }))?;
            }
            ItemState::Image { item: message, part } => {
                let Some(result) = present(item.get("result")) else {
                    return Ok(());
                };
                let format =
                    present(item.get("output_format")).map(|format| format!("image/{}", interpolate(Some(format))));
                let Some(part) = *part else {
                    let data = result.as_text().cloned().unwrap_or_else(|| "".into());
                    let media_type = format;
                    *part = Some(ir.part(*message, PartContent::Image { data, media_type }));
                    return Ok(());
                };
                let PartContent::Image { data, media_type } = &ir.output.part(part).content else {
                    return Err(error("Responses image state is invalid"));
                };
                let path = |key: &str| {
                    let PartPath { choice, item, part } = part;
                    format!("[\"choices\",{choice},\"items\",{item},\"content\",{part},\"image\",\"{key}\"]")
                };
                if result.as_text() != Some(data) {
                    return Err(conflict(path("data")));
                }
                match (&format, media_type) {
                    (Some(stated), Some(known)) if stated != known => return Err(conflict(path("media_type"))),
                    (Some(stated), None) => ir.image_type(part, stated),
                    _ => {}
                }
            }
            ItemState::Other => {}
        }
        Ok(())
    }

    fn close(&mut self, ir: &mut Ir, item: &Json) {
        let is_incomplete = item.get("status").and_then(Json::as_str) == Some("incomplete");
        let open = match &mut self.state {
            ItemState::Message { item: message, parts } => {
                parts.truncate(array(item, "content").len());
                Some(*message)
            }
            ItemState::Reasoning { item: reasoning, texts } => {
                texts[0].truncate(array(item, "summary").len());
                texts[1].truncate(array(item, "content").len());
                *reasoning
            }
            ItemState::Call { item, .. } | ItemState::Image { item, .. } => Some(*item),
            ItemState::Other => None,
        };
        if let Some(open) = open {
            ir.end_item(open, is_incomplete.then_some(ItemStatus::Incomplete));
        }
        self.closed = true;
    }

    /// Where the item's texts are in the turn.
    fn into_fields(self, index: usize, out: &mut Fields<ReadField>) {
        match self.state {
            ItemState::Message { parts, .. } => {
                for (part, stated) in parts.into_iter().enumerate() {
                    out.push(match stated {
                        MessagePart::Text { target, .. } => (at![index, "content", part, "text"], target.field),
                        MessagePart::Refusal { target, .. } => (at![index, "content", part, "refusal"], target.field),
                    });
                }
            }
            ItemState::Reasoning { texts, .. } => {
                for (list, texts) in ["summary", "content"].into_iter().zip(texts) {
                    let texts = texts.into_iter().enumerate();
                    out.extend(texts.map(|(text, target)| (at![index, list, text, "text"], target.field)));
                }
            }
            ItemState::Call { target, .. } => {
                let key = if self.kind == "custom_tool_call" {
                    "input"
                } else {
                    "arguments"
                };
                out.push((at![index, key], target.field));
            }
            ItemState::Image { .. } | ItemState::Other => {}
        }
    }

    /// An event about an item that is open.
    fn event(&mut self, ir: &mut Ir, event: &Json) -> Result<(), TranslateError> {
        if matches!(self.state, ItemState::Other) {
            return Ok(());
        }
        let index = |key: &str| event.get(key).and_then(Json::as_index);
        let no_text: Arc<str> = "".into();
        let delta = inline(event.get("delta")).unwrap_or(&no_text);
        let logprobs = array(event, "logprobs");
        let content_index = index("content_index");
        match kind(event) {
            kind @ ("response.content_part.added" | "response.content_part.done") => {
                self.part(ir, content_index, event.get("part").unwrap_or(&Json::Null))?;
                if let ItemState::Message { parts, .. } = &self.state
                    && kind == "response.content_part.done"
                {
                    let part = content_index.and_then(|index| parts.get(index as usize));
                    let part = part.ok_or_else(|| error("Responses content part state is invalid"))?;
                    ir.end_part(part.path());
                }
            }
            "response.reasoning_summary_part.added" | "response.reasoning_summary_part.done" => {
                let text = reasoning_text(&mut self.state, ir, ReasoningField::Summary, index("summary_index"))?;
                text.reconcile(ir, event.get("part").and_then(|part| part.get("text")))?;
            }
            "response.output_text.delta" => {
                let part = message_part(&mut self.state, ir, content_index, text_content(true))?;
                part.append(ir, delta);
                part.logprobs(ir, logprobs, false)?;
            }
            "response.output_text.done" => {
                let part = message_part(&mut self.state, ir, content_index, text_content(true))?;
                part.reconcile(ir, event.get("text"))?;
                part.logprobs(ir, logprobs, true)?;
            }
            "response.refusal.delta" => {
                let content = PartContent::Refusal(String::new());
                message_part(&mut self.state, ir, content_index, content)?.append(ir, delta);
            }
            "response.refusal.done" => {
                let content = PartContent::Refusal(String::new());
                let part = message_part(&mut self.state, ir, content_index, content)?;
                part.reconcile(ir, event.get("refusal"))?;
            }
            "response.output_text.annotation.added" => {
                let part = match &mut self.state {
                    ItemState::Message { parts, .. } => content_index.and_then(|index| parts.get_mut(index as usize)),
                    _ => None,
                };
                let part =
                    part.ok_or_else(|| error("Responses output-text annotation requires an output-text part"))?;
                part.annotation(ir, event)?;
            }
            kind @ ("response.function_call_arguments.delta" | "response.custom_tool_call_input.delta") => {
                let custom = kind == "response.custom_tool_call_input.delta";
                call_text(&mut self.state, ir, custom, "delta")?.append(ir, delta);
            }
            kind @ ("response.function_call_arguments.done" | "response.custom_tool_call_input.done") => {
                let custom = kind == "response.custom_tool_call_input.done";
                let snapshot = event.get(if custom { "input" } else { "arguments" });
                call_text(&mut self.state, ir, custom, "completion")?.reconcile(ir, snapshot)?;
            }
            "response.reasoning_summary_text.delta" => {
                let index = index("summary_index");
                reasoning_text(&mut self.state, ir, ReasoningField::Summary, index)?.append(ir, delta);
            }
            "response.reasoning_text.delta" | "response.reasoning.delta" => {
                reasoning_text(&mut self.state, ir, ReasoningField::Content, content_index)?.append(ir, delta);
            }
            "response.reasoning_summary_text.done" => {
                let index = index("summary_index");
                let text = reasoning_text(&mut self.state, ir, ReasoningField::Summary, index)?;
                text.reconcile(ir, event.get("text"))?;
            }
            "response.reasoning_text.done" | "response.reasoning.done" => {
                let text = reasoning_text(&mut self.state, ir, ReasoningField::Content, content_index)?;
                text.reconcile(ir, event.get("text"))?;
            }
            _ => {}
        }
        Ok(())
    }
}

/// Whether a finished item is still the same. A response may state its
/// reasoning encrypted anew, and what the item ended with is what counts.
///
/// <https://github.com/openai/openai-node/blob/7423ac3e9351c46300cd094479cded5551a72eb4/src/resources/responses/responses.ts#L7292-L7298>
fn is_same_item(closed: &Json, stated: &Json) -> bool {
    let without_sidecar = |item: &Json| {
        let mut item = item.clone();
        if let Some(item) = item.as_object_mut() {
            item.shift_remove("encrypted_content");
        }
        item
    };
    if kind(closed) == "reasoning" && kind(stated) == "reasoning" {
        without_sidecar(closed) == without_sidecar(stated)
    } else {
        closed == stated
    }
}

/// `openaiResponsesErrorFrom{Event,Failed}`.
fn stated_error(value: &Json, transport_fields: &[&str]) -> JsonObject {
    let empty = JsonObject::new();
    let (source, details) = api_error::unwrap_envelope(value.as_object().unwrap_or(&empty), transport_fields);
    api_error::from_standard(&source, &details)
}

fn output_index(value: Option<&Json>) -> Result<u64, TranslateError> {
    value.and_then(Json::as_index).ok_or_else(|| {
        error(format!(
            "Responses output_index must be a nonnegative safe integer: {}",
            interpolate(value)
        ))
    })
}

impl Reader {
    fn metadata(&mut self, ir: &mut Ir, response: &Json) -> Result<(), TranslateError> {
        let id = response.get("id").and_then(Json::as_str);
        let id = id.ok_or_else(|| error("Responses response envelope requires an id"))?;
        let model = inline(response.get("model"));
        let model = model.ok_or_else(|| error("Responses response envelope requires a model"))?;
        match &self.model {
            Some(known) if known != model => {
                return Err(error(format!(
                    "Responses response model changed from {known} to {model}"
                )));
            }
            Some(_) => {}
            None => {
                self.model = Some(model.clone());
                ir.model(model);
            }
        }
        if let Some(tier) = inline(response.get("service_tier")) {
            ir.service_tier(tier);
        }
        if let Some(usage) = present(response.get("usage")) {
            ir.usage(&usage_counts(usage)?);
        }
        if !self.started {
            ir.choice(0)?;
            let created = response
                .get("created_at")
                .and_then(Json::as_safe_integer)
                .map(Json::from);
            ir.start(Some(id), created.as_ref());
            self.started = true;
        }
        Ok(())
    }

    fn open(&mut self, ir: &mut Ir, index: u64, item: &Json) -> Result<&mut OutputItem, TranslateError> {
        if self.items.contains_key(&index) {
            return Err(error(format!("Duplicate Responses output_item.added at index {index}")));
        }
        let opened = OutputItem::open(ir, item)?;
        self.has_calls |= is_call(item);
        Ok(self.items.entry(index).or_insert(opened))
    }

    fn open_item(&mut self, event: &Json) -> Result<&mut OutputItem, TranslateError> {
        let index = output_index(event.get("output_index"))?;
        match self.items.get_mut(&index) {
            None => Err(error(format!(
                "Responses event arrived before its output item at index {index}"
            ))),
            Some(item) if item.closed => Err(error(format!(
                "Responses event arrived after output item {index} closed"
            ))),
            Some(item) => Ok(item),
        }
    }

    fn audio(&mut self, ir: &mut Ir, event: &Json, is_transcript: bool) {
        let part = *self.audio.part.get_or_insert_with(|| {
            let message = ir.message(0);
            let content = PartContent::Audio {
                data: None,
                transcript: None,
                media_type: None,
            };
            ir.part(message, content)
        });
        let at = if is_transcript {
            TextPath::AudioTranscript(part)
        } else {
            TextPath::AudioData(part)
        };
        ir.ensure_text(at);
        self.audio.stated[usize::from(is_transcript)] = true;
        if let Some(delta) = inline(event.get("delta")) {
            ir.append(at, delta, &[]);
        }
    }

    /// The items of a finished response. One that lists none stands for those
    /// that were streamed.
    fn terminal_output(&self, response: &Json) -> Result<Vec<Json>, TranslateError> {
        let output = present(response.get("output"));
        let stated = output.map_or(Some(&[][..]), Json::as_array);
        let stated = stated.ok_or_else(|| error("Responses terminal envelope output must be an array"))?;
        if !stated.is_empty() {
            return Ok(stated.to_vec());
        }
        let mut items: Vec<_> = self.items.iter().collect();
        items.sort_by_key(|(index, _)| **index);
        let closed = |(index, item): (&u64, &OutputItem)| {
            let snapshot = self.accumulator.output_item(*index).filter(|_| item.closed);
            snapshot
                .cloned()
                .ok_or_else(|| error(format!("Responses terminal envelope omitted output indexes: {index}")))
        };
        items.into_iter().map(closed).collect()
    }

    fn finish(&mut self, ir: &mut Ir, event: &Json, response: &Json) -> Result<(), TranslateError> {
        let output = self.terminal_output(response)?;
        for (index, item) in output.iter().enumerate() {
            let index = index as u64;
            if !self.items.contains_key(&index) {
                self.open(ir, index, item)?;
            }
            let state = &mut self.items[&index];
            if state.closed {
                state.assert_same(item)?;
                let closed = self.accumulator.output_item(index);
                if !closed.is_some_and(|closed| is_same_item(closed, item)) {
                    return Err(error(format!(
                        "Responses terminal snapshot conflicts with closed output item {index}"
                    )));
                }
            } else {
                state.reconcile(ir, item)?;
                state.close(ir, item);
            }
        }
        let omitted = self.items.keys().filter(|index| **index >= output.len() as u64);
        let omitted: Vec<String> = omitted.map(u64::to_string).collect();
        if !omitted.is_empty() {
            return Err(error(format!(
                "Responses terminal envelope omitted output indexes: {}",
                omitted.join(", ")
            )));
        }
        if let Some(part) = self.audio.part {
            let Audio { stated, done, .. } = self.audio;
            if stated.iter().zip(done).any(|(stated, done)| *stated && !done) {
                return Err(error("Responses audio stream ended without its done event"));
            }
            ir.end_item(part.item(), None);
        }

        let failure = response.get("error").unwrap_or(&Json::Null);
        let policy = policy(failure);
        if let Some(category) = policy {
            ir.refusal_details(
                0,
                RefusalDetails {
                    category: category.into(),
                    explanation: failure.get("message").cloned().unwrap_or(Json::Null),
                },
            );
        }
        self.assistant_turn(ir, &output);

        let is_incomplete = kind(event) == "response.incomplete";
        let details = response.get("incomplete_details").unwrap_or(&Json::Null);
        let is_filtered = details.get("reason").and_then(Json::as_str) == Some("content_filter");
        let reason = match (policy, is_incomplete) {
            (Some(_), _) => FinishReason::ContentFilter,
            (None, true) if is_filtered => FinishReason::ContentFilter,
            (None, true) => FinishReason::Length,
            (None, false) if self.has_calls => FinishReason::ToolCalls,
            (None, false) => FinishReason::Stop,
        };
        ir.end_choice(0, reason);
        ir.finish(if is_incomplete {
            ItemStatus::Incomplete
        } else {
            ItemStatus::Completed
        });
        Ok(())
    }

    /// `toOpenAIResponsesInputAssistantTurn`: the output as a later request
    /// states it, and where its texts are in that.
    fn assistant_turn(&mut self, ir: &mut Ir, output: &[Json]) {
        let mut items = std::mem::take(&mut self.items);
        let mut turn = Vec::new();
        let mut fields = Fields::new();
        for (index, item) in output.iter().enumerate() {
            let Some(item) = to_input_item(item) else { continue };
            if let Some(state) = items.swap_remove(&(index as u64)) {
                state.into_fields(turn.len(), &mut fields);
            }
            turn.push(item);
        }
        ir.round_trip.assistant_turn(0, turn.into(), fields);
    }
}

/// The policy an upstream declines a request under, which is not a failure.
fn policy(failure: &Json) -> Option<&'static str> {
    match failure.get("code").and_then(Json::as_str) {
        Some("cyber_policy") => Some("cyber"),
        Some("bio_policy") => Some("bio"),
        _ => None,
    }
}

impl EventReader for Reader {
    fn frame(&mut self, ir: &mut Ir, frame: &Frame) -> Result<(), TranslateError> {
        let Frame::Event(event) = frame else {
            return Err(error("Responses done arrived without a terminal response"));
        };
        self.accumulator.accept(event);
        if kind(event) == "error" {
            ir.error(&stated_error(event, &["type", "sequence_number"]));
            return Ok(());
        }
        let response = event.get("response");
        if kind(event) == "response.failed" {
            let failure = response.and_then(|response| present(response.get("error")));
            if failure.and_then(policy).is_none() {
                let unknown = json_object! { "message": "Response failed due to unknown error." };
                let failure = failure.cloned().unwrap_or_else(|| unknown.into());
                ir.error(&stated_error(&failure, &[]));
                return Ok(());
            }
        }
        if let Some(response) = response {
            self.metadata(ir, response)?;
            if is_terminal_event(event) {
                self.finish(ir, event, response)?;
            }
            return Ok(());
        }
        if !self.started {
            return Err(error("Responses event arrived before the initial response envelope"));
        }
        match kind(event) {
            kind @ ("response.output_item.added" | "response.output_item.done") => {
                let item = event.get("item").unwrap_or(&Json::Null);
                if kind == "response.output_item.added" {
                    let index = output_index(event.get("output_index"))?;
                    self.open(ir, index, item)?.reconcile(ir, item)?;
                } else {
                    let state = self.open_item(event)?;
                    state.reconcile(ir, item)?;
                    state.close(ir, item);
                }
            }
            "response.audio.delta" => self.audio(ir, event, false),
            "response.audio.transcript.delta" => self.audio(ir, event, true),
            "response.audio.done" => self.audio.done[0] = true,
            "response.audio.transcript.done" => self.audio.done[1] = true,
            _ if event.get("output_index").is_some() => self.open_item(event)?.event(ir, event)?,
            _ => {}
        }
        Ok(())
    }

    fn end(&mut self, _ir: &mut Ir) -> Result<(), TranslateError> {
        Err(error("Responses stream ended without a terminal response"))
    }
}
