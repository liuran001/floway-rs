//! Port of `anthropic-messages/reassemble.ts` and `to-result.ts`.

use std::collections::BTreeMap;

use floway_json::{Json, JsonObject, ObjectExt as _, ParseError, json, json_object, parse_partial};

use super::usage::{DELTA_KEYS, split_cache_creation_tokens};
use super::{MISSING_TERMINAL_MESSAGE, is_error, is_last, type_of};
use crate::common::{Extras, Frame, TokenCountError, interpolate};

const MESSAGE_KEYS: &[&str] = &[
    "id",
    "type",
    "role",
    "content",
    "model",
    "stop_reason",
    "stop_details",
    "stop_sequence",
    "usage",
];

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum MessagesStreamError {
    #[error("{message}")]
    Upstream { message: String, event: Json },
    #[error("Messages message_delta arrived before message_start")]
    DeltaBeforeStart,
    #[error("Messages stream ended without message_start")]
    MissingStart,
    #[error("{MISSING_TERMINAL_MESSAGE}")]
    MissingTerminal,
    #[error(transparent)]
    Usage(#[from] TokenCountError),
    /// The deltas of a tool's input do not add up to JSON.
    #[error(transparent)]
    ToolInput(#[from] ParseError),
}

/// A content block, beside the text that is still streaming into it.
#[derive(Debug)]
enum Block {
    Text {
        fields: JsonObject,
        text: String,
        citations: Vec<Json>,
    },
    ToolUse {
        fields: JsonObject,
        input: String,
        /// How much of `input` is in `fields`, parsed.
        parsed: usize,
    },
    Thinking {
        fields: JsonObject,
        thinking: String,
    },
    Other(JsonObject),
}

impl Block {
    fn new(block: &Json) -> Self {
        let mut fields = block.as_object().cloned().unwrap_or_default();
        let text = |key: &str| block.get(key).and_then(Json::as_str).unwrap_or_default().to_owned();
        match type_of(block) {
            Some("text") => {
                let citations = block.get("citations").and_then(Json::as_array).unwrap_or_default();
                Self::Text {
                    text: text("text"),
                    citations: citations.to_vec(),
                    // The text and its citations come first, what is unknown
                    // after them.
                    fields: {
                        fields.retain(|key, value| {
                            !matches!(key.as_str(), "type" | "text" | "citations") && !value.is_null()
                        });
                        fields
                    },
                }
            }
            Some("tool_use" | "server_tool_use") => Self::ToolUse {
                fields,
                input: String::new(),
                parsed: 0,
            },
            Some("thinking") => Self::Thinking {
                thinking: text("thinking"),
                fields,
            },
            _ => Self::Other(fields),
        }
    }

    /// Adds a delta; one that does not fit the block is left out.
    fn accept(&mut self, delta: &Json) {
        let text = |key: &str| delta.get(key).and_then(Json::as_str).unwrap_or_default();
        match (self, type_of(delta)) {
            (Self::Text { text: joined, .. }, Some("text_delta")) => joined.push_str(text("text")),
            (Self::Text { citations, .. }, Some("citations_delta")) => citations.extend(delta.get("citation").cloned()),
            (Self::ToolUse { input, .. }, Some("input_json_delta")) => input.push_str(text("partial_json")),
            (Self::Thinking { thinking, .. }, Some("thinking_delta")) => thinking.push_str(text("thinking")),
            (Self::Thinking { fields, .. }, Some("signature_delta")) => {
                if let Some(signature) = delta.get("signature") {
                    fields.set("signature", signature);
                }
            }
            (Self::Other(fields), Some("compaction_delta"))
                if fields.get("type").and_then(Json::as_str) == Some("compaction") =>
            {
                for key in ["content", "encrypted_content"] {
                    if let Some(value) = delta.get(key) {
                        fields.set(key, value);
                    }
                }
            }
            _ => {}
        }
    }

    /// Parses the input so far. The official SDK does so whatever the message
    /// stopped for.
    /// <https://github.com/anthropics/anthropic-sdk-typescript/blob/2979ed5cef4b2f059b95af23e08728c01e588f86/src/internal/message-stream-utils.ts#L6-L28>
    fn parse_input(&mut self) -> Result<(), ParseError> {
        if let Self::ToolUse { fields, input, parsed } = self
            && *parsed != input.len()
        {
            fields.set("input", parse_partial(input)?);
            *parsed = input.len();
        }
        Ok(())
    }

    fn to_json(&self) -> Json {
        match self {
            Self::Text {
                fields,
                text,
                citations,
            } => json!({
                "type": "text",
                "text": text.as_str(),
                "citations": if citations.is_empty() { Json::Null } else { citations.clone().into() },
                ..fields,
            }),
            Self::Thinking { fields, thinking } => {
                let mut fields = fields.clone();
                fields.set("thinking", thinking.as_str());
                fields.into()
            }
            Self::ToolUse { fields, .. } | Self::Other(fields) => fields.clone().into(),
        }
    }
}

/// `createAnthropicMessagesEventAccumulator`. Every member an upstream emits
/// reaches the result, whether it is known here or not.
#[derive(Debug)]
pub struct MessagesAccumulator {
    id: Option<Json>,
    model: Option<Json>,
    usage: Option<JsonObject>,
    stop_reason: Json,
    stop_details: Option<Json>,
    stop_sequence: Json,
    blocks: BTreeMap<u64, Block>,
    extras: Extras,
}

impl Default for MessagesAccumulator {
    fn default() -> Self {
        Self {
            id: Some("".into()),
            model: Some("".into()),
            usage: None,
            stop_reason: Json::Null,
            stop_details: Some(Json::Null),
            stop_sequence: Json::Null,
            blocks: BTreeMap::new(),
            extras: Extras::default(),
        }
    }
}

impl MessagesAccumulator {
    pub fn accept(&mut self, event: &Json) -> Result<(), MessagesStreamError> {
        let block = event.get("index").and_then(Json::as_index);
        match type_of(event) {
            Some("message_start") => {
                let message = event.get("message").unwrap_or(&Json::Null);
                self.id = message.get("id").cloned();
                self.model = message.get("model").cloned();
                self.stop_details = message.get("stop_details").cloned();
                self.usage = Some(
                    message
                        .get("usage")
                        .and_then(Json::as_object)
                        .cloned()
                        .unwrap_or_default(),
                );
                self.extras.capture(message, MESSAGE_KEYS);
            }
            Some("content_block_start") => {
                if let (Some(index), Some(block)) = (block, event.get("content_block")) {
                    self.blocks.insert(index, Block::new(block));
                }
            }
            Some("content_block_delta") => {
                if let (Some(block), Some(delta)) = (self.block(block), event.get("delta")) {
                    block.accept(delta);
                }
            }
            Some("content_block_stop") => {
                if let Some(block) = self.block(block) {
                    block.parse_input()?;
                }
            }
            Some("message_delta") => self.accept_message_delta(event)?,
            Some("message_stop") => {
                for block in self.blocks.values_mut() {
                    block.parse_input()?;
                }
            }
            Some("error") => {
                let message = if is_error(event) {
                    let member = |key: &str| interpolate(event.get("error").and_then(|error| error.get(key)));
                    format!("{}: {}", member("type"), member("message"))
                } else {
                    format!("Upstream SSE error: {}", interpolate(Some(event)))
                };
                return Err(MessagesStreamError::Upstream {
                    message,
                    event: event.clone(),
                });
            }
            _ => {}
        }
        Ok(())
    }

    fn block(&mut self, index: Option<u64>) -> Option<&mut Block> {
        self.blocks.get_mut(&index?)
    }

    fn accept_message_delta(&mut self, event: &Json) -> Result<(), MessagesStreamError> {
        let member = |key: &str| event.get("delta").and_then(|delta| delta.get(key));
        if let Some(reason) = member("stop_reason").filter(|reason| !reason.is_null()) {
            self.stop_reason = reason.clone();
        }
        if let Some(details) = member("stop_details") {
            self.stop_details = Some(details.clone());
        }
        if let Some(sequence) = member("stop_sequence") {
            self.stop_sequence = sequence.clone();
        }

        let usage = self.usage.as_mut().ok_or(MessagesStreamError::DeltaBeforeStart)?;
        let Some(delta) = event.get("usage").and_then(Json::as_object) else {
            return Ok(());
        };
        let present = |key: &str| delta.get(key).filter(|value| !value.is_null());
        for key in DELTA_KEYS {
            if let Some(value) = present(key) {
                usage.set(key, value);
            }
        }
        match delta.get("cache_creation") {
            None => {}
            Some(Json::Null) => usage.set("cache_creation", Json::Null),
            Some(cache_creation) => {
                let count = |key: &str| cache_creation.get(key).and_then(Json::as_f64);
                let tokens = split_cache_creation_tokens(
                    usage.get("cache_creation_input_tokens").and_then(Json::as_f64),
                    count("ephemeral_5m_input_tokens"),
                    count("ephemeral_1h_input_tokens"),
                )?;
                usage.set(
                    "cache_creation",
                    json!({
                        "ephemeral_5m_input_tokens": tokens.five_minutes,
                        "ephemeral_1h_input_tokens": tokens.one_hour,
                    }),
                );
            }
        }
        for key in ["service_tier", "speed", "inference_geo"] {
            if let Some(value) = present(key) {
                usage.set(key, value);
            }
        }
        Ok(())
    }

    pub fn content_block(&self, index: u64) -> Option<Json> {
        self.blocks.get(&index).map(Block::to_json)
    }

    pub fn result(&self) -> Result<Json, MessagesStreamError> {
        let usage = self.usage.as_ref().ok_or(MessagesStreamError::MissingStart)?;
        let mut result = json_object! {
            "id"?: self.id.as_ref(),
            "type": "message",
            "role": "assistant",
            "content": self.blocks.values().map(Block::to_json).collect::<Vec<_>>(),
            "model"?: self.model.as_ref(),
            "stop_reason": &self.stop_reason,
            "stop_details"?: self.stop_details.as_ref(),
            "container": Json::Null,
            "diagnostics": Json::Null,
            "stop_sequence": &self.stop_sequence,
            "usage": usage.clone(),
        };
        self.extras.write_to(&mut result);
        Ok(result.into())
    }
}

pub fn collect_to_result<'f>(frames: impl IntoIterator<Item = &'f Frame>) -> Result<Json, MessagesStreamError> {
    let mut accumulator = MessagesAccumulator::default();
    for frame in frames {
        let Frame::Event(event) = frame else { continue };
        accumulator.accept(event)?;
        if is_last(event) {
            return accumulator.result();
        }
    }
    Err(MessagesStreamError::MissingTerminal)
}
