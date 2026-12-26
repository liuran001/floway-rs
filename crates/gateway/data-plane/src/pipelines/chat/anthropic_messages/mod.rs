//! Anthropic's Messages. Port of `pipelines/chat/anthropic-messages`.

mod affinity;
mod cache_ttl;
pub mod count_tokens;
pub mod errors;
mod shape;
pub mod sticky;
mod usage;
mod web_search;

use std::sync::Arc;

use anyhow::{Error, Result, anyhow};
use floway_gateway_contracts::metrics::PerformanceOperation;
use floway_gateway_dump::DumpAccumulator;
use floway_http::HttpHeaders;
use floway_json::{Json, ObjectExt, json};
use floway_protocols::anthropic_messages::{
    AnthropicId, MISSING_TERMINAL_MESSAGE, MessagesAccumulator, create_usage, parse_beta_header, to_sse, to_usage_delta,
};
use floway_protocols::common::{Frame, HttpRequestBody, SseFrame, SseWritable};
use floway_upstream_runtime::ops::{
    AnthropicMessages, EventStream, MessagesRequest, OperationOk, OperationResult, Reply,
};
use floway_upstream_runtime::{OperationError, ResponseHead};
use futures_util::StreamExt;

use super::affinity::compatibility_of;
use super::completeness::enforce_completeness;
use super::serialize::{needs_serial_anthropic_messages, serialize_anthropic_messages};
use super::{Attempt, Protocol, affine_candidates, call_translated, pick_target};
use crate::pipelines::common::{
    Attempted, CandidateErrors, ClientReply, Collector, InboundRequest, InboundResponse, Metered, Services, SseEncoder,
    collect, dispatch, early_stream, encode_reply, json_response, run_failover, streamed, take_model, transform,
    wrapping,
};
use crate::shared::usage::number;

const TARGETS: [Protocol; 4] = [
    Protocol::AnthropicMessages,
    Protocol::OpenAiResponses,
    Protocol::OpenAiChatCompletions,
    Protocol::GeminiGenerateContent,
];

fn kind(value: &Json) -> &str {
    value.get("type").and_then(Json::as_str).unwrap_or_default()
}

/// The last changes to a request before it goes upstream. A client's settings
/// come before the model's options and an alias's rules, which have the last
/// word.
fn finish_request(attempt: Attempt<'_>, request: &mut MessagesRequest) {
    let Some(payload) = request.payload.as_object_mut() else {
        return;
    };
    let ttl = &attempt.services.caller.client_settings.anthropic_messages_cache_ttl;
    cache_ttl::override_cache_ttl(payload, &mut request.anthropic_beta, &ttl.value);
    shape::shape_request(payload, attempt.candidate);
}

/// `anthropicMessagesTarget`: has the candidate's upstream answer in this
/// protocol.
pub async fn target(attempt: Attempt<'_>, mut request: MessagesRequest) -> OperationResult<EventStream> {
    let Attempt {
        services,
        candidate,
        headers,
    } = attempt;
    finish_request(attempt, &mut request);
    let mut exchange =
        dispatch::<AnthropicMessages>(services, candidate, headers, request, errors::unsupported_upstream).await;
    exchange.outcome = exchange.outcome.map(|ok| OperationOk {
        head: ok.head,
        body: enforce_completeness(ok.body, MISSING_TERMINAL_MESSAGE, usage::Tracker::default()),
    });
    let metered = Metered::new(services, candidate, PerformanceOperation::Chat);
    metered.events(exchange, usage::Meter::default)
}

/// `createAnthropicMessagesCollector`.
#[derive(Default)]
struct Body {
    accumulator: MessagesAccumulator,
    /// The last event, which the response or an error ended with.
    terminal: Option<Json>,
}

fn stream_failure(error: &Error) -> OperationError {
    crate::pipelines::common::errors::protocol_error(502, errors::internal_error(error))
}

