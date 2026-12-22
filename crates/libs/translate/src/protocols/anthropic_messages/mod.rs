//! Port of `protocols/anthropic-messages`.

mod reader;
mod request_from;
mod request_to;
mod turn;
mod writer;

use floway_json::{Json, JsonObject, json, json_object};
use floway_protocols::anthropic_messages::PROMPT_TOO_LONG_MESSAGE;

use super::{EventReader, ResponseContext, SourceProtocol, TargetProtocol};
use crate::compose::{PendingCall, Piece, Reading, allocate_tool_names, assign_call_ids};
use crate::error::TranslateError;
use crate::ir::input::RequestHeader;
use crate::ir::unspill::Unspill;
use crate::round_trip::{LazySchema, SidecarOccurrence};
use crate::shared::{api_error, is_context_exceeded, schema_envelope};
use crate::{EventWriter, Protocol, TranslateOptions};

pub(super) struct Source;

/// <https://platform.claude.com/docs/en/api/errors#http-errors>
const ERROR_TYPES: [&str; 7] = [
    "invalid_request_error",
    "authentication_error",
    "permission_error",
    "not_found_error",
    "rate_limit_error",
    "api_error",
    "overloaded_error",
];

/// `messagesError`: the error object responses and streams share.
fn write_error(error: &JsonObject) -> JsonObject {
    let context_exceeded = is_context_exceeded(error);
    let stated = error.get("type").and_then(Json::as_str);
    let kind = match stated {
        _ if context_exceeded => "invalid_request_error",
        Some(stated) if ERROR_TYPES.contains(&stated) => stated,
        _ => "api_error",
    };
    let represented: &[&str] = if stated == Some(kind) {
        &["message", "type"]
    } else {
        &["message"]
    };
    let message = Json::from(PROMPT_TOO_LONG_MESSAGE);
    json_object! {
        "type": kind,
        "message"?: if context_exceeded { Some(&message) } else { error.get("message") },
        "provider_specific_fields"?: api_error::merge_extensions(error, represented, &[]),
    }
}

impl SourceProtocol for Source {
    fn protocol(&self) -> Protocol {
        Protocol::AnthropicMessages
    }

    fn read<'p>(&self, payload: &'p Json) -> Result<Reading<'p>, TranslateError> {
        request_from::read(payload)
    }

    fn sidecars<'t>(&self, turn: &'t Json) -> Vec<SidecarOccurrence<'t>> {
        turn::sidecars(turn)
    }

    fn digest_material(&self, turn: &Json, _version: u8) -> Result<Json, TranslateError> {
        turn::digest_material(turn)
    }

    fn replay_contents(&self, turn: &Json) -> Vec<Json> {
        turn::replay_contents(turn)
    }

    fn write_error(&self, error: &JsonObject, _status: u16) -> (Option<u16>, Json) {
        let body = json!({ "type": "error", "error": write_error(error) });
        (is_context_exceeded(error).then_some(400), body)
    }

    fn event_writer(&self, _payload: &Json) -> Box<dyn EventWriter> {
        Box::<writer::Writer>::default()
    }
}

pub(super) struct Target;

static LAZY_SCHEMA: LazySchema = LazySchema::Node {
    text: false,
    items: None,
    fields: &[(
        "content",
        LazySchema::Node {
            text: true,
            items: Some(&LazySchema::Node {
                text: false,
                items: None,
                fields: &[("text", LazySchema::Text), ("thinking", LazySchema::Text)],
            }),
            fields: &[],
        },
    )],
};

/// The error an object states, and what its envelope says beside it.
fn unwrap_error(envelope: &JsonObject) -> (JsonObject, Vec<JsonObject>) {
    let is_event = envelope.get("type").and_then(Json::as_str) == Some("error");
    api_error::unwrap_envelope(envelope, if is_event { &["type"] } else { &[] })
}

/// The calls of a turn that returns as it was, for the results that answer
/// them.
fn restored_calls(turn: &Json) -> Vec<PendingCall> {
    let blocks = turn.get("content").and_then(Json::as_array).unwrap_or_default();
    let text = |block: &Json, key| block.get(key).and_then(Json::as_str).map(str::to_owned);
    blocks
        .iter()
        .filter(|block| matches!(turn::kind(block), "tool_use" | "server_tool_use"))
        .map(|block| PendingCall {
            name: text(block, "name").unwrap_or_default(),
            call_id: text(block, "id"),
            wire_id: None,
            legacy: false,
        })
        .collect()
}

impl TargetProtocol for Target {
    fn protocol(&self) -> Protocol {
        Protocol::AnthropicMessages
    }

    fn lazy_schema(&self) -> &'static LazySchema {
        &LAZY_SCHEMA
    }

    fn unspill(&self) -> Unspill {
        Unspill {
            data_urls: true,
            tool_results: false,
        }
    }

    fn write(
        &self,
        request: &mut RequestHeader,
        mut pieces: Vec<Piece>,
        options: &TranslateOptions<'_>,
    ) -> Result<(Json, ResponseContext), TranslateError> {
        assign_call_ids(&mut pieces, |restored| Ok(restored_calls(&restored.turn)), None)?;
        let mut names = allocate_tool_names(request, &mut pieces)?;
        names.enveloped = schema_envelope::envelope_tools(request, &mut pieces)?;
        let payload = request_to::write(request, pieces, options.fallback_max_output_tokens)?;
        let context = ResponseContext {
            names,
            fallback_model: None,
        };
        Ok((payload, context))
    }

    fn event_reader(&self, context: &ResponseContext) -> Box<dyn EventReader> {
        Box::new(reader::Reader::new(context.names.clone()))
    }

    fn read_error(&self, body: &Json) -> Option<JsonObject> {
        let (source, details) = unwrap_error(body.as_object()?);
        api_error::extract_with_message(&source, &details)
    }
}
