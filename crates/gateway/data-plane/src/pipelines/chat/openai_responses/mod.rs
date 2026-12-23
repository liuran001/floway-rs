//! OpenAI's responses. Port of `pipelines/chat/openai-responses`.

mod affinity;
mod collaboration;
mod compact;
mod encode;
mod errors;
mod hosted;
pub mod persistent_effort;
mod resource;
pub mod session;
mod shape;
mod stamp;
mod usage;
mod websocket;

use std::sync::Arc;

use anyhow::Result;
use floway_gateway_contracts::metrics::PerformanceOperation;
use floway_http::HttpHeaders;
use floway_json::{Json, JsonObject, json};
use floway_platform::FileStore;
use floway_protocols::common::HttpRequestBody;
use floway_protocols::openai_responses::{MISSING_TERMINAL_MESSAGE, canonicalize_payload, opaque_result_to_events};
use floway_translate::TranslateError;
use floway_translate::lowering::{
    ResponsesRestorer, lower_agent_messages, lower_responses_custom_tools, lower_standalone_tool_outputs,
};
use floway_upstream_runtime::ops::{
    EventStream, OpenAIResponses, OperationOk, OperationResult, Reply, ResponsesAction, ResponsesRequest,
};
use floway_upstream_runtime::{OperationError, ResponseHead};
use floway_upstream_shared::options::Support;

use super::affinity::compatibility_of;
use super::completeness::enforce_completeness;
use super::serialize::serialize_openai_responses;
use super::{AMBIENT, Attempt, Protocol, Restore, affine_candidates, call_translated, pick_target};
use crate::pipelines::common::openai_errors::{missing_model, openai_unsupported_upstream};
use crate::pipelines::common::stamp::hex_id;
use crate::pipelines::common::{
    Attempted, CandidateErrors, ClientReply, InboundRequest, InboundResponse, Metered, Services, collect, dispatch,
    early_stream, encode_reply, json_response, run_failover, streamed, transform, wrapping,
};
use session::{Session, TurnCommitter, store_response};
pub use websocket::openai_responses_websocket;

const TARGETS: [Protocol; 4] = [
    Protocol::OpenAiResponses,
    Protocol::AnthropicMessages,
    Protocol::OpenAiChatCompletions,
    Protocol::GeminiGenerateContent,
];

/// A client does not add its own estimate of the usage of encrypted reasoning
/// when it sees this header: what the server reports has it already.
///
/// - <https://github.com/openai/codex/blob/a9b0815167c27ab13719dd12d13b63e02b70d221/codex-rs/codex-api/src/sse/responses.rs#L31-L87>
/// - <https://github.com/openai/codex/blob/a9b0815167c27ab13719dd12d13b63e02b70d221/codex-rs/codex-api/src/endpoint/responses_websocket.rs#L489-L539>
pub const REASONING_INCLUDED: (&str, &str) = ("x-reasoning-included", "true");

fn text<'j>(value: &'j Json, name: &str) -> Option<&'j str> {
    value.get(name)?.as_str()
}

/// The `type` of an event, an item, a tool or a part.
fn kind(value: &Json) -> &str {
    text(value, "type").unwrap_or_default()
}

fn input(payload: &JsonObject) -> &[Json] {
    payload.get("input").and_then(Json::as_array).unwrap_or_default()
}

/// The input of a canonical payload, which is always a list.
fn input_mut(payload: &mut JsonObject) -> &mut Vec<Json> {
    let input = payload.entry("input".to_owned()).or_insert_with(|| Vec::new().into());
    if input.as_array().is_none() {
        *input = Vec::new().into();
    }
    input.as_array_mut().expect("the input was made a list")
}