impl Collector for Body {
    fn push(&mut self, event: &Json) -> Result<()> {
        if self.terminal.is_some() {
            return Ok(());
        }
        if kind(event) != "error" {
            self.accumulator.accept(event)?;
        }
        if matches!(kind(event), "error" | "message_stop") {
            self.terminal = Some(event.clone());
        }
        Ok(())
    }

    fn finish(self, services: &Services, head: &ResponseHead) -> Result<Json, OperationError> {
        let failed = |error: &Error| {
            if let Some(dump) = &services.dump {
                dump.failed_with(error);
            }
        };
        let Some(event) = self.terminal else {
            let error = anyhow!(MISSING_TERMINAL_MESSAGE);
            failed(&error);
            return Err(stream_failure(&error));
        };
        if kind(&event) == "error" {
            let said = |name| event.get("error").and_then(|error| error.get(name)?.as_str());
            let text = |name| said(name).unwrap_or("undefined");
            failed(&anyhow!("{}: {}", text("type"), text("message")));
            return Err(OperationError::Protocol {
                head: ResponseHead {
                    status: errors::error_status(&event),
                    headers: head.headers.clone(),
                },
                error: event,
            });
        }
        self.accumulator
            .result()
            .map_err(|error| OperationError::Internal(error.into()))
    }
}

struct Encoder(Option<Arc<DumpAccumulator>>);

impl SseEncoder for Encoder {
    fn event(&mut self, event: Json, out: &mut Vec<SseWritable>) -> Result<()> {
        let is_error = kind(&event) == "error";
        let frame = Frame::Event(event);
        if let Some(dump) = &self.0 {
            dump.frame(&frame);
            if is_error {
                dump.failed("Upstream SSE reported an error");
            }
        }
        out.extend(to_sse(&frame)?.map(SseWritable::Event));
        Ok(())
    }

    fn error(&mut self, error: &Error, out: &mut Vec<SseWritable>) {
        out.push(errors::sse_failure(error, self.0.as_deref()));
    }
}

fn keep_alive() -> SseWritable {
    SseWritable::Event(SseFrame {
        event: Some("ping".to_owned()),
        data: r#"{"type":"ping"}"#.to_owned(),
    })
}

/// Whether `agent` starts as `/^claude-cli\/\d+\.\d+\.\d+/i`.
fn is_claude_code(agent: &str) -> bool {
    const NAME: &str = "claude-cli/";
    let name = agent.get(..NAME.len()).filter(|name| name.eq_ignore_ascii_case(NAME));
    let Some(name) = name else { return false };
    let mut parts = agent[name.len()..].splitn(3, '.');
    let is_number = |part: Option<&str>| {
        part.is_some_and(|part| !part.is_empty() && part.bytes().all(|digit| digit.is_ascii_digit()))
    };
    is_number(parts.next())
        && is_number(parts.next())
        && parts
            .next()
            .is_some_and(|last| last.starts_with(|digit: char| digit.is_ascii_digit()))
}

/// Claude Code asks for a single token to see whether a model (`Hi`) or a
/// credential (`test`) works, which OpenAI Responses refuses: its
/// `max_output_tokens` is at least 16. Answered here, nobody is billed for it.
fn is_claude_code_probe(payload: &Json, headers: &HttpHeaders) -> bool {
    let is_minimal = number(payload.get("max_tokens")) == Some(1.0) && payload.get("tools").is_none();
    if !is_minimal || !headers.get("user-agent").is_some_and(is_claude_code) {
        return false;
    }
    let Some([message]) = payload.get("messages").and_then(Json::as_array) else {
        return false;
    };
    let content = message.get("content");
    let prompt = match content.and_then(Json::as_array) {
        Some([block]) if kind(block) == "text" => block.get("text").and_then(Json::as_str),
        Some(_) => None,
        None => content.and_then(Json::as_str),
    };
    message.get("role").and_then(Json::as_str) == Some("user") && matches!(prompt, Some("Hi" | "test"))
}

