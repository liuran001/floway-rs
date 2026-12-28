//! Port of `openai-chat-completions/reassemble.ts`: a stream folded into the
//! result a non-streaming request returns.
//!
//! Every field an upstream emits reaches the result. Known streaming fields
//! have their protocol semantics; the others go through [`Extras`].

use std::collections::BTreeMap;

use floway_json::{Json, JsonNumber, JsonObject, ObjectExt as _, json, json_object};

use super::{openai_error_payload_message, terminal_finish_reason};
use crate::common::{Extras, Frame, Index, index_of};

const KNOWN_DELTA_KEYS: &[&str] = &[
    "audio",
    "function_call",
    "content",
    "role",
    "reasoning_text",
    "reasoning_opaque",
    "reasoning_items",
    "reasoning_details",
    "refusal",
    "tool_calls",
];
const KNOWN_TOOL_CALL_KEYS: &[&str] = &["index", "id", "type", "function", "custom"];
const KNOWN_CHOICE_KEYS: &[&str] = &["index", "delta", "finish_reason", "logprobs"];
const KNOWN_CHUNK_KEYS: &[&str] = &[
    "id",
    "object",
    "created",
    "model",
    "choices",
    "usage",
    "system_fingerprint",
    "service_tier",
];

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ChatCompletionsStreamError {
    #[error("Upstream OpenAI Chat Completions SSE error: {0}")]
    Upstream(String),
    #[error("Upstream Chat Completions audio ended without its complete metadata.")]
    IncompleteAudio,
}

#[derive(Debug, Default)]
pub struct ChatCompletionsAccumulator {
    id: Option<Json>,
    model: Option<Json>,
    created: Option<Json>,
    system_fingerprint: Option<Json>,
    service_tier: Option<Json>,
    usage: Option<Json>,
    choices: BTreeMap<Index, Choice>,
    extras: Extras,
}

#[derive(Debug, Default)]
struct Choice {
    content: String,
    reasoning_text: String,
    reasoning_opaque: Option<Json>,
    refusal: Option<String>,
    reasoning_items: Vec<Json>,
    reasoning_details: Option<ReasoningDetails>,
    audio: Option<Audio>,
    function_call: Option<FunctionCall>,
    logprobs: Option<Logprobs>,
    finish_reason: Option<Json>,
    tool_calls: BTreeMap<Index, ToolCall>,
    choice_extras: Extras,
    message_extras: Extras,
}

#[derive(Debug, Default)]
struct FunctionCall {
    name: String,
    arguments: String,
}

#[derive(Debug, Default)]
struct Logprobs {
    content: Option<Vec<Json>>,
    refusal: Option<Vec<Json>>,
}

#[derive(Debug, Default)]
struct Audio {
    /// In arrival order; holds the places of the texts.
    fields: JsonObject,
    data: String,
    transcript: String,
}

#[derive(Debug, Default)]
struct ToolCall {
    id: String,
    name: String,
    /// Arguments of a function, input of a custom tool.
    arguments: String,
    custom: bool,
    extras: JsonObject,
    thought_signature: Option<Json>,
}

fn text<'v>(value: &'v Json, key: &str) -> Option<&'v str> {
    value.get(key)?.as_str()
}

impl ToolCall {
    fn accept(&mut self, delta: &Json) {
        if let Some(id) = text(delta, "id") {
            id.clone_into(&mut self.id);
        }
        for (kind, input) in [("function", "arguments"), ("custom", "input")] {
            let Some(call) = delta.get(kind) else { continue };
            // A later fragment may repeat `name: ""`; an empty name never
            // renames an open call.
            if let Some(name) = text(call, "name").filter(|name| !name.is_empty()) {
                name.clone_into(&mut self.name);
            }
            self.arguments.push_str(text(call, input).unwrap_or_default());
        }
        if let Some(kind) = text(delta, "type") {
            self.custom = kind == "custom";
        }
        for (key, value) in delta.as_object().into_iter().flatten() {
            if KNOWN_TOOL_CALL_KEYS.contains(&key.as_str()) {
                continue;
            }
            match (key.as_str(), self.extras.get_mut(key), value) {
                // LiteLLM provider fields merge by key.
                // https://github.com/BerriAI/litellm/blob/cad87a900fbe8b99eba258e6ebb23f58225a8002/litellm/litellm_core_utils/streaming_chunk_builder_utils.py#L572-L598
                ("provider_specific_fields", Some(Json::Object(current)), Json::Object(incoming)) => {
                    std::sync::Arc::make_mut(current).spread(incoming);
                }
                _ => self.extras.set(key, value),
            }
        }
        // The first complete signature stays.
        // https://github.com/john-raymon/gemini-thought-signature-proxy/blob/5db2d9dc50f18bd4381f4032da9ec5df3de93611/src/extract.ts#L193-L215
        if self.thought_signature.is_none() {
            self.thought_signature = delta
                .get("extra_content")
                .and_then(|extra| extra.get("google")?.get("thought_signature"))
                .filter(|signature| signature.as_str().is_some_and(|signature| !signature.is_empty()))
                .cloned();
        }
    }

