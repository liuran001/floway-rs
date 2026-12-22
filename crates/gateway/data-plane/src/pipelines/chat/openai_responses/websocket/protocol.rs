//! The messages of a client's WebSocket. Port of
//! `openai-responses/websocket/lib/protocol.ts`.
//!
//! - <https://github.com/openresponses/openresponses/blob/92c12d96d7b61d6d15e2214daa5e9c6000ab6e1c/src/specifications/2026-04-24.mdx#L758-L765>
//! - <https://github.com/openai/openai-node/blob/d77cf24d9f3885739c6cba76bc009abf0ab97428/src/resources/responses/ws-base.ts#L346-L371>

use anyhow::{Error, Result};
use floway_gateway_runtime::AuthFailure;
use floway_json::{Json, JsonObject, ObjectExt, json, json_object};
use floway_protocols::common::BufferedHttpBody;
use floway_protocols::openai_responses::canonicalize_payload;

use super::super::text;
use crate::pipelines::common::errors::body_text;
use crate::pipelines::common::openai_errors::openai_internal_error;

/// What a client is told while its response takes long. It is an event of no
/// known type, which clients ignore.
pub const KEEP_ALIVE: &str = "floway:keep_alive";

const INVALID_REQUEST: &str = "invalid_request_error";

/// What a client is told went wrong: the status that HTTP would have had, and
/// the error.
pub struct Refusal {
    pub status: u16,
    pub error: JsonObject,
}

fn invalid(message: impl Into<Json>) -> Refusal {
    Refusal {
        status: 400,
        error: json_object! { "type": INVALID_REQUEST, "code": INVALID_REQUEST, "message": message.into() },
    }
}

impl From<AuthFailure> for Refusal {
    fn from(failure: AuthFailure) -> Self {
        Self {
            status: AuthFailure::STATUS.as_u16(),
            error: json_object! {
                "type": "authentication_error",
                "code": failure.reason.as_str(),
                "message": failure.message,
            },
        }
    }
}

/// `serverErrorEnvelope`.
pub fn server_error(error: &Error) -> JsonObject {
    let body = openai_internal_error(error);
    let member = |name: &str| body.get("error").and_then(|error| error.get(name)).cloned();
    json_object! {
        "type"?: member("type"),
        "code"?: member("type"),
        "message"?: member("message"),
        "provider_specific_fields"?: member("provider_specific_fields"),
    }
}

/// `errorPayloadFromBufferedBody`.
pub fn error_of_body(body: BufferedHttpBody) -> Json {
    match body {
        BufferedHttpBody::Json(body) => body,
        body => {
            let text = body_text(&body);
            json!({ "message"?: (!text.is_empty()).then_some(text) })
        }
    }
}

/// `normalizeErrorBody`: the error an upstream answered with, which has all
/// that clients look for.
pub fn refused_by_upstream(body: &Json, status: u16) -> Refusal {
    let nested = body.get("error").and_then(Json::as_object);
    let source = nested.or_else(|| body.as_object()).cloned().unwrap_or_default();
    let stated = |name: &str| source.get(name).and_then(Json::as_str).map(str::to_owned);
    let kind = stated("type").unwrap_or_else(|| {
        let kind = if status >= 500 { "server_error" } else { INVALID_REQUEST };
        kind.to_owned()
    });
    let message = stated("message");
    let message = message.unwrap_or_else(|| format!("OpenAI Responses request failed with status {status}."));
    Refusal {
        status,
        error: json_object! {
            ..&source,
            "type": kind.as_str(),
            "code": stated("code").unwrap_or_else(|| kind.clone()),
            "message": message,
        },
    }
}

/// `buildWsErrorFrame`.
/// - <https://github.com/openresponses/openresponses/blob/92c12d96d7b61d6d15e2214daa5e9c6000ab6e1c/src/specifications/2026-04-24.mdx#L166>
/// - <https://github.com/openai/codex/blob/rust-v0.169.0/codex-rs/codex-api/src/endpoint/responses_websocket.rs#L756-L768>
pub fn error_event(refusal: Refusal, retry_after: Option<&str>) -> JsonObject {
    json_object! {
        "type": "error",
        "status": u64::from(refusal.status),
        "error": refusal.error,
        "headers"?: retry_after.map(|value| json!({ "retry-after": value })),
    }
}

/// `serializeWsJson`: an event as it is sent, with the ID its client gave to
/// what it answers.
pub fn serialize(mut event: JsonObject, event_id: Option<&str>) -> Result<String> {
    if let Some(id) = event_id {
        event.set("event_id", id);
    }
    Ok(Json::from(event).stringify()?)
}

