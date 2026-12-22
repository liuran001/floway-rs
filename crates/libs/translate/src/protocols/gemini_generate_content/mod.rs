//! Port of `protocols/gemini-generate-content`.

mod reader;
mod request_from;
mod request_to;
mod schema;
mod turn;
mod writer;

pub(crate) use request_from::kind_name as gemini_part_name;
pub(crate) use turn::read_error as gemini_error_of_event;

use floway_json::{Json, JsonObject, json};

use super::{EventReader, ResponseContext, SourceProtocol, TargetProtocol};
use crate::compose::{PendingCall, Piece, Reading, RestoredTurn, allocate_tool_names, assign_call_ids};
use crate::error::TranslateError;
use crate::ir::input::RequestHeader;
use crate::ir::unspill::Unspill;
use crate::round_trip::{LazySchema, SidecarOccurrence};
use crate::shared::{schema_envelope, string};
use crate::{EventWriter, Protocol, TranslateOptions};

pub(super) struct Source;

impl SourceProtocol for Source {
    fn protocol(&self) -> Protocol {
        Protocol::GeminiGenerateContent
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

    fn write_error(&self, error: &JsonObject, status: u16) -> (Option<u16>, Json) {
        let (status, error) = turn::write_error(error, Some(status));
        (Some(status), json!({ "error": error }))
    }

    fn event_writer(&self, payload: &Json) -> Box<dyn EventWriter> {
        let config = payload
            .get("generationConfig")
            .and_then(|config| config.get("thinkingConfig"));
        let include = config.and_then(|config| config.get("includeThoughts"));
        Box::new(writer::Writer::new(include == Some(&Json::Bool(true))))
    }
}

pub(super) struct Target;

static LAZY_SCHEMA: LazySchema = LazySchema::Node {
    text: false,
    items: Some(&LazySchema::Node {
        text: false,
        items: None,
        fields: &[(
            "parts",
            LazySchema::Node {
                text: false,
                items: Some(&LazySchema::Node {
                    text: false,
                    items: None,
                    fields: &[
                        ("text", LazySchema::Text),
                        (
                            "inlineData",
                            LazySchema::Node {
                                text: false,
                                items: None,
                                fields: &[("data", LazySchema::Text)],
                            },
                        ),
                    ],
                }),
                fields: &[],
            },
        )],
    }),
    fields: &[],
};

/// The calls of a turn that returns as it was. Google does not give all of
/// them an id, so the source knows those by one made up for it.
fn restored_calls(restored: &RestoredTurn) -> Result<Vec<PendingCall>, TranslateError> {
    let calls: Vec<&Json> = turn::calls_of(&restored.turn).collect();
    if calls.len() != restored.source_call_ids.len() {
        return Err(TranslateError::stream(
            "Authenticated round-trip call IDs do not match restored Gemini GenerateContent function calls",
        ));
    }
    let calls = calls.into_iter().zip(&restored.source_call_ids);
    calls
        .map(|(call, source_id)| {
            let wire_id = string(call, "id").filter(|id| !id.is_empty());
            if wire_id.is_some() && wire_id != *source_id {
                return Err(TranslateError::stream(
                    "Authenticated round-trip call ID does not match restored Gemini GenerateContent wire call ID",
                ));
            }
            Ok(PendingCall {
                name: string(call, "name").unwrap_or_default(),
                call_id: source_id.clone(),
                wire_id,
                legacy: false,
            })
        })
        .collect()
}

impl TargetProtocol for Target {
    fn protocol(&self) -> Protocol {
        Protocol::GeminiGenerateContent
    }

    fn lazy_schema(&self) -> &'static LazySchema {
        &LAZY_SCHEMA
    }

    fn unspill(&self) -> Unspill {
        Unspill {
            data_urls: true,
            tool_results: true,
        }
    }

    fn write(
        &self,
        request: &mut RequestHeader,
        mut pieces: Vec<Piece>,
        options: &TranslateOptions<'_>,
    ) -> Result<(Json, ResponseContext), TranslateError> {
        assign_call_ids(&mut pieces, restored_calls, None)?;
        let mut names = allocate_tool_names(request, &mut pieces)?;
        names.enveloped = schema_envelope::envelope_tools(request, &mut pieces)?;
        let payload = request_to::write(request, &pieces)?;
        let context = ResponseContext {
            names,
            fallback_model: options.fallback_model.clone(),
        };
        Ok((payload, context))
    }

    fn event_reader(&self, context: &ResponseContext) -> Box<dyn EventReader> {
        let fallback_model = context.fallback_model.as_deref();
        Box::new(reader::Reader::new(context.names.clone(), fallback_model))
    }

    fn read_error(&self, body: &Json) -> Option<JsonObject> {
        turn::read_error_body(body)
    }
}

/// The error object of an event. `http_status` is that of a failed response.
pub(crate) fn gemini_error_to_send(error: &JsonObject, http_status: Option<u16>) -> JsonObject {
    turn::write_error(error, http_status).1
}
