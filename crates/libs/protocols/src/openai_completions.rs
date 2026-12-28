//! Port of `openai-completions`: text completions (`POST /v1/completions`),
//! which the gateway passes through.

use std::collections::BTreeMap;

use floway_json::{Json, JsonNumber, ObjectExt as _, SpilledTextError, json, json_object};

use crate::common::{
    Decoded, Frame, Index, ProtocolStreamError, SseFrame, SseReadable, StreamDecoder, TargetFrame, TargetFrames,
    index_of, openai_error_payload_message,
};

/// `isOpenAICompletionsErrorEvent`.
pub fn is_error_event(event: &Json) -> bool {
    openai_error_payload_message(event).is_some()
}

/// `decodeOpenAICompletionsStream`.
#[derive(Debug, Default)]
pub struct CompletionsDecoder;

impl StreamDecoder for CompletionsDecoder {
    fn frame(&mut self, frame: &SseReadable) -> Result<Decoded, ProtocolStreamError> {
        Ok(match TargetFrames::new("OpenAI Completions").read(frame)? {
            TargetFrame::Skip => Decoded::Skip,
            TargetFrame::Done => Decoded::End,
            TargetFrame::Json(event) if is_error_event(&event) => Decoded::Last(event),
            TargetFrame::Json(event) => Decoded::Event(event),
        })
    }

    fn finish(&mut self) -> Result<(), ProtocolStreamError> {
        Err(ProtocolStreamError::Incomplete(
            "OpenAI Completions stream ended without a [DONE] sentinel.",
        ))
    }
}

pub fn to_sse(frame: &Frame) -> Result<SseFrame, SpilledTextError> {
    Ok(SseFrame::new(match frame {
        Frame::Done => "[DONE]".to_owned(),
        Frame::Event(event) => event.stringify()?,
    }))
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Upstream OpenAI Completions SSE error: {0}")]
pub struct CompletionsStreamError(String);

#[derive(Debug, Default)]
struct Choice {
    text: String,
    finish_reason: Option<Json>,
    logprobs: Option<Json>,
}

/// These carry per-token arrays, including absolute text offsets.
/// <https://github.com/openai/openai-node/blob/7423ac3e9351c46300cd094479cded5551a72eb4/src/resources/completions.ts>
const LOGPROB_ARRAY_KEYS: [&str; 4] = ["tokens", "token_logprobs", "top_logprobs", "text_offset"];

fn accumulate_logprobs(current: &mut Option<Json>, incoming: &Json) {
    let Some(incoming) = incoming.as_object() else {
        if !incoming.is_null() || current.is_none() {
            *current = Some(incoming.clone());
        }
        return;
    };
    let mut merged = match current.take() {
        Some(Json::Object(previous)) => std::sync::Arc::unwrap_or_clone(previous),
        _ => floway_json::JsonObject::new(),
    };
    for (key, value) in incoming {
        let is_token_list = LOGPROB_ARRAY_KEYS.contains(&key.as_str());
        match merged
            .get_mut(key)
            .and_then(Json::as_array_mut)
            .filter(|_| is_token_list)
        {
            Some(tokens) => tokens.extend_from_slice(value.as_array().unwrap_or_default()),
            None => merged.set(key, value),
        }
    }
    *current = Some(merged.into());
}

/// A stream folded back into the single-shot envelope, for the dashboard's
/// dump view. That view also shows the raw frames, so unknown fields are left
/// out here.
#[derive(Debug, Default)]
pub struct CompletionsAccumulator {
    id: Option<Json>,
    model: Option<Json>,
    created: Option<Json>,
    system_fingerprint: Option<Json>,
    service_tier: Option<Json>,
    usage: Option<Json>,
    choices: BTreeMap<Index, Choice>,
}

impl CompletionsAccumulator {
    pub fn accept(&mut self, chunk: &Json) -> Result<(), CompletionsStreamError> {
        if let Some(message) = openai_error_payload_message(chunk) {
            return Err(CompletionsStreamError(message));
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
        if self.system_fingerprint.is_none() {
            self.system_fingerprint = chunk.get("system_fingerprint").cloned();
        }
        if let Some(tier) = chunk.get("service_tier") {
            self.service_tier = Some(tier.clone());
        }
        if let Some(usage) = chunk.get("usage").filter(|usage| usage.is_truthy()) {
            self.usage = Some(usage.clone());
        }
        for choice in chunk.get("choices").and_then(Json::as_array).unwrap_or_default() {
            let current = self.choices.entry(index_of(choice)).or_default();
            current
                .text
                .push_str(choice.get("text").and_then(Json::as_str).unwrap_or_default());
            if let Some(reason) = choice.get("finish_reason").filter(|reason| reason.is_truthy()) {
                current.finish_reason = Some(reason.clone());
            }
            if let Some(logprobs) = choice.get("logprobs") {
                accumulate_logprobs(&mut current.logprobs, logprobs);
            }
        }
        Ok(())
    }

    pub fn result(&self) -> Json {
        let choices = self.choices.iter().map(|(index, choice)| {
            json!({
                "index"?: *index,
                "text": choice.text.as_str(),
                "finish_reason": choice.finish_reason.clone().unwrap_or_default(),
                "logprobs"?: choice.logprobs.as_ref(),
            })
        });
        json_object! {
            "id": self.id.clone().unwrap_or_else(|| "".into()),
            "object": "text_completion",
            "created": self.created.clone().unwrap_or_else(|| 0.0.into()),
            "model": self.model.clone().unwrap_or_else(|| "".into()),
            "choices": choices.collect::<Vec<_>>(),
            "usage"?: self.usage.as_ref(),
            "system_fingerprint"?: self.system_fingerprint.as_ref(),
            "service_tier"?: self.service_tier.as_ref(),
        }
        .into()
    }
}
