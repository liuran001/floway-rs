//! Counting the tokens of a request with an upstream of another protocol. Port
//! of `common/lib/translated-count-tokens.ts`.

use floway_json::{Json, ObjectExt};
use floway_translate::InputError;
use floway_upstream_runtime::ops::{MessagesRequest, OperationOk, OperationResult};
use floway_upstream_runtime::{OperationError, ResponseHead};

use super::{
    Attempt, Protocol, anthropic_messages, gemini_generate_content, max_output_tokens, target_api, translated,
};
use crate::pipelines::common::translation::{FallbackError, translate_upstream_error};
use crate::pipelines::common::{Attempted, TranslationRecord};
use crate::shared::usage::number;

/// How a route states what an upstream of another protocol counted.
pub struct CountTokens {
    pub source: Protocol,
    pub refuse: fn(InputError) -> OperationError,
    /// Tells the client of a response without a count.
    pub invalid_response: fn(&str) -> Json,
    /// An error that has no translation.
    pub fallback: Option<fn(status: u16, message: &str) -> Json>,
    pub encode: fn(count: f64) -> Json,
}

async fn call_target(attempt: Attempt<'_>, target: Protocol, payload: Json) -> OperationResult<Json> {
    match target {
        Protocol::AnthropicMessages => {
            let request = MessagesRequest {
                payload,
                anthropic_beta: Vec::new(),
            };
            anthropic_messages::count_tokens::target(attempt, request).await
        }
        Protocol::GeminiGenerateContent => gemini_generate_content::count_tokens::target(attempt, payload).await,
        target => {
            let message = format!("The target of {} is not served yet", target.name());
            Err(OperationError::Internal(anyhow::anyhow!(message)))
        }
    }
}

/// `extractTargetTokenCount`.
fn token_count(target: Protocol, body: &Json) -> Option<f64> {
    if target == Protocol::GeminiGenerateContent {
        return number(body.get("totalTokens"));
    }
    // Anthropic says `input_tokens`, Copilot's translated count `total_tokens`.
    number(body.get("input_tokens")).or_else(|| number(body.get("total_tokens")))
}

/// Has an upstream of another protocol count, and `reshapeTranslatedCountTokens`.
pub async fn call_translated_count(
    attempt: Attempt<'_>,
    target: Protocol,
    mut payload: Json,
    route: CountTokens,
) -> Attempted<Json> {
    // Requests are only translated as ones for a stream. Gemini's say so in
    // their path.
    if route.source != Protocol::GeminiGenerateContent
        && let Some(payload) = payload.as_object_mut()
    {
        payload.set("stream", true);
    }
    let is_messages = target == Protocol::AnthropicMessages;
    let limit = max_output_tokens(attempt.candidate).filter(|_| is_messages);
    let mut translation = match translated(attempt, route.source, target, payload, limit, route.refuse).await {
        Ok(translation) => translation,
        Err(error) => return Attempted::from(Err(error)),
    };
    let mut request = std::mem::replace(&mut translation.payload, Json::Null);
    if is_messages && let Some(request) = request.as_object_mut() {
        request.shift_remove("stream");
    }
    let target_api = target_api(target);
    let OperationOk { head, body } = match call_target(attempt, target, request).await {
        Ok(ok) => ok,
        Err(error) => {
            let fallback = route.fallback.map(|body| FallbackError {
                body,
                empty_message: "Upstream token counting request failed.",
            });
            let translate = |status, body: &_| translation.error(status, body);
            return translate_upstream_error(error, target_api, translate, fallback);
        }
    };
    let outcome = match token_count(target, &body) {
        Some(count) => Ok(OperationOk {
            head,
            body: (route.encode)(count),
        }),
        None => Err(OperationError::Protocol {
            head: ResponseHead {
                status: 502,
                headers: head.headers,
            },
            error: (route.invalid_response)("Invalid upstream token counting response."),
        }),
    };
    Attempted {
        outcome,
        translation: Some(TranslationRecord {
            target_api,
            error: None,
        }),
    }
}