    fn result(&self) -> Json {
        let mut call = self.extras.clone();
        if let Some(signature) = &self.thought_signature
            && let Some(extra) = call.get_mut("extra_content").and_then(Json::as_object_mut)
        {
            let google = extra.get("google").and_then(Json::as_object).cloned();
            extra.set(
                "google",
                json!({ ..&google.unwrap_or_default(), "thought_signature": signature }),
            );
        }
        let (name, arguments) = (self.name.as_str(), self.arguments.as_str());
        call.set("id", self.id.as_str());
        if self.custom {
            call.set("type", "custom");
            call.set("custom", json!({ "name": name, "input": arguments }));
        } else {
            call.set("type", "function");
            call.set("function", json!({ "name": name, "arguments": arguments }));
        }
        call.into()
    }
}

/// OpenRouter streams text and summary fragments with repeated indices;
/// encrypted entries are complete opaque blocks and stay separate.
/// <https://github.com/OpenRouterTeam/ai-sdk-provider/blob/e96af18b188cd2df507a2ecdc8b0976856e1f3a0/src/chat/index.ts#L774-L819>
#[derive(Debug)]
enum ReasoningDetails {
    /// Something other than a list.
    Opaque(Json),
    List(Vec<ReasoningDetail>),
}

#[derive(Debug)]
struct ReasoningDetail {
    value: Json,
    /// The text of `value` once a later fragment has added to it.
    joined: Option<String>,
}

impl ReasoningDetail {
    fn text_field(&self) -> Option<&'static str> {
        match text(&self.value, "type")? {
            "reasoning.text" => Some("text"),
            "reasoning.summary" => Some("summary"),
            _ => None,
        }
    }

    /// Merges the next fragment in, or returns `false` when it starts an
    /// entry of its own.
    fn merge(&mut self, detail: &Json) -> bool {
        const IDENTITY: [&str; 3] = ["id", "index", "format"];
        let present = |value: &Json, key: &str| value.get(key).filter(|value| !value.is_null()).cloned();
        let Some(field) = self.text_field() else { return false };
        let Some(incoming) = detail.as_object() else {
            return false;
        };
        if self.value.get("type") != detail.get("type") {
            return false;
        }
        let differs = |key: &&str| match (present(&self.value, key), present(detail, key)) {
            (Some(previous), Some(next)) => previous != next,
            _ => false,
        };
        let is_other_type = |value: &Json| present(value, field).is_some_and(|text| text.as_str().is_none());
        if IDENTITY.iter().any(differs) || is_other_type(&self.value) || is_other_type(detail) {
            return false;
        }

        let previous = self.value.clone();
        let Some(merged) = self.value.as_object_mut() else {
            return false;
        };
        merged.spread(incoming);
        for key in IDENTITY {
            if let (Some(value), None) = (present(&previous, key), present(detail, key)) {
                merged.set(key, value);
            }
        }
        if field == "text"
            && let Some(signature) = text(&previous, "signature").filter(|signature| !signature.is_empty())
        {
            merged.set("signature", signature);
        }
        if let Some(earlier) = text(&previous, field) {
            let joined = self.joined.get_or_insert_with(|| earlier.to_owned());
            joined.push_str(text(detail, field).unwrap_or_default());
            // Holds the place of `joined`.
            merged.set(field, "");
        }
        true
    }

    fn result(&self) -> Json {
        let mut value = self.value.clone();
        if let (Some(field), Some(joined), Some(entries)) = (self.text_field(), &self.joined, value.as_object_mut()) {
            entries.set(field, joined.as_str());
        }
        value
    }
}

