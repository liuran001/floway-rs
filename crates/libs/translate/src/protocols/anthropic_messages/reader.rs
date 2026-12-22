//! Port of `as-target/events.ts`.

use std::collections::BTreeMap;
use std::sync::Arc;

use floway_json::{Json, json};
use floway_protocols::anthropic_messages::{MessagesAccumulator, split_cache_creation_tokens};
use floway_protocols::common::Frame;

use super::turn::kind;
use crate::compose::ToolNames;
use crate::error::TranslateError;
use crate::ir::output::{
    CallId, Citation, CitationKind, FinishReason, Ir, ItemContent, ItemPath, ItemStatus, OutputCall, PartContent,
    PartPath, ReasoningField, RefusalDetails, TextPath, UsageField,
};
use crate::protocols::EventReader;
use crate::round_trip::{FieldKind, Fields, ReadField, at};
use crate::shared::custom_tool::unwrap_input;
use crate::shared::schema_envelope::unwrap_arguments;
use crate::shared::{api_error, inline, present, require_object, token_count};

/// Blocks a client is told nothing of.
const UNTRANSLATED_BLOCKS: [&str; 9] = [
    "redacted_thinking",
    "server_tool_use",
    "web_search_tool_result",
    "web_fetch_tool_result",
    "code_execution_tool_result",
    "bash_code_execution_tool_result",
    "text_editor_code_execution_tool_result",
    "tool_search_tool_result",
    "container_upload",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tool {
    Function,
    /// Its arguments are in an envelope.
    Enveloped,
    Custom,
}

enum BlockItem {
    Untranslated,
    Text {
        part: PartPath,
        has_annotations: bool,
    },
    Thinking(ItemPath),
    ToolUse {
        item: ItemPath,
        tool: Tool,
        wrapped: String,
    },
}

struct Block {
    item: BlockItem,
    open: bool,
    /// The text of the block, and where in it that is.
    field: Option<(&'static [&'static str], ReadField)>,
}

/// Counts that do not include each other, and may come in different events.
#[derive(Default)]
struct InputCounts {
    input: Option<u64>,
    cache_read: u64,
    cache_write: u64,
}

pub(super) struct Reader {
    names: ToolNames,
    blocks: BTreeMap<u64, Block>,
    /// The turn as the upstream states it.
    turn: MessagesAccumulator,
    started: bool,
    reason: FinishReason,
    counts: InputCounts,
}

impl Block {
    /// Appends text of the block's own field to the response.
    fn append(&mut self, ir: &mut Ir, at: TextPath, keys: &'static [&'static str], kind: FieldKind, text: &Arc<str>) {
        if text.is_empty() {
            return;
        }
        let (_, field) = self.field.get_or_insert_with(|| (keys, ReadField::new(kind)));
        let fragment = ir.round_trip.references.read(field, text);
        ir.append(at, text, &[fragment]);
    }
}

fn error(message: impl Into<String>) -> TranslateError {
    TranslateError::stream(message)
}

/// `messagesCitationToIR`.
fn citation(citation: &Json) -> Option<Citation> {
    let (kind, source, label) = match kind(citation) {
        "web_search_result_location" => (CitationKind::Url, citation.get("url"), "title"),
        "search_result_location" => (CitationKind::SearchResult, citation.get("source"), "title"),
        _ => (
            CitationKind::Document,
            present(citation.get("file_id")),
            "document_title",
        ),
    };
    let cited = citation
        .get("cited_text")
        .filter(|text| text.as_str().is_some_and(|text| !text.is_empty()));
    if source.is_none() && cited.is_none() {
        return None;
    }
    let page = |key| citation.get(key).cloned().unwrap_or(Json::Null);
    Some(Citation {
        kind,
        source: source.cloned(),
        label: present(citation.get(label)).cloned(),
        source_text: cited.cloned(),
        page_range: (self::kind(citation) == "page_location")
            .then(|| (page("start_page_number"), page("end_page_number"))),
        text_range: None,
    })
}

impl Reader {
    pub(super) fn new(names: ToolNames) -> Self {
        Self {
            names,
            blocks: BTreeMap::new(),
            turn: MessagesAccumulator::default(),
            started: false,
            reason: FinishReason::Stop,
            counts: InputCounts::default(),
        }
    }