/// The stages that restate a request for an upstream that knows less, as its
/// model's options say.
async fn lower<T: Send + 'static>(
    attempt: Attempt<'_>,
    payload: &mut Json,
    lower: impl FnOnce(&Json, &FileStore) -> Result<Option<(Json, T)>, TranslateError> + Send + 'static,
) -> Result<Option<T>, OperationError> {
    let stated = payload.clone();
    let lower = move |files: &FileStore| lower(&stated, files);
    let lowered = attempt.services.with_files(payload, lower).await;
    let Some((lowered, restorer)) = lowered.map_err(errors::lowering_error)? else {
        return Ok(None);
    };
    *payload = lowered;
    Ok(Some(restorer))
}

/// `openaiResponsesTarget`: has the candidate's upstream answer in this
/// protocol.
pub async fn target(attempt: Attempt<'_>, mut request: ResponsesRequest) -> OperationResult<EventStream> {
    let Attempt {
        services,
        candidate,
        headers,
    } = attempt;
    let options = &candidate.model.options;
    let payload = &mut request.payload;
    if options.openai_responses_agent_messages == Support::Shim
        && let Some(lowered) = lower_agent_messages(payload).map_err(errors::lowering_error)?
    {
        *payload = lowered;
    }
    if options.openai_responses_standalone_tool_output == Support::Shim
        && let Some(lowered) = lower_standalone_tool_outputs(payload).map_err(errors::lowering_error)?
    {
        *payload = lowered;
    }
    let custom_tools: Option<ResponsesRestorer> = if options.openai_responses_custom_tools == Support::Shim {
        lower(attempt, payload, |payload, files| {
            lower_responses_custom_tools(payload, files, AMBIENT)
        })
        .await?
    } else {
        None
    };

    let action = request.action;
    if let Some(payload) = request.payload.as_object_mut() {
        shape::shape_request(payload, candidate, action);
    }
    let mut exchange =
        dispatch::<OpenAIResponses>(services, candidate, headers, request, openai_unsupported_upstream).await;
    let normalize = usage::Normalize::new(&candidate.upstream, &candidate.model);
    exchange.outcome = exchange.outcome.map(|ok| OperationOk {
        head: ok.head,
        body: transform(
            enforce_completeness(ok.body, MISSING_TERMINAL_MESSAGE, usage::Tracker::default()),
            normalize,
        ),
    });
    let metered = Metered::new(services, candidate, PerformanceOperation::Chat);
    let OperationOk { head, mut body } = metered.events(exchange, || usage::Meter::new(action))?;
    if let Some(restorer) = custom_tools {
        body = transform(body, Restore(restorer));
    }
    Ok(OperationOk { head, body })
}

/// The `shim-collaboration` and `route-target` stages.
async fn route(attempt: Attempt<'_>, mut request: ResponsesRequest) -> Attempted<EventStream> {
    let own = Protocol::OpenAiResponses;
    let model = &attempt.candidate.model;
    let other = pick_target(&TARGETS, model.endpoints).filter(|target| *target != own);
    let is_plain = other.is_some() || model.options.openai_responses_collaboration == Support::Shim;
    let lowered = match request.payload.as_object_mut() {
        Some(payload) if is_plain => collaboration::lower(payload, other.is_some()),
        _ => Ok(None),
    };
    let restorer = match lowered {
        Ok(restorer) => restorer,
        Err(error) => return Attempted::from(Err(error)),
    };
    let mut attempted = match other {
        Some(target) => call_translated(attempt, own, target, request.payload, errors::input_error).await,
        None => Attempted::from(target(attempt, request).await),
    };
    if let Some(restorer) = restorer {
        attempted.outcome = attempted.outcome.map(|ok| OperationOk {
            head: ok.head,
            body: transform(ok.body, restorer),
        });
    }
    attempted
}