/// The answer to such a probe.
fn probe_events(model: &str) -> EventStream {
    let usage = create_usage(0_u64, 0_u64);
    let events = [
        json!({
            "type": "message_start",
            "message": json!({
                "id": AnthropicId::Message.id(rand::random()),
                "type": "message",
                "role": "assistant",
                "model": model,
                "content": Vec::new(),
                "stop_reason": Json::Null,
                "stop_details": Json::Null,
                "container": Json::Null,
                "diagnostics": Json::Null,
                "stop_sequence": Json::Null,
                "usage": usage.clone(),
            }),
        }),
        json!({
            "type": "message_delta",
            "delta": json!({
                "container": Json::Null,
                "stop_reason": "max_tokens",
                "stop_details": Json::Null,
                "stop_sequence": Json::Null,
            }),
            "usage": to_usage_delta(&usage),
        }),
        json!({ "type": "message_stop" }),
    ];
    Box::pin(futures_util::stream::iter(events.map(Ok)))
}

/// What is asked of each candidate, before what differs between them.
async fn ask(attempt: Attempt<'_>, mut request: MessagesRequest) -> Attempted<EventStream> {
    let candidate = attempt.candidate;
    if is_claude_code_probe(&request.payload, attempt.headers) {
        let head = ResponseHead {
            status: 200,
            headers: HttpHeaders::new(),
        };
        let body = probe_events(&candidate.model.id);
        return Attempted::from(Ok(OperationOk { head, body }));
    }
    let own = Protocol::AnthropicMessages;
    let target_protocol = pick_target(&TARGETS, candidate.model.endpoints).unwrap_or(own);
    let mut shim = None;
    if let Some(payload) = request.payload.as_object_mut() {
        if web_search::runs_for(target_protocol, candidate) {
            shim = match web_search::Shim::prepare(attempt.services, payload).await {
                Ok(shim) => shim,
                Err(error) => return Attempted::from(Err(error)),
            };
        }
        shape::strip_billing_attribution(payload, &mut request.anthropic_beta, &candidate.model.options);
    }
    let mut attempted = if target_protocol == own {
        Attempted::from(target(attempt, request).await)
    } else {
        call_translated(attempt, own, target_protocol, request.payload, errors::input_error).await
    };
    if let Some(shim) = shim {
        attempted.outcome = attempted.outcome.map(|ok| OperationOk {
            head: ok.head,
            body: shim.restore(ok.body),
        });
    }
    attempted
}

async fn respond(
    services: Services,
    headers: Arc<HttpHeaders>,
    model: String,
    request: MessagesRequest,
    wants_stream: bool,
) -> ClientReply {
    let affinity = &services.chat().affinity;
    let carriers = affinity::Carriers::read(&request.payload, affinity).map_err(OperationError::Internal)?;
    let errors = CandidateErrors {
        missing: &errors::missing_model,
        unsupported: &|model| errors::unsupported_model(model, "/messages"),
    };
    let rank = |candidate: &_| carriers.rank(&request.payload, candidate);
    let mut candidates = affine_candidates(
        &services,
        model.clone(),
        &TARGETS,
        errors,
        &[],
        rank,
        errors::routing_unavailable,
    )
    .await?;
    let any_cc = candidates.iter().any(|c| c.upstream.kind == "claude-code");
    let sticky_key =
        sticky::derive_session_key(&services.caller.api_key.id, &model, &headers, &request.payload, any_cc);
    if !carriers.has_owned()
        && let Some(key) = &sticky_key
        && let Some(preferred) = services
            .environment
            .sticky_sessions
            .lookup(key, services.repo().now_ms())
    {
        sticky::prioritize_sticky(&mut candidates, &preferred);
    }
    let attempt = |candidate: floway_gateway_catalog::GatewayModelCandidate| {
        let (services, headers, carriers, sticky_key) = (&services, &headers, &carriers, &sticky_key);
        let mut request = request.clone();
        async move {
            let upstream_id = candidate.upstream.id.clone();
            let attempt = Attempt {
                services,
                candidate: &candidate,
                headers,
            };
            if let Some(payload) = request.payload.as_object_mut() {
                carriers.project(payload, &compatibility_of(&candidate.upstream, &candidate.model));
            }
            let mut attempted = ask(attempt, request).await;
            if attempted.outcome.is_ok()
                && let Some(key) = sticky_key
            {
                services
                    .environment
                    .sticky_sessions
                    .bind(key.clone(), upstream_id, services.repo().now_ms());
            }
            attempted.outcome = attempted.outcome.map(|ok| OperationOk {
                head: ok.head,
                body: transform(ok.body, affinity::Stamp::new(services, &candidate)),
            });
            attempted
        }
    };
    let response = run_failover(&services, candidates, attempt).await;
    drop(request);
    let OperationOk { head, mut body } = response?;
    let serialization = &services.caller.client_settings.stream_item_serialization;
    if serialization.value == "always" || needs_serial_anthropic_messages(headers.get("user-agent")) {
        body = serialize_anthropic_messages(body);
    }
    let id = AnthropicId::Message.id(rand::random());
    let body: EventStream = Box::pin(body.map(move |event| event.map(|event| with_message_id(event, &id))));
    let response = Ok(OperationOk { head, body });
    if wants_stream {
        return streamed(response);
    }
    let collected = collect(&services, response, Body::default(), stream_failure).await?;
    Ok(OperationOk {
        head: collected.head,
        body: Reply::Body(collected.body),
    })
}