    /// `usageToIR` and the service tier, which usage states too.
    fn usage(&mut self, ir: &mut Ir, usage: Option<&Json>) -> Result<(), TranslateError> {
        let field = |key| present(usage.and_then(|usage| usage.get(key)));
        let count = |key| field(key).map(|value| token_count(key, value)).transpose();
        let mut entries = Vec::new();
        let input = count("input_tokens")?;
        let cache_read = count("cache_read_input_tokens")?;
        let creation = field("cache_creation");
        let total_creation = field("cache_creation_input_tokens");
        let has_cache_write = creation.is_some() || total_creation.is_some();
        if has_cache_write {
            let part = |key| creation.and_then(|creation| creation.get(key)).and_then(Json::as_f64);
            let tokens = split_cache_creation_tokens(
                total_creation.and_then(Json::as_f64),
                part("ephemeral_5m_input_tokens"),
                part("ephemeral_1h_input_tokens"),
            )?;
            self.counts.cache_write = tokens.five_minutes + tokens.one_hour;
        }
        self.counts.input = input.or(self.counts.input);
        self.counts.cache_read = cache_read.unwrap_or(self.counts.cache_read);
        if let Some(input) = self.counts.input
            && (usage.is_some_and(|usage| present(usage.get("input_tokens")).is_some())
                || cache_read.is_some()
                || has_cache_write)
        {
            let total = Json::from(input + self.counts.cache_read + self.counts.cache_write);
            entries.push((UsageField::Input, token_count("input_tokens_inclusive", &total)?));
        }
        let output = field("output_tokens").map(|value| token_count("output_tokens_inclusive", value));
        entries.extend(output.transpose()?.map(|count| (UsageField::Output, count)));
        entries.extend(cache_read.map(|count| (UsageField::CachedInput, count)));
        if has_cache_write {
            entries.push((UsageField::CacheCreationInput, self.counts.cache_write));
        }
        let thinking = present(field("output_tokens_details").and_then(|details| details.get("thinking_tokens")));
        let thinking = thinking.map(|value| token_count("reasoning_tokens", value));
        entries.extend(thinking.transpose()?.map(|count| (UsageField::Reasoning, count)));
        ir.usage(&entries);

        let is_fast = field("speed").and_then(Json::as_str) == Some("fast");
        if is_fast {
            ir.service_tier(&"fast".into());
        } else if let Some(tier) = inline(field("service_tier")) {
            ir.service_tier(tier);
        }
        Ok(())
    }

    fn open(&mut self, ir: &mut Ir, index: u64, native: &Json) -> Result<(), TranslateError> {
        if self.blocks.get(&index).is_some_and(|block| block.open) {
            return Err(error(format!(
                "Duplicate Messages content_block_start at index {index}"
            )));
        }
        let mut block = Block {
            item: BlockItem::Untranslated,
            open: true,
            field: None,
        };
        match kind(native) {
            "fallback" => {
                if let Some(model) = inline(native.get("to").and_then(|to| to.get("model"))) {
                    ir.model(model);
                }
            }
            "text" => {
                let annotations = native.get("citations").map(|citations| {
                    let citations = citations.as_array()?;
                    Some(citations.iter().filter_map(citation).collect::<Vec<_>>())
                });
                let has_annotations = matches!(annotations, Some(Some(_)));
                let item = ir.message(0);
                let content = PartContent::Text {
                    text: String::new(),
                    annotations,
                };
                let part = ir.part(item, content);
                block.item = BlockItem::Text { part, has_annotations };
                if let Some(text) = inline(native.get("text")) {
                    block.append(ir, TextPath::Part(part), &["text"], FieldKind::Text, text);
                }
            }
            "thinking" => {
                let content = ItemContent::Reasoning {
                    summary: Some(vec![String::new()]),
                    content: None,
                };
                let item = ir.item(0, content);
                block.item = BlockItem::Thinking(item);
                if let Some(text) = inline(native.get("thinking")) {
                    let at = TextPath::Reasoning(item, ReasoningField::Summary, 0);
                    block.append(ir, at, &["thinking"], FieldKind::Text, text);
                }
            }
            "tool_use" => {
                let name = native.get("name").and_then(Json::as_str).unwrap_or_default();
                let tool = if self.names.custom.contains(name) {
                    Tool::Custom
                } else if self.names.enveloped.contains(name) {
                    Tool::Enveloped
                } else {
                    Tool::Function
                };
                let (namespace, name) = self.names.identity(name);
                let id = native.get("id").and_then(Json::as_str);
                let call = OutputCall {
                    custom: tool == Tool::Custom,
                    id: id.map_or(CallId::Unknown, |id| CallId::Known(id.to_owned())),
                    name,
                    namespace,
                    input: String::new(),
                };
                block.item = BlockItem::ToolUse {
                    item: ir.item(0, ItemContent::Call(call)),
                    tool,
                    wrapped: String::new(),
                };
            }
            other if UNTRANSLATED_BLOCKS.contains(&other) => {}
            other => return Err(error(format!("Cannot translate Messages content block {other}"))),
        }
        self.blocks.insert(index, block);
        Ok(())
    }

