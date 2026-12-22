//! Port of `protocols/openai-chat-completions`.

mod reader;
mod request_from;
mod request_to;
mod turn;
mod writer;

pub(crate) use reader::stated_error as chat_error_of_event;

use std::collections::HashMap;

use floway_json::{Json, JsonObject, json};

use super::{EventReader, ResponseContext, SourceProtocol, TargetProtocol};
use crate::compose::{PendingCall, Piece, Reading, RestoredTurn, allocate_tool_names, assign_call_ids};
use crate::error::TranslateError;
use crate::ir::input::RequestHeader;
use crate::ir::unspill::Unspill;
use crate::round_trip::{LazySchema, SidecarOccurrence};
use crate::shared::{api_error, array, schema_envelope, string};
use crate::{EventWriter, Protocol, TranslateOptions};

pub(super) struct Source;

impl SourceProtocol for Source {
    fn protocol(&self) -> Protocol {
        Protocol::OpenAiChatCompletions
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
        (None, json!({ "error": turn::write_error(error) }))
    }

    fn event_writer(&self, payload: &Json) -> Box<dyn EventWriter> {
        let is_on = |key| payload.get("stream_options").and_then(|options| options.get(key)) == Some(&Json::Bool(true));
        Box::new(writer::Writer::new(
            is_on("include_usage") && is_on("continuous_usage_stats"),
        ))
    }
}

pub(super) struct Target;

static LAZY_SCHEMA: LazySchema = LazySchema::Node {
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
        ("refusal", LazySchema::Text),
        ("reasoning", LazySchema::Text),
        ("reasoning_text", LazySchema::Text),
        ("reasoning_content", LazySchema::Text),
        (
            "tool_calls",
            LazySchema::Node {
                text: false,
                items: Some(&LazySchema::Node {
                    text: false,
                    items: None,
                    fields: &[(
                        "custom",
                        LazySchema::Node {
                            text: false,
                            items: None,
                            fields: &[("input", LazySchema::Text)],
                        },
                    )],
                }),
                fields: &[],
            },
        ),
    ],
};

/// `legacySourceCallId`: the id the source knows a message's `function_call`
/// by, which is the one no other call has.
fn legacy_call_id(restored: &RestoredTurn) -> Result<Option<String>, TranslateError> {
    let mut modern = HashMap::<Option<String>, usize>::new();
    for call in array(&restored.turn, "tool_calls") {
        *modern.entry(string(call, "id")).or_default() += 1;
    }
    let mut remaining = Vec::new();
    for id in &restored.source_call_ids {
        match modern.get_mut(id) {
            Some(count) if id.is_some() && *count > 0 => *count -= 1,
            _ => remaining.push(id),
        }
    }
    match &remaining[..] {
        [id] if modern.values().all(|count| *count == 0) => Ok((*id).clone()),
        _ => Err(TranslateError::stream(
            "Authenticated round-trip call IDs do not match restored Chat Completions tool calls",
        )),
    }
}

fn restored_calls(restored: &RestoredTurn) -> Result<Vec<PendingCall>, TranslateError> {
    let mut calls = Vec::new();
    if let Some(call) = turn::legacy_call(&restored.turn) {
        calls.push(PendingCall {
            name: string(call, "name").unwrap_or_default(),
            call_id: legacy_call_id(restored)?,
            wire_id: None,
            legacy: true,
        });
    }
    let modern = array(&restored.turn, "tool_calls").iter();
    calls.extend(modern.map(|call| PendingCall {
        name: string(turn::call_body(call), "name").unwrap_or_default(),
        call_id: string(call, "id"),
        wire_id: None,
        legacy: false,
    }));
    Ok(calls)
}

impl TargetProtocol for Target {
    fn protocol(&self) -> Protocol {
        Protocol::OpenAiChatCompletions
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
        assign_call_ids(&mut pieces, restored_calls, None)?;
        let mut names = allocate_tool_names(request, &mut pieces)?;
        names.enveloped = schema_envelope::envelope_tools(request, &mut pieces)?;
        let payload = request_to::write(request, pieces)?;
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
        let (source, details) = api_error::unwrap_envelope(body.as_object()?, &[]);
        api_error::extract_with_message(&source, &details)
    }
}
