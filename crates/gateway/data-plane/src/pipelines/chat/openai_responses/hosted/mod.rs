//! Tools that OpenAI runs itself, for upstreams that do not: the model calls
//! functions, Floway does what they say and asks the model again, and the
//! client sees one response. Port of the `run-hosted-tools` and
//! `remap-persistent-effort` stages.

mod history;
mod image_generation;
mod prepare;
mod turns;
mod web_search;

use anyhow::{Error, Result, anyhow};
use floway_gateway_runtime::DebugError;
use floway_json::{Json, JsonObject, ObjectExt, json};
use floway_protocols::common::BufferedHttpBody;
use floway_upstream_runtime::body::body_snippet;
use floway_upstream_runtime::ops::{EventStream, OperationOk, ResponsesAction, ResponsesRequest};
use floway_upstream_runtime::{OperationError, StreamFailure};
use futures_util::StreamExt;
use futures_util::stream::BoxStream;

use self::history::Expansion;
use self::prepare::{is_forced, leave_client_tools, rewrite_declarations};
use self::turns::{End, Turn, Turns};
use super::persistent_effort::remap_persistent_effort;
use super::{input, kind, route};
use crate::pipelines::chat::Attempt;
use crate::pipelines::chat::sidecar::SidecarDomain;
use crate::pipelines::common::Attempted;
use crate::pipelines::common::errors::{protocol_error, stream_error};
use crate::pipelines::common::openai_errors::debug_fields;

/// `HostedToolRegistration`: a tool that the upstream has not.
trait HostedTool: Send + Sync {
    /// What the model calls it, unless the client has a function of this name.
    fn base_name(&self) -> &'static str;

    /// The types of its declaration. There are none if it is only in the
    /// history.
    fn declared_as(&self) -> &'static [&'static str];

    /// A declaration with OpenAI's defaults.
    fn canonical(&self, declaration: &Json) -> Json;

    fn function(&self, canonical: &Json, name: &str) -> Json;

    /// What stands for `item` in the history, if it is a call of this tool.
    /// `replay` is what Floway sealed when it ran.
    fn expand(&self, item: &Json, replay: Option<&Json>) -> Result<Option<Expansion>>;

    fn start(&self, call: Call<'_>) -> Result<Slot>;
}

/// `InterceptedFunctionCall`.
struct Call<'c> {
    name: &'c str,
    /// `None` if they are not even almost JSON.
    arguments: Option<JsonObject>,
    /// The turn of the model, from one.
    iteration: usize,
    /// What the model read before.
    input: &'c Json,
}

/// `HostedToolResultSlot`: a call that runs.
struct Slot {
    id: String,
    /// The type of its item.
    kind: &'static str,
    start_events: [&'static str; 2],
    run: BoxStream<'static, Result<Progress>>,
}

/// The last thing a call does is to be done.
enum Progress {
    /// Something for the client.
    Event(JsonObject),
    Done(Outcome),
}

/// `HostedToolSlotResult`.
struct Outcome {
    /// Without its id.
    item: JsonObject,
    end_events: &'static [&'static str],
    /// What the call comes back with in the history.
    replay: Json,
}

/// A request that a tool refuses.
struct Refusal {
    message: String,
    param: Option<String>,
    kind: &'static str,
    code: Option<&'static str>,
}

impl From<Refusal> for OperationError {
    fn from(refusal: Refusal) -> Self {
        let error = json!({
            "message": refusal.message,
            "type": refusal.kind,
            "param": refusal.param.map_or(Json::Null, Json::from),
            "code": refusal.code.map_or(Json::Null, Json::from),
        });
        protocol_error(400, json!({ "error": error }))
    }
}

/// What comes after this stage.
async fn next(attempt: Attempt<'_>, mut request: ResponsesRequest) -> Attempted<EventStream> {
    if let Some(payload) = request.payload.as_object_mut()
        && let Err(error) = remap_persistent_effort(payload, attempt.candidate)
    {
        return Attempted::from(Err(OperationError::Internal(error)));
    }
    route(attempt, request).await
}

/// The tools of `payload` that the upstream has not.
async fn tools(attempt: Attempt<'_>, payload: &mut JsonObject) -> Result<Vec<Box<dyn HostedTool>>, OperationError> {
    let mut tools: Vec<Box<dyn HostedTool>> = Vec::new();
    if let Some(search) = web_search::WebSearch::prepare(attempt, payload).await? {
        tools.push(Box::new(search));
    }
    if let Some(images) = image_generation::ImageGeneration::prepare(attempt, payload).await? {
        tools.push(Box::new(images));
    }
    Ok(tools)
}