    fn delta(&mut self, ir: &mut Ir, index: Option<u64>, delta: &Json) -> Result<(), TranslateError> {
        let block = index
            .and_then(|index| self.blocks.get_mut(&index))
            .filter(|block| block.open);
        let block = block.ok_or_else(|| error("Messages delta arrived before content_block_start"))?;
        if matches!(block.item, BlockItem::Untranslated) {
            return Ok(());
        }
        let misplaced = || error("output IR append requires a string target");
        let text = |key| inline(delta.get(key)).filter(|text| !text.is_empty());
        match kind(delta) {
            "text_delta" => {
                let Some(text) = text("text") else { return Ok(()) };
                let BlockItem::Text { part, .. } = block.item else {
                    return Err(misplaced());
                };
                block.append(ir, TextPath::Part(part), &["text"], FieldKind::Text, text);
            }
            "thinking_delta" => {
                let Some(text) = text("thinking") else { return Ok(()) };
                let BlockItem::Thinking(item) = block.item else {
                    return Err(misplaced());
                };
                let at = TextPath::Reasoning(item, ReasoningField::Summary, 0);
                block.append(ir, at, &["thinking"], FieldKind::Text, text);
            }
            "signature_delta" => {}
            "input_json_delta" => {
                let Some(text) = text("partial_json") else {
                    return Ok(());
                };
                match &mut block.item {
                    BlockItem::ToolUse {
                        tool: Tool::Custom | Tool::Enveloped,
                        wrapped,
                        ..
                    } => wrapped.push_str(text),
                    BlockItem::ToolUse { item, .. } => {
                        let at = TextPath::CallInput(*item);
                        block.append(ir, at, &["input"], FieldKind::Json, text);
                    }
                    _ => return Err(misplaced()),
                }
            }
            "citations_delta" => {
                let BlockItem::Text { part, has_annotations } = &mut block.item else {
                    return Err(error("Messages citation requires a text block"));
                };
                if let Some(citation) = delta.get("citation").and_then(citation) {
                    if std::mem::replace(has_annotations, true) {
                        ir.annotation(*part, citation);
                    } else {
                        ir.annotations(*part, vec![citation]);
                    }
                }
            }
            other => return Err(error(format!("Cannot translate Messages delta {other}"))),
        }
        Ok(())
    }

    fn close(&mut self, ir: &mut Ir, index: Option<u64>) -> Result<(), TranslateError> {
        let open = index.and_then(|index| Some((index, self.blocks.get_mut(&index)?)));
        let (index, block) = open
            .filter(|(_, block)| block.open)
            .ok_or_else(|| error("Messages content_block_stop arrived before content_block_start"))?;
        block.open = false;
        let native_input = || -> Result<Json, TranslateError> {
            let native = self.turn.content_block(index).unwrap_or(Json::Null);
            Ok(require_object(native.get("input").unwrap_or(&Json::Null))?.clone())
        };
        let (item, tool, wrapped) = match &mut block.item {
            BlockItem::Untranslated => return Ok(()),
            BlockItem::Text { part, .. } => {
                ir.end_item(part.item(), None);
                return Ok(());
            }
            BlockItem::Thinking(item) => {
                ir.end_item(*item, None);
                return Ok(());
            }
            BlockItem::ToolUse { item, tool, wrapped } => (*item, *tool, std::mem::take(wrapped)),
        };
        let at = TextPath::CallInput(item);
        match tool {
            Tool::Custom => {
                let native = native_input()?;
                let wrapped = match wrapped.is_empty() {
                    false => wrapped,
                    true if native.as_object().is_some_and(|input| input.is_empty()) => wrapped,
                    true => native.stringify()?,
                };
                let input: Arc<str> = unwrap_input(&wrapped).into();
                if native.get("input").and_then(Json::as_str) == Some(&input) {
                    block.append(ir, at, &["input", "input"], FieldKind::Text, &input);
                } else {
                    ir.append(at, &input, &[]);
                }
            }
            Tool::Enveloped => {
                let wrapped = if wrapped.is_empty() {
                    native_input()?.stringify()?
                } else {
                    wrapped
                };
                let (arguments, is_object) = unwrap_arguments(&wrapped)?;
                let arguments: Arc<str> = arguments.into();
                if is_object {
                    block.append(ir, at, &["input", "arguments"], FieldKind::Json, &arguments);
                } else {
                    ir.append(at, &arguments, &[]);
                }
            }
            Tool::Function if block.field.is_none() => {
                ir.append(at, &native_input()?.stringify()?.into(), &[]);
            }
            Tool::Function => {}
        }
        ir.end_item(item, None);
        Ok(())
    }