/// `openaiResponsesRoutingStages` and what they lead to: the first upstream
/// that answers.
async fn ask(
    services: &Services,
    headers: &Arc<HttpHeaders>,
    model: String,
    request: ResponsesRequest,
    answers_warmups: bool,
) -> OperationResult<EventStream> {
    let codec = &services.chat().affinity;
    let payload = request.payload.as_object().cloned().unwrap_or_default();
    let carriers = affinity::Carriers::read(&payload, codec).map_err(OperationError::Internal)?;
    let errors = CandidateErrors {
        missing: &missing_model,
        unsupported: &errors::unsupported_model,
    };
    let rank = |candidate: &_| carriers.rank(candidate);
    let unavailable = errors::routing_unavailable;
    let required = carriers.required();
    let candidates = affine_candidates(services, model, &TARGETS, errors, &required, rank, unavailable);
    let candidates = candidates.await?;
    let attempt = |candidate| {
        let carriers = &carriers;
        let mut request = request.clone();
        async move {
            let attempt = Attempt {
                services,
                candidate: &candidate,
                headers,
            };
            if let Some(payload) = request.payload.as_object_mut() {
                carriers.project(payload, &compatibility_of(&candidate.upstream, &candidate.model));
            }
            let is_warmup = answers_warmups && request.payload.get("generate").and_then(Json::as_bool) == Some(false);
            let mut attempted = if is_warmup {
                let head = ResponseHead {
                    status: 200,
                    headers: HttpHeaders::new(),
                };
                let events = answer_warmup(attempt).map_err(OperationError::Internal);
                Attempted::from(events.map(|body| OperationOk { head, body }))
            } else {
                compact::ask(attempt, request).await
            };
            attempted.outcome = attempted.outcome.map(|ok| OperationOk {
                head: ok.head,
                body: transform(ok.body, stamp::Stamp::new(services, &candidate)),
            });
            attempted
        }
    };
    run_failover(services, candidates, attempt).await
}

/// `serializeOpenAIResponsesStreamItemsStage`: one item after the other, for
/// clients whose settings ask for it.
fn serialized(services: &Services, events: EventStream) -> EventStream {
    match services.caller.client_settings.stream_item_serialization.value.as_str() {
        "always" => serialize_openai_responses(events),
        _ => events,
    }
}

/// `answerOpenAIResponsesWebSocketWarmupStage`: Codex opens every connection
/// with a request that is to generate nothing. It is answered here; what it
/// states can be gone on from.
/// <https://github.com/openai/codex/blob/6989c6548b3737f108e2bb5ae1171b1d2032e30c/codex-rs/core/src/client.rs#L2181-L2184>
fn answer_warmup(attempt: Attempt<'_>) -> Result<EventStream> {
    let Attempt {
        services, candidate, ..
    } = attempt;
    Metered::new(services, candidate, PerformanceOperation::Chat).record_request()?;
    let none = || Json::from(0_u64);
    let response = json!({
        "id": "",
        "object": "response",
        "model": candidate.model.id.as_str(),
        "status": "completed",
        "output": Vec::<Json>::new(),
        "error": Json::Null,
        "incomplete_details": Json::Null,
        "usage": json!({ "input_tokens": none(), "output_tokens": none(), "total_tokens": none() }),
    });
    let events = opaque_result_to_events(&response)?;
    Ok(Box::pin(futures_util::stream::iter(events.into_iter().map(Ok))))
}

/// A request as its client stated it.
struct Turn {
    model: String,
    headers: Arc<HttpHeaders>,
    request: ResponsesRequest,
}

/// The `manage-session` stage: a response that goes on from state Floway
/// keeps, and becomes part of it.
async fn converse(services: &Services, turn: Turn) -> OperationResult<EventStream> {
    let Turn {
        model,
        headers,
        mut request,
    } = turn;
    let session = Session::resolve(services, &mut request.payload, None).await;
    let session = session.map_err(OperationError::Internal)??;
    let action = request.action;
    let OperationOk { head, mut body } = ask(services, &headers, model, request, false).await?;
    if action == ResponsesAction::Generate {
        body = serialized(services, body);
    }
    let committer = TurnCommitter::new(session, hex_id("resp_"));
    Ok(OperationOk {
        head,
        body: store_response(body, committer),
    })
}