/// A `response.create` message.
pub struct Create {
    pub model: String,
    pub payload: JsonObject,
}

/// `parseWebSocketCreateFrame`, and the ID of the message if it has one.
/// <https://github.com/openresponses/openresponses/blob/92c12d96d7b61d6d15e2214daa5e9c6000ab6e1c/src/specifications/2026-04-24.mdx#L99-L115>
pub fn parse_create(message: &str) -> (Option<String>, Result<Create, Refusal>) {
    let message = match floway_json::parse(message) {
        Ok(message) => message,
        Err(error) => {
            let refusal = invalid(format!("WebSocket message must be valid JSON: {error}"));
            return (None, Err(refusal));
        }
    };
    let id = text(&message, "event_id").map(str::to_owned);
    (id, create_of(&message))
}

fn create_of(message: &Json) -> Result<Create, Refusal> {
    let (Some(members), Some(kind)) = (message.as_object(), text(message, "type")) else {
        return Err(invalid("WebSocket message must be a JSON object with a string type."));
    };
    if kind != "response.create" {
        return Err(invalid(format!("Unsupported WebSocket event type '{kind}'.")));
    }
    let mut source = match members.get("response") {
        Some(Json::Object(response)) => response.as_ref().clone(),
        Some(Json::Array(_)) => JsonObject::new(),
        _ => {
            let own = members
                .iter()
                .filter(|(name, _)| !matches!(name.as_str(), "type" | "event_id"));
            own.map(|(name, value)| (name.clone(), value.clone())).collect()
        }
    };
    source.set("stream", true);
    let (model, payload) = canonicalize_payload(&source.into()).map_err(|error| Refusal {
        status: 400,
        error: json_object! {
            "type": INVALID_REQUEST,
            "code": error.code.unwrap_or(INVALID_REQUEST),
            "message": error.message,
            "param"?: error.param,
        },
    })?;
    Ok(Create { model, payload })
}

/// `parseInterruptControlMessage`: the message if it is a
/// `response.interrupt`.
pub fn parse_interrupt(message: &str) -> Option<Json> {
    // Most messages are requests, which may be large.
    if !message.contains("response.interrupt") && !message.contains('\\') {
        return None;
    }
    let message = floway_json::parse(message).ok()?;
    (text(&message, "type") == Some("response.interrupt")).then_some(message)
}

/// `createDownstreamSequence`: numbers events of Floway's own into those of
/// the upstream.
///
/// - <https://github.com/openresponses/openresponses/blob/92c12d96d7b61d6d15e2214daa5e9c6000ab6e1c/src/specifications/2026-04-24.mdx#L117>
/// - <https://github.com/openai/openai-python/blob/3844843c277f42b0b18beaa58152cfda61df524a/src/openai/lib/streaming/responses/_responses.py#L59>
#[derive(Default)]
pub struct Sequence {
    shift: u64,
    next: u64,
}

impl Sequence {
    pub fn renumber(&mut self, event: &mut JsonObject) {
        let Some(number) = event.get("sequence_number").and_then(Json::as_index) else {
            return;
        };
        let number = number + self.shift;
        self.next = number + 1;
        event.set("sequence_number", number);
    }

    /// The number of an event of Floway's own.
    pub fn take(&mut self) -> u64 {
        self.shift += 1;
        self.next += 1;
        self.next - 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_its_own_events_in_between() {
        let mut sequence = Sequence::default();
        let numbered = |sequence: &mut Sequence, number: u64| {
            let mut event = json_object! { "sequence_number": number };
            sequence.renumber(&mut event);
            event["sequence_number"].as_index().unwrap()
        };
        assert_eq!(numbered(&mut sequence, 0), 0);
        assert_eq!(numbered(&mut sequence, 1), 1);
        assert_eq!(sequence.take(), 2);
        assert_eq!(numbered(&mut sequence, 2), 3);
        assert_eq!(sequence.take(), 4);
        assert_eq!(sequence.take(), 5);
        assert_eq!(numbered(&mut sequence, 3), 6);
    }

    #[test]
    fn knows_interrupts_however_they_are_spelled() {
        assert!(parse_interrupt(r#"{"type":"response.interrupt"}"#).is_some());
        assert!(parse_interrupt(r#"{"type":"response\u002einterrupt"}"#).is_some());
        assert!(parse_interrupt(r#"{"type":"response.create","input":"response.interrupt"}"#).is_none());
        assert!(parse_interrupt("response.interrupt").is_none());
    }
}