/// Has the upstream answer, with the tools that it lacks.
pub async fn ask(attempt: Attempt<'_>, mut request: ResponsesRequest) -> Attempted<EventStream> {
    let Some(payload) = request.payload.as_object_mut() else {
        return next(attempt, request).await;
    };
    let tools = match tools(attempt, payload).await {
        Ok(tools) if tools.is_empty() => return next(attempt, request).await,
        Ok(tools) => tools,
        Err(error) => return Attempted::from(Err(error)),
    };
    let sidecars = &attempt.services.chat().sidecars;
    let codec = sidecars.codec(SidecarDomain::OpenAIResponsesHostedToolCall);
    let prepare = || {
        let active = rewrite_declarations(payload, tools)?;
        let canonical = input(payload).to_vec();
        let expanded = history::expand(&canonical, &active, codec.as_ref())?;
        payload.set("input", expanded);
        Ok((active, canonical))
    };
    let (active, canonical) = match prepare() {
        Ok(prepared) => prepared,
        Err(error) => return Attempted::from(Err(OperationError::Internal(error))),
    };
    let max_calls = payload.get("max_tool_calls").and_then(Json::as_f64);
    let turns = Turns::new(active, max_calls);
    let runs_tools = turns.active.iter().any(|entry| !entry.tool.declared_as().is_empty());
    // A compaction may repeat items of the history, which stay as they are.
    if request.action == ResponsesAction::Compact || !runs_tools {
        return next(attempt, request).await;
    }
    let mut first = next(attempt, request.clone()).await;
    first.outcome = first.outcome.map(|ok| OperationOk {
        head: ok.head,
        body: run(attempt, request, canonical, ok.body, turns),
    });
    first
}

/// `demoteForcedServerToolChoiceAfterFirstTurn`: once a tool was called the
/// model may answer.
/// <https://developers.openai.com/api/reference/resources/responses/methods/create>
fn demote_choice(payload: &mut JsonObject) {
    match payload.get_mut("tool_choice") {
        Some(choice) if kind(choice) == "allowed_tools" => {
            if let Some(choice) = choice.as_object_mut() {
                choice.set("mode", "auto");
            }
        }
        _ => {
            payload.set("tool_choice", "auto");
        }
    }
}

fn server_error(message: String) -> JsonObject {
    let mut event = JsonObject::new();
    event.set("type", "error");
    event.set("code", "server_error");
    event.set("message", message);
    event.set("param", Json::Null);
    event
}

/// `errorEventFromOperationError`: an error of a later turn, when the client
/// has read a part of the response already.
fn error_event(error: OperationError) -> Result<JsonObject> {
    let event = |fields: &Json| fields.as_object().cloned().unwrap_or_default();
    let mut event = match error {
        OperationError::Transport { error, .. } | OperationError::Internal(error) => return Err(error),
        OperationError::Protocol { error, .. } => event(&error),
        OperationError::Raw { head, body } => match &body {
            BufferedHttpBody::Json(value) if value.as_object().is_some() => event(value),
            BufferedHttpBody::Json(value) => server_error(value.stringify()?),
            BufferedHttpBody::Text(text) if !text.is_empty() => server_error(text.clone()),
            BufferedHttpBody::Bytes(bytes) if !bytes.is_empty() => server_error(body_snippet(&body)),
            _ => server_error(format!("Upstream returned HTTP {}", head.status)),
        },
    };
    event.set("type", "error");
    Ok(event)
}

/// `responseErrorFromEvent`: the error of a response that ends with an error
/// event.
fn response_error(event: &JsonObject) -> Json {
    let nested = event.get("error").and_then(Json::as_object);
    let mut error = nested.unwrap_or(event).clone();
    if nested.is_none() {
        error.shift_remove("type");
        error.shift_remove("sequence_number");
    }
    let has_code = error.get("code").is_some_and(|code| code.as_str().is_some());
    if has_code { error.into() } else { Json::Null }
}

/// `Upstream stream failed mid-response`.
fn broken_off(error: &Error) -> JsonObject {
    let debug = DebugError::new(error);
    let mut event = server_error(format!("Upstream stream failed mid-response: {}", debug.message));
    event.set("provider_specific_fields", debug_fields(debug));
    event
}