impl ReasoningDetails {
    fn accumulate(current: &mut Option<Self>, incoming: &Json) {
        let Some(incoming) = incoming.as_array() else {
            *current = Some(Self::Opaque(incoming.clone()));
            return;
        };
        if !matches!(current, Some(Self::List(_))) {
            *current = Some(Self::List(Vec::new()));
        }
        let Some(Self::List(details)) = current else { return };
        for detail in incoming {
            if !details.last_mut().is_some_and(|last| last.merge(detail)) {
                details.push(ReasoningDetail {
                    value: detail.clone(),
                    joined: None,
                });
            }
        }
    }

    fn result(&self) -> Json {
        match self {
            Self::Opaque(value) => value.clone(),
            Self::List(details) => Json::array(details.iter().map(ReasoningDetail::result).collect()),
        }
    }
}

impl Audio {
    /// Native audio chunks concatenate data and transcript and finish with an
    /// expiry-only delta.
    /// <https://github.com/openai/openai-node/blob/7423ac3e9351c46300cd094479cded5551a72eb4/src/lib/ChatCompletionStream.ts#L1975-L2020>
    fn accept(&mut self, delta: &Json) {
        for key in ["id", "expires_at"] {
            if let Some(value) = delta.get(key) {
                self.fields.set(key, value);
            }
        }
        for (joined, key) in [(&mut self.data, "data"), (&mut self.transcript, "transcript")] {
            if let Some(piece) = text(delta, key) {
                joined.push_str(piece);
                self.fields.set(key, Json::Null);
            }
        }
    }

    fn result(&self) -> Result<Json, ChatCompletionsStreamError> {
        if self.fields.len() < 4 {
            return Err(ChatCompletionsStreamError::IncompleteAudio);
        }
        let mut audio = self.fields.clone();
        audio.set("data", self.data.as_str());
        audio.set("transcript", self.transcript.as_str());
        Ok(audio.into())
    }
}

impl Choice {
    fn accept(&mut self, streamed: &Json) {
        self.choice_extras.capture(streamed, KNOWN_CHOICE_KEYS);
        if let Some(delta) = streamed.get("delta") {
            self.accept_delta(delta);
        }
        if let Some(logprobs) = streamed.get("logprobs").filter(|logprobs| !logprobs.is_null()) {
            let current = self.logprobs.get_or_insert_default();
            for (tokens, key) in [(&mut current.content, "content"), (&mut current.refusal, "refusal")] {
                if let Some(incoming) = logprobs.get(key).and_then(Json::as_array) {
                    tokens.get_or_insert_default().extend_from_slice(incoming);
                }
            }
        }
        if let Some(reason) = terminal_finish_reason(streamed) {
            self.finish_reason = Some(reason.into());
        }
    }

    fn accept_delta(&mut self, delta: &Json) {
        self.message_extras.capture(delta, KNOWN_DELTA_KEYS);
        self.content.push_str(text(delta, "content").unwrap_or_default());
        self.reasoning_text
            .push_str(text(delta, "reasoning_text").unwrap_or_default());
        if let Some(opaque) = text(delta, "reasoning_opaque") {
            self.reasoning_opaque = Some(opaque.into());
        }
        if let Some(refusal) = text(delta, "refusal") {
            self.refusal.get_or_insert_default().push_str(refusal);
        }
        if let Some(items) = delta.get("reasoning_items").and_then(Json::as_array) {
            self.reasoning_items.extend_from_slice(items);
        }
        if let Some(details) = delta.get("reasoning_details").filter(|details| !details.is_null()) {
            ReasoningDetails::accumulate(&mut self.reasoning_details, details);
        }
        if let Some(call) = delta.get("function_call").filter(|call| call.as_object().is_some()) {
            let current = self.function_call.get_or_insert_default();
            if let Some(name) = text(call, "name") {
                name.clone_into(&mut current.name);
            }
            current.arguments.push_str(text(call, "arguments").unwrap_or_default());
        }
        for call in delta.get("tool_calls").and_then(Json::as_array).unwrap_or_default() {
            self.tool_calls.entry(index_of(call)).or_default().accept(call);
        }
        if let Some(audio) = delta.get("audio").filter(|audio| !audio.is_null()) {
            self.audio.get_or_insert_default().accept(audio);
        }
    }

