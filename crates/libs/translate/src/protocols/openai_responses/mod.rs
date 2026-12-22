//! Port of `protocols/openai-responses`.

mod reader;
mod request_from;
mod request_to;
mod turn;
mod writer;

use floway_json::{Json, JsonObject};

use super::{EventReader, ResponseContext, SourceProtocol, TargetProtocol};
use crate::compose::{PendingCall, Piece, Reading, RestoredTurn, assign_call_ids};
use crate::error::TranslateError;
use crate::ir::input::RequestHeader;
use crate::ir::unspill::Unspill;
use crate::round_trip::{LazySchema, SidecarOccurrence};
use crate::shared::{api_error, present, string};
use crate::{EventWriter, Protocol, TranslateOptions};

pub(super) struct Source;

impl SourceProtocol for Source {
    fn protocol(&self) -> Protocol {
        Protocol::OpenAiResponses
    }

    fn read<'p>(&self, payload: &'p Json) -> Result<Reading<'p>, TranslateError> {
        request_from::read(payload)
    }

    fn sidecars<'t>(&self, turn: &'t Json) -> Vec<SidecarOccurrence<'t>> {
        turn::sidecars(turn)
    }

    fn digest_material(&self, turn: &Json, version: u8) -> Result<Json, TranslateError> {
        Ok(turn::digest_material(turn, version))
    }

    fn replay_contents(&self, turn: &Json) -> Vec<Json> {
        turn::replay_contents(turn)
    }

    fn write_error(&self, error: &JsonObject, _status: u16) -> (Option<u16>, Json) {
        (None, turn::write_error(error).into())
    }

    fn event_writer(&self, payload: &Json) -> Box<dyn EventWriter> {
        // A client that reads its declarations back expects them as it wrote
        // them, and the upstream has them otherwise if at all.
        let tools = turn::stated_list(payload, "tools").cloned();
        let tool_choice = present(payload.get("tool_choice")).cloned();
        Box::new(writer::Writer::new(tools, tool_choice))
    }
}

pub(super) struct Target;

/// <https://github.com/openresponses/openresponses/blob/92c12d96d7b61d6d15e2214daa5e9c6000ab6e1c/public/openapi/openapi.json>
const MAX_CALL_ID_LENGTH: usize = 64;

static TEXT_PART: LazySchema = LazySchema::Node {
    text: false,
    items: None,
    fields: &[("text", LazySchema::Text)],
};

static LAZY_SCHEMA: LazySchema = LazySchema::Node {
    text: false,
    items: Some(&LazySchema::Node {
        text: false,
        items: None,
        fields: &[
            (
                "content",
                LazySchema::Node {
                    text: true,
                    items: Some(&LazySchema::Node {
                        text: false,
                        items: None,
                        fields: &[("text", LazySchema::Text), ("refusal", LazySchema::Text)],
                    }),
                    fields: &[],
                },
            ),
            (
                "summary",
                LazySchema::Node {
                    text: false,
                    items: Some(&TEXT_PART),
                    fields: &[],
                },
            ),
            ("input", LazySchema::Text),
        ],
    }),
    fields: &[],
};

fn restored_calls(restored: &RestoredTurn) -> Vec<PendingCall> {
    let items = restored.turn.as_array().unwrap_or_default().iter();
    let calls = items.filter(|item| turn::is_call(item));
    calls
        .map(|call| PendingCall {
            name: string(call, "name").unwrap_or_default(),
            call_id: string(call, "call_id"),
            wire_id: None,
            legacy: false,
        })
        .collect()
}

/// What of an error's envelope only marks it as an event.
fn transport_fields(envelope: &JsonObject) -> &'static [&'static str] {
    if envelope.get("type").and_then(Json::as_str) == Some("error") {
        &["type", "sequence_number"]
    } else {
        &[]
    }
}

impl TargetProtocol for Target {
    fn protocol(&self) -> Protocol {
        Protocol::OpenAiResponses
    }

    fn lazy_schema(&self) -> &'static LazySchema {
        &LAZY_SCHEMA
    }

    fn unspill(&self) -> Unspill {
        Unspill {
            data_urls: false,
            tool_results: false,
        }
    }

    fn write(
        &self,
        request: &mut RequestHeader,
        mut pieces: Vec<Piece>,
        _options: &TranslateOptions<'_>,
    ) -> Result<(Json, ResponseContext), TranslateError> {
        assign_call_ids(&mut pieces, |turn| Ok(restored_calls(turn)), Some(MAX_CALL_ID_LENGTH))?;
        let payload = request_to::write(request, pieces)?;
        Ok((payload, ResponseContext::default()))
    }

    fn event_reader(&self, _context: &ResponseContext) -> Box<dyn EventReader> {
        Box::new(reader::Reader::default())
    }

    fn read_error(&self, body: &Json) -> Option<JsonObject> {
        let body = body.as_object()?;
        let (source, details) = api_error::unwrap_envelope(body, transport_fields(body));
        api_error::extract_with_message(&source, &details)
    }
}