fn run(
    attempt: Attempt<'_>,
    mut request: ResponsesRequest,
    canonical: Vec<Json>,
    mut events: EventStream,
    mut turns: Turns,
) -> EventStream {
    let sidecars = &attempt.services.chat().sidecars;
    let codec = sidecars.codec(SidecarDomain::OpenAIResponsesHostedToolCall);
    let services = attempt.services.clone();
    let candidate = attempt.candidate.clone();
    let headers = attempt.headers.clone();
    let is_forced = is_forced(request.payload.get("tool_choice"), |name| turns.is_hosted(name));
    let internal = |error: Error| Err(StreamFailure::Internal(error));
    Box::pin(async_stream::stream! {
        loop {
            let mut turn_events = events;
            let input = request.payload.get("input").cloned().unwrap_or_default();
            let choice = request.payload.get("tool_choice").cloned();
            let mut turn = Turn::default();
            let (mut due, mut shown) = (Vec::new(), Vec::new());
            let failure = loop {
                let event = turn_events.next().await;
                let end = match event {
                    Some(Ok(event)) => {
                        turn.deferral.push(event, |name| turns.is_hosted(name), &mut due);
                        None
                    }
                    Some(Err(failure)) => Some(Some(failure)),
                    None => Some(None),
                };
                if end.is_some() {
                    turn.deferral.flush(&mut due);
                }
                for event in due.drain(..) {
                    let accepted = turns.accept(&mut turn, event, &input, choice.as_ref(), &mut shown);
                    for event in shown.drain(..) {
                        yield Ok(event);
                    }
                    if let Err(error) = accepted {
                        yield internal(error);
                        return;
                    }
                }
                if let Some(failure) = end {
                    break failure;
                }
            };

            drop(turn_events);
            if let Some(failure) = failure {
                if matches!(failure, StreamFailure::Internal(_)) || !turns.is_shown() {
                    yield Err(failure);
                    return;
                }
                let event = broken_off(&stream_error(failure));
                let error = response_error(&event);
                yield Ok(turns.stamp(event.into()));
                yield turns.finish(End::Failed(Some(error))).map_err(StreamFailure::Internal);
                return;
            }

            let end = match turns.end(&mut turn) {
                Ok(end) => end,
                Err(error) => {
                    yield internal(error);
                    return;
                }
            };
            let has_called = !turn.dispatched.is_empty();
            for mut dispatched in std::mem::take(&mut turn.dispatched) {
                loop {
                    let outcome = match dispatched.slot.run.next().await {
                        Some(Ok(Progress::Event(event))) => {
                            yield Ok(turns.lifecycle(&dispatched, event));
                            continue;
                        }
                        Some(Ok(Progress::Done(outcome))) => Ok(outcome),
                        Some(Err(error)) => Err(error),
                        None => Err(anyhow!("A hosted tool ended without a result")),
                    };
                    let sealed = outcome.and_then(|outcome| {
                        let (kind, replay) = (dispatched.slot.kind, outcome.replay.clone());
                        let sealed = history::seal(codec.as_ref(), kind, &dispatched.call, replay)?;
                        Ok((outcome, sealed))
                    });
                    match sealed {
                        Ok((outcome, sealed)) => turns.settle(&dispatched, outcome, &sealed, &mut shown),
                        Err(error) => {
                            yield internal(error);
                            return;
                        }
                    }
                    for event in shown.drain(..) {
                        yield Ok(event);
                    }
                    break;
                }
            }
            let end = match end {
                End::Error => return,
                End::Nothing => Some(End::Failed(Some(json!({
                    "message": "Upstream stream ended without a terminal event (no response.created observed)",
                    "code": "server_error",
                })))),
                End::Completed if has_called && !turn.has_client_call => None,
                End::Completed if turn.has_only_refused() => {
                    let message = "Upstream model only invoked disallowed hosted tools and produced no answer.";
                    let event = server_error(message.to_owned());
                    let error = response_error(&event);
                    yield Ok(turns.stamp(event.into()));
                    Some(End::Failed(Some(error)))
                }
                end => Some(end),
            };
            if let Some(end) = end {
                yield turns.finish(end).map_err(StreamFailure::Internal);
                return;
            }

            let known: Vec<_> = canonical.iter().chain(turns.output()).cloned().collect();
            let expanded = match history::expand(&known, &turns.active, codec.as_ref()) {
                Ok(expanded) => expanded,
                Err(error) => {
                    yield internal(error);
                    return;
                }
            };
            if let Some(payload) = request.payload.as_object_mut() {
                payload.set("input", expanded);
                match turns.remaining_calls {
                    Some(remaining) if remaining <= 0.0 => leave_client_tools(payload, |name| turns.is_hosted(name)),
                    remaining => {
                        payload.shift_remove("max_tool_calls");
                        if let Some(remaining) = remaining {
                            payload.set("max_tool_calls", remaining);
                        }
                        if is_forced {
                            demote_choice(payload);
                        }
                    }
                }
            }
            turns.iteration += 1;
            let attempt = Attempt {
                services: &services,
                candidate: &candidate,
                headers: &headers,
            };
            match next(attempt, request.clone()).await.outcome {
                Ok(ok) => events = ok.body,
                Err(error) => {
                    let event = match error_event(error) {
                        Ok(event) => event,
                        Err(error) => {
                            yield internal(error);
                            return;
                        }
                    };
                    let error = response_error(&event);
                    yield Ok(turns.stamp(event.into()));
                    yield turns.finish(End::Failed(Some(error))).map_err(StreamFailure::Internal);
                    return;
                }
            }
        }
    })
}