    fn result(&self, index: Index) -> Result<Json, ChatCompletionsStreamError> {
        let list = |items: &Option<Vec<Json>>| items.clone().map_or(Json::Null, Json::from);
        let mut message = json_object! {
            "role": "assistant",
            "content": Some(&self.content).filter(|text| !text.is_empty()).map_or(Json::Null, |text| text.as_str().into()),
            "refusal": self.refusal.as_deref().map_or(Json::Null, Json::from),
            "audio"?: self.audio.as_ref().map(Audio::result).transpose()?,
            "function_call"?: self.function_call.as_ref().map(|call| json!({
                "name": call.name.as_str(),
                "arguments": call.arguments.as_str(),
            })),
            "tool_calls"?: Some(&self.tool_calls)
                .filter(|calls| !calls.is_empty())
                .map(|calls| calls.values().map(ToolCall::result).collect::<Vec<_>>()),
            "reasoning_text"?: Some(self.reasoning_text.as_str()).filter(|text| !text.is_empty()),
            "reasoning_opaque"?: self.reasoning_opaque.as_ref(),
            "reasoning_items"?: Some(&self.reasoning_items).filter(|items| !items.is_empty()).cloned(),
            "reasoning_details"?: self.reasoning_details.as_ref().map(ReasoningDetails::result),
        };
        self.message_extras.write_to(&mut message);
        let mut choice = json_object! {
            "index"?: index,
            "logprobs": self.logprobs.as_ref().map_or(Json::Null, |logprobs| json!({
                "content": list(&logprobs.content),
                "refusal": list(&logprobs.refusal),
            })),
            "message": message,
            "finish_reason": self.finish_reason.clone().unwrap_or_else(|| "stop".into()),
        };
        self.choice_extras.write_to(&mut choice);
        Ok(choice.into())
    }
}

impl ChatCompletionsAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn accept(&mut self, chunk: &Json) -> Result<(), ChatCompletionsStreamError> {
        if let Some(message) = openai_error_payload_message(chunk) {
            return Err(ChatCompletionsStreamError::Upstream(message));
        }
        for (field, key) in [(&mut self.id, "id"), (&mut self.model, "model")] {
            if field.is_none() {
                *field = chunk.get(key).filter(|value| value.is_truthy()).cloned();
            }
        }
        if self.created.is_none() {
            // Some relays write no number, or zero until they know it.
            let is_known = |created: &&Json| {
                created
                    .as_number()
                    .and_then(JsonNumber::as_finite)
                    .is_some_and(|time| time != 0.0)
            };
            self.created = chunk.get("created").filter(is_known).cloned();
        }
        for (field, key) in [
            (&mut self.system_fingerprint, "system_fingerprint"),
            (&mut self.service_tier, "service_tier"),
        ] {
            if field.is_none() {
                *field = text(chunk, key).filter(|text| !text.is_empty()).map(Json::from);
            }
        }
        if let Some(usage) = chunk.get("usage").filter(|usage| usage.is_truthy()) {
            self.usage = Some(usage.clone());
        }
        self.extras.capture(chunk, KNOWN_CHUNK_KEYS);
        for choice in chunk.get("choices").and_then(Json::as_array).unwrap_or_default() {
            self.choices.entry(index_of(choice)).or_default().accept(choice);
        }
        Ok(())
    }

    pub fn result(&self) -> Result<Json, ChatCompletionsStreamError> {
        let choices = self.choices.iter().map(|(index, choice)| choice.result(*index));
        let mut result = json_object! {
            "id": self.id.clone().unwrap_or_else(|| "".into()),
            "object": "chat.completion",
            "created": self.created.clone().unwrap_or_else(|| 0.0.into()),
            "model": self.model.clone().unwrap_or_else(|| "".into()),
            "choices": choices.collect::<Result<Vec<_>, _>>()?,
            "system_fingerprint"?: self.system_fingerprint.as_ref(),
            "service_tier"?: self.service_tier.as_ref(),
            "usage"?: self.usage.as_ref(),
        };
        self.extras.write_to(&mut result);
        Ok(result.into())
    }

    /// The message of the choice at `index`, as [`Self::result`] has it.
    pub fn message(&self, index: u64) -> Result<Option<Json>, ChatCompletionsStreamError> {
        let Some(choice) = self.choices.get(&Some(index)) else {
            return Ok(None);
        };
        Ok(choice.result(Some(index))?.get("message").cloned())
    }
}

pub fn collect_to_result<'f>(frames: impl IntoIterator<Item = &'f Frame>) -> Result<Json, ChatCompletionsStreamError> {
    let mut accumulator = ChatCompletionsAccumulator::new();
    for frame in frames {
        match frame {
            Frame::Event(event) => accumulator.accept(event)?,
            Frame::Done => break,
        }
    }
    accumulator.result()
}