    fn message_delta(&mut self, ir: &mut Ir, event: &Json) -> Result<(), TranslateError> {
        self.usage(ir, event.get("usage"))?;
        let delta = event.get("delta").unwrap_or(&Json::Null);
        let Some(reason) = delta.get("stop_reason").and_then(Json::as_str) else {
            return Ok(());
        };
        self.reason = match reason {
            "compaction" => return Err(error("Cannot translate Messages compaction stop")),
            "refusal" => {
                let detail = |key| delta.get("stop_details").and_then(|details| details.get(key)).cloned();
                let details = RefusalDetails {
                    category: detail("category").unwrap_or(Json::Null),
                    explanation: detail("explanation").unwrap_or(Json::Null),
                };
                ir.refusal_details(0, details);
                FinishReason::ContentFilter
            }
            "max_tokens" | "model_context_window_exceeded" => FinishReason::Length,
            "tool_use" => FinishReason::ToolCalls,
            _ => FinishReason::Stop,
        };
        Ok(())
    }

    fn stop(&mut self, ir: &mut Ir) -> Result<(), TranslateError> {
        if self.blocks.values().any(|block| block.open) {
            return Err(error("Messages message_stop arrived with open content blocks"));
        }
        let result = self.turn.result().map_err(|failure| error(failure.to_string()))?;
        let content = result.get("content").and_then(Json::as_array).unwrap_or_default();
        for block in content.iter().filter(|block| kind(block) == "tool_use") {
            require_object(block.get("input").unwrap_or(&Json::Null))?;
        }
        let turn = json!({ "role": "assistant", "content": content.to_vec() });
        let blocks = std::mem::take(&mut self.blocks);
        let fields = blocks.into_values().enumerate().filter_map(|(index, block)| {
            let (keys, field) = block.field?;
            let mut path = at!["content", index];
            path.extend(keys.iter().map(|key| crate::round_trip::Key::from(*key)));
            Some((path, field))
        });
        let fields: Fields<ReadField> = fields.collect();
        ir.round_trip.assistant_turn(0, turn, fields);
        ir.end_choice(0, self.reason);
        ir.finish(if self.reason == FinishReason::Length {
            ItemStatus::Incomplete
        } else {
            ItemStatus::Completed
        });
        Ok(())
    }

    fn require_start(&self, event: &str) -> Result<(), TranslateError> {
        if self.started {
            Ok(())
        } else {
            Err(error(format!("Messages {event} arrived before message_start")))
        }
    }
}

impl EventReader for Reader {
    fn frame(&mut self, ir: &mut Ir, frame: &Frame) -> Result<(), TranslateError> {
        let Frame::Event(event) = frame else {
            return Err(error("Messages done arrived without message_stop"));
        };
        let name = kind(event);
        if name != "error" {
            self.turn.accept(event).map_err(|failure| error(failure.to_string()))?;
        }
        let index = event.get("index").and_then(Json::as_index);
        match name {
            "message_start" => {
                if self.started {
                    return Err(error("Duplicate Messages message_start"));
                }
                let message = event.get("message").unwrap_or(&Json::Null);
                let id = inline(message.get("id"));
                let id = id.ok_or_else(|| error("Messages message_start requires an id"))?;
                let model = inline(message.get("model"));
                let model = model.ok_or_else(|| error("Messages message_start requires a model"))?;
                ir.choice(0)?;
                ir.model(model);
                self.usage(ir, message.get("usage"))?;
                ir.start(Some(id), None);
                self.started = true;
                Ok(())
            }
            "content_block_start" => {
                self.require_start(name)?;
                let index = index.ok_or_else(|| error("Messages content_block_start requires an index"))?;
                self.open(ir, index, event.get("content_block").unwrap_or(&Json::Null))
            }
            "content_block_delta" => self.delta(ir, index, event.get("delta").unwrap_or(&Json::Null)),
            "content_block_stop" => self.close(ir, index),
            "message_delta" => {
                self.require_start(name)?;
                self.message_delta(ir, event)
            }
            "message_stop" => {
                self.require_start(name)?;
                self.stop(ir)
            }
            "error" => {
                let (source, details) = event.as_object().map(super::unwrap_error).unwrap_or_default();
                ir.error(&api_error::from_standard(&source, &details));
                Ok(())
            }
            "ping" => {
                ir.ping();
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn end(&mut self, _ir: &mut Ir) -> Result<(), TranslateError> {
        Err(error("Messages stream ended without message_stop"))
    }
}