async fn respond(services: Services, turn: Turn, wants_stream: bool) -> ClientReply {
    let payload = turn.request.payload.as_object().cloned().unwrap_or_default();
    let retention = services.caller.client_settings.openai_responses_retention_seconds.value;
    let is_stored = session::store::http_session_writes(retention, payload.get("store"));
    let defaults = resource::ResourceDefaults::of(&payload, &services, is_stored).map_err(OperationError::Internal)?;
    drop(payload);
    let OperationOk { head, body } = converse(&services, turn).await?;
    let complete = resource::Complete {
        defaults,
        services: services.clone(),
    };
    let response = Ok(OperationOk {
        head,
        body: transform(body, complete),
    });
    if wants_stream {
        return streamed(response);
    }
    let collected = collect(&services, response, encode::Body::default(), encode::stream_failure).await?;
    Ok(OperationOk {
        head: collected.head,
        body: Reply::Body(collected.body),
    })
}

/// `parseOpenAIResponsesJsonBody`.
fn parse(services: &Services, request: InboundRequest, action: ResponsesAction) -> Result<Turn, InboundResponse> {
    let refuse = |body: Json| {
        if let Some(dump) = &services.dump {
            dump.gateway_error();
        }
        json_response(400, body)
    };
    let invalid = |what: &str| {
        let message = format!("OpenAI Responses request body must be {what}.");
        refuse(errors::invalid_json(&message))
    };
    let body = match request.body {
        HttpRequestBody::Json(body) if body.as_object().is_some() => body,
        HttpRequestBody::Text(_) | HttpRequestBody::Multipart(_) => return Err(invalid("valid JSON")),
        _ => return Err(invalid("a JSON object")),
    };
    let (model, payload) = canonicalize_payload(&body).map_err(|error| refuse(errors::invalid_payload(error)))?;
    Ok(Turn {
        model,
        headers: request.headers,
        request: ResponsesRequest {
            payload: payload.into(),
            action,
        },
    })
}

pub async fn openai_responses(services: Services, request: InboundRequest) -> Result<InboundResponse> {
    let turn = match parse(&services, request, ResponsesAction::Generate) {
        Ok(turn) => turn,
        Err(refusal) => return Ok(refusal),
    };
    let wants_stream = turn.request.payload.get("stream").and_then(Json::as_bool) == Some(true);
    let response = Box::pin(respond(services.clone(), turn, wants_stream));
    let mut reply = early_stream(
        &services,
        "openaiResponses",
        wants_stream,
        response,
        errors::error_event,
    )
    .await;
    if let Ok(response) = &mut reply.response {
        response.head.headers.set(REASONING_INCLUDED.0, REASONING_INCLUDED.1);
    }
    encode_reply(
        reply,
        services.dump.as_ref(),
        encode::keep_alive(&services),
        || encode::Encoder::new(services.dump.clone()),
        wrapping(errors::wrap_error),
    )
}

/// The response of `/responses/compact`, which no client gets as a stream.
async fn compacted(services: &Services, turn: Turn) -> OperationResult<Json> {
    let response = converse(services, turn).await;
    let mut body = encode::Body::default();
    body.is_unary = true;
    let OperationOk { head, body } = collect(services, response, body, encode::stream_failure).await?;
    let created_at = services.started_at.div_euclid(1000);
    let body = compact::complete_compaction(&body, created_at).map_err(OperationError::Internal)?;
    Ok(OperationOk { head, body })
}

pub async fn openai_responses_compact(services: Services, request: InboundRequest) -> Result<InboundResponse> {
    let turn = match parse(&services, request, ResponsesAction::Compact) {
        Ok(turn) => turn,
        Err(refusal) => return Ok(refusal),
    };
    match Box::pin(compacted(&services, turn)).await {
        Ok(OperationOk { head, body }) => Ok(InboundResponse::json(head, body)),
        Err(error) => {
            let (head, body) = wrapping(errors::wrap_error)(error)?;
            Ok(InboundResponse::json(head, body))
        }
    }
}