fn with_message_id(mut event: Json, id: &str) -> Json {
    if kind(&event) == "message_start" {
        let message = event
            .as_object_mut()
            .and_then(|event| event.get_mut("message")?.as_object_mut());
        if let Some(message) = message {
            message.set("id", id);
        }
    }
    event
}

struct Parsed {
    model: String,
    headers: Arc<HttpHeaders>,
    request: MessagesRequest,
}

/// `parseAnthropicMessagesHttpBody`.
fn parse(services: &Services, request: InboundRequest) -> Result<Parsed, InboundResponse> {
    let refuse = |body: Json| {
        if let Some(dump) = &services.dump {
            dump.gateway_error();
        }
        json_response(400, body)
    };
    let invalid = |what: &str| {
        let message = format!("Request body must {what}.");
        refuse(errors::error_body("invalid_request_error", &message, None))
    };
    let HttpRequestBody::Json(mut body) = request.body else {
        return Err(invalid("be valid JSON"));
    };
    let Some(payload) = body.as_object_mut() else {
        return Err(invalid("be a JSON object"));
    };
    let refused = ["anthropic_beta", "betas"]
        .into_iter()
        .find(|name| payload.contains_key(*name));
    if let Some(param) = refused {
        let message = format!(
            "{param} in the Anthropic Messages request body is not supported; send Anthropic beta flags with the anthropic-beta HTTP header."
        );
        let error = json!({ "message": message, "type": "invalid_request_error", "param": param });
        return Err(refuse(json!({ "error": error })));
    }
    let Some(model) = take_model(payload) else {
        return Err(invalid("include a model string"));
    };
    let beta = request.headers.get_all("anthropic-beta").collect::<Vec<_>>().join(",");
    let mut headers = (*request.headers).clone();
    headers.remove("anthropic-beta");
    Ok(Parsed {
        model,
        headers: Arc::new(headers),
        request: MessagesRequest {
            payload: body,
            anthropic_beta: parse_beta_header(&beta).map(str::to_owned).collect(),
        },
    })
}

pub async fn anthropic_messages(services: Services, request: InboundRequest) -> Result<InboundResponse> {
    let Parsed {
        model,
        headers,
        request,
    } = match parse(&services, request) {
        Ok(parsed) => parsed,
        Err(refusal) => return Ok(refusal),
    };
    let wants_stream = request.payload.get("stream").and_then(Json::as_bool) == Some(true);
    let response = Box::pin(respond(services.clone(), headers, model, request, wants_stream));
    let reply = early_stream(
        &services,
        "anthropicMessages",
        wants_stream,
        response,
        errors::error_event,
    )
    .await;
    encode_reply(
        reply,
        services.dump.as_ref(),
        keep_alive(),
        || Encoder(services.dump.clone()),
        wrapping(errors::wrap_error),
    )
}
