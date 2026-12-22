//! Port of `lib/openai-responses-websocket.ts` and
//! `stages/send-openai-responses-websocket.ts` in
//! `upstreams/core/runtime/src/pipeline`: one Responses turn over a WebSocket.
//!
//! A turn sends a `response.create` message and reads events up to a terminal
//! one, after which the connection is free for the next turn. If it ends in any
//! other way, unread events may follow on the connection, which is then closed.

use std::sync::Arc;
use std::time::Instant;

use async_stream::stream;
use bytes::Bytes;
use floway_http::{HttpError, HttpHeaders, RequestBody, WebSocketMessage, is_failover_transport_error};
use floway_json::{Json, JsonNumber, parse, string::truncated};
use floway_protocols::common::{BufferedHttpBody, Decoded, ProtocolStreamError};
use floway_protocols::openai_responses::{EventNormalizer, is_stream_event, is_terminal_event};
use floway_upstream_shared::record::UpstreamSnapshot;
use tokio::sync::oneshot;

use crate::body::{json_body, parse_buffered_body};
use crate::error::{OperationError, StreamFailure};
use crate::graceful_interrupt::{GracefulInterrupt, InterruptAnswer, InterruptRequest};
use crate::http::{CapturedRequest, HttpCaptureRecorder, ResponseHead, UpstreamContractError};
use crate::ops::{EventStream, OpenAIResponses, OperationOk, ProtocolOp, decode_error_body};
use crate::send::Exchange;
use crate::services::UpstreamServices;
use crate::web_socket::{WebSocketHandle, WebSocketMessageTooLargeError, WebSocketSlot, WebSocketStaleConnectionError};

const MISSING_TYPE: &str = "Malformed upstream OpenAI Responses WebSocket event: missing string \"type\"";
const SNIPPET_LENGTH: usize = 1024;

/// Sees every event of a turn and keeps those that are not of the protocol,
/// such as `codex.rate_limits`, by returning `true`.
pub type ControlEventHandler = Box<dyn FnMut(&Json) -> bool + Send>;

/// Reads the headers of the answer to an upgrade.
pub type ReadLimit = fn(&[(String, String)]) -> Option<u64>;

pub struct ResponsesTurn<'t> {
    pub connection_key: &'t str,
    pub url: String,
    pub headers: HttpHeaders,
    pub message: Json,
    /// The longest message the upstream takes, by the headers of its answer to
    /// the upgrade.
    pub max_message_bytes: Option<ReadLimit>,
    pub control_events: Option<ControlEventHandler>,
    /// Whether the upstream knows `response.interrupt`.
    pub can_interrupt: bool,
}

/// Headers of the answer to the upgrade that are not of the first response.
const HANDSHAKE_HEADERS: [&str; 10] = [
    "connection",
    "content-encoding",
    "content-length",
    "content-type",
    "keep-alive",
    "sec-websocket-accept",
    "sec-websocket-extensions",
    "sec-websocket-protocol",
    "transfer-encoding",
    "upgrade",
];

/// `handshakeHeadersForFirstTurn`, listed as iterating a `Headers` object
/// does: by name, with repeated ones other than cookies joined.
fn first_turn_headers(headers: &[(String, String)]) -> HttpHeaders {
    let mut lines: Vec<(String, String)> = Vec::new();
    let mut own: Vec<(String, &str)> = headers
        .iter()
        .map(|(name, value)| (name.to_lowercase(), value.as_str()))
        .filter(|(name, _)| !HANDSHAKE_HEADERS.contains(&name.as_str()))
        .collect();
    own.sort_by(|(left, _), (right, _)| left.cmp(right));
    for (name, value) in own {
        match lines.last_mut() {
            Some((last, joined)) if *last == name && name != "set-cookie" => {
                joined.push_str(", ");
                joined.push_str(value);
            }
            _ => lines.push((name, value.to_owned())),
        }
    }
    lines.into_iter().collect()
}

fn text_of<'j>(value: &'j Json, key: &str) -> Option<&'j str> {
    value.get(key)?.as_str()
}

/// `extractUpstreamResponseId`.
fn response_id(event: &Json) -> Option<&str> {
    text_of(event.get("response")?, "id").filter(|id| !id.is_empty())
}

/// `extractJsonRecordHeaders`.
fn stated_headers(headers: Option<&Json>, out: &mut HttpHeaders) {
    for (name, value) in headers.and_then(Json::as_object).into_iter().flatten() {
        match value {
            Json::Text(_) => out.append(name, value.as_str().unwrap_or_default()),
            Json::Number(number) => out.append(name, JsonNumber::Float(number.as_f64()).to_string()),
            Json::Bool(value) => out.append(name, value.to_string()),
            Json::Array(values) => {
                for value in values.iter().filter_map(Json::as_str) {
                    out.append(name, value);
                }
            }
            _ => {}
        }
    }
}

/// `parsePreStreamErrorHead`: the response an error event stands for.
fn error_head(event: &Json) -> ResponseHead {
    let nested = event.get("error").filter(|error| error.as_object().is_some());
    let code = nested
        .and_then(|error| text_of(error, "code"))
        .or_else(|| text_of(event, "code"));
    let number = |key: &str| match event.get(key) {
        Some(Json::Number(number)) => Some(number.as_f64()),
        _ => None,
    };
    let stated = number("status")
        .or_else(|| number("status_code"))
        .filter(|status| status.fract() == 0.0 && (400.0..=599.0).contains(status));
    let status = stated.map_or_else(
        || match code {
            Some(
                "previous_response_not_found"
                | "websocket_connection_limit_reached"
                | "websocket_message_too_large"
                | "invalid_request_error"
                | "unsupported_parameter",
            ) => 400,
            Some("rate_limit_exceeded") => 429,
            _ => 500,
        },
        |status| status as u16,
    );
    let mut headers = HttpHeaders::default();
    stated_headers(event.get("headers"), &mut headers);
    stated_headers(nested.and_then(|error| error.get("headers")), &mut headers);
    headers.set("content-type", "application/json");
    ResponseHead { status, headers }
}

/// `parseJsonObjectFrame`.
fn read_event(text: &str) -> Result<Json, ProtocolStreamError> {
    let malformed = |message: String, source| ProtocolStreamError::Parse {
        message,
        raw: text.to_owned(),
        source,
    };
    match parse(text) {
        Ok(event @ Json::Object(_)) => Ok(event),
        Ok(_) => Err(malformed(
            "Malformed upstream OpenAI Responses WebSocket JSON: expected JSON object".to_owned(),
            None,
        )),
        Err(error) => Err(malformed(
            format!("Malformed upstream OpenAI Responses WebSocket JSON: {text}"),
            Some(error),
        )),
    }
}

/// An answer that came over the socket and is none.
fn contract_error(message: impl Into<String>, body_snippet: String) -> UpstreamContractError {
    let head = ResponseHead {
        status: 200,
        headers: [("content-type".to_owned(), "application/json".to_owned())]
            .into_iter()
            .collect(),
    };
    UpstreamContractError::new(message, &head, body_snippet)
}

fn snippet(text: &str) -> String {
    truncated(text, SNIPPET_LENGTH).unwrap_or_else(|| text.to_owned())
}

fn closed_before(what: &str, handle: &WebSocketHandle) -> String {
    let info = handle.connection.close_info().map(|info| {
        let reason = match info.reason.is_empty() {
            true => String::new(),
            false => format!(": {}", info.reason),
        };
        format!(" (code {}{reason})", info.code)
    });
    format!("Upstream WebSocket closed before {what}{}", info.unwrap_or_default())
}

/// How the connection goes on once the turn is over.
enum Afterwards {
    /// The turn was dropped in the middle of it.
    Abort,
    Close(&'static str),
    Keep,
}

/// A turn that has the connection to itself.
struct LiveTurn {
    handle: WebSocketHandle,
    recorder: Option<Box<dyn HttpCaptureRecorder>>,
    afterwards: Afterwards,
}

impl Drop for LiveTurn {
    fn drop(&mut self) {
        match self.afterwards {
            Afterwards::Abort => self.handle.abort("The turn was cancelled"),
            Afterwards::Close(reason) => self.handle.close(reason),
            Afterwards::Keep => {}
        }
    }
}

impl LiveTurn {
    fn record(&mut self, text: String) {
        if let Some(recorder) = &mut self.recorder {
            recorder.chunk(&Bytes::from(text));
        }
    }

    /// The response ended before its last event.
    fn break_off(&mut self) {
        self.afterwards = Afterwards::Close("stream terminated before terminal event");
    }

    fn fail(&mut self, error: &(dyn std::error::Error + 'static)) {
        if let Some(recorder) = self.recorder.take() {
            recorder.fail(error);
        }
    }

    /// A failure of the connection before the upstream has answered.
    fn connection_failure(&self, error: HttpError) -> OperationError {
        if self.handle.is_reused {
            return OperationError::transport(WebSocketStaleConnectionError {
                message: error.to_string(),
                source: Some(error),
            });
        }
        OperationError::transport(error)
    }

    /// The first event of the response, and its text.
    async fn first_event(
        &mut self,
        control_events: &mut Option<ControlEventHandler>,
    ) -> Result<(Json, String), OperationError> {
        loop {
            let text = match self.handle.connection.recv().await {
                Ok(Some(WebSocketMessage::Text(text))) => text,
                Ok(Some(WebSocketMessage::Binary(_))) => {
                    let message = "Upstream WebSocket emitted unexpected binary frame before first response event";
                    return Err(self.breach(message, "<binary>".to_owned()));
                }
                Ok(None) => {
                    let message = closed_before("first response event", &self.handle);
                    if self.handle.is_reused {
                        let error = WebSocketStaleConnectionError { message, source: None };
                        self.fail(&error);
                        return Err(OperationError::transport(error));
                    }
                    let error = HttpError::transport(message);
                    self.fail(&error);
                    return Err(OperationError::transport(error));
                }
                Err(error) => {
                    self.fail(&error);
                    return Err(self.connection_failure(error));
                }
            };
            let event = match read_event(&text) {
                Ok(event) => event,
                Err(error) => return Err(self.breach(&error.to_string(), snippet(&text))),
            };
            match text_of(&event, "type") {
                Some("ping") => continue,
                Some("error") => return Err(self.refusal(&event, text)),
                _ => {}
            }
            if control_events.as_mut().is_some_and(|handle| handle(&event)) {
                continue;
            }
            if !is_stream_event(&event) {
                return Err(self.breach(MISSING_TYPE, snippet(&text)));
            }
            return Ok((event, text));
        }
    }

    fn breach(&mut self, message: &str, snippet: String) -> OperationError {
        let error = contract_error(message, snippet);
        self.fail(&error);
        OperationError::transport(error)
    }

    /// An error in place of a response, after which the connection lives on.
    fn refusal(&mut self, event: &Json, text: String) -> OperationError {
        let head = error_head(event);
        // The upgrade was authorized with what is no longer valid.
        self.afterwards = match head.status {
            401 => Afterwards::Close("upstream websocket returned 401"),
            _ => Afterwards::Keep,
        };
        if let Some(mut recorder) = self.recorder.take() {
            recorder.response(&head);
            recorder.chunk(&Bytes::from(text));
            recorder.finish();
        }
        decode_error_body::<OpenAIResponses>(head, BufferedHttpBody::Json(event.clone()))
    }
}

/// `response.interrupt` in the course of a turn.
/// <https://github.com/openai/codex/blob/12de0e395d3313bc564190d983cb4f5acf0be713/codex-rs/codex-api/src/endpoint/responses_websocket.rs#L697-L709>
#[derive(Default)]
struct Interrupts {
    control: Option<Arc<GracefulInterrupt>>,
    response_id: Option<String>,
    requests: Option<oneshot::Receiver<InterruptRequest>>,
    request: Option<InterruptRequest>,
    awaits_answer: bool,
    /// The upstream answered what was not asked.
    is_confused: bool,
}

impl Interrupts {
    /// A turn can be interrupted once its response has an id.
    fn see(&mut self, event: &Json) {
        if self.response_id.is_none()
            && let Some(id) = response_id(event)
        {
            self.response_id = Some(id.to_owned());
            self.requests = self.control.as_ref().map(|control| control.register());
        }
    }

    async fn requested(&mut self) -> Option<InterruptRequest> {
        match &mut self.requests {
            Some(requests) => {
                let request = requests.await.ok();
                self.requests = None;
                request
            }
            None => std::future::pending().await,
        }
    }

    async fn forward(&mut self, request: InterruptRequest, handle: &WebSocketHandle) {
        let id = serde_json::Value::from(self.response_id.as_deref());
        let message = format!(r#"{{"type":"response.interrupt","response_id":{id},"mode":"discard_partial_items"}}"#);
        let sent = handle.connection.send_text(RequestBody::Bytes(message.into())).await;
        match sent {
            Ok(()) => {
                self.awaits_answer = true;
                self.request = Some(request);
            }
            Err(_) => drop(request.send(InterruptAnswer::Rejected)),
        }
    }

    fn answered(&mut self, event: &Json, answer: InterruptAnswer) {
        let request = self.request.take();
        let is_expected = request.is_some() && text_of(event, "response_id") == self.response_id.as_deref();
        let answer = match is_expected {
            true => {
                self.awaits_answer = false;
                answer
            }
            false => {
                self.is_confused = true;
                InterruptAnswer::Rejected
            }
        };
        if let Some(request) = request {
            // Whoever asked may have given up.
            let _ = request.send(answer);
        }
    }
}

/// The events after the first one.
struct Events {
    turn: LiveTurn,
    interrupts: Interrupts,
    control_events: Option<ControlEventHandler>,
}

impl Events {
    async fn next(&mut self) -> Result<(Json, String), StreamFailure> {
        loop {
            let received = tokio::select! {
                biased;
                request = self.interrupts.requested() => {
                    if let Some(request) = request {
                        self.interrupts.forward(request, &self.turn.handle).await;
                    }
                    continue;
                }
                received = self.turn.handle.connection.recv() => received,
            };
            let text = match received {
                Ok(Some(WebSocketMessage::Text(text))) => text,
                Ok(Some(WebSocketMessage::Binary(_))) => {
                    let message = "Upstream WebSocket emitted unexpected binary frame";
                    let error = contract_error(message, "<binary>".to_owned());
                    self.turn.fail(&error);
                    return Err(StreamFailure::Transport(error.into()));
                }
                Ok(None) => {
                    let error = HttpError::transport(closed_before("terminal event", &self.turn.handle));
                    self.turn.fail(&error);
                    return Err(StreamFailure::Transport(error.into()));
                }
                Err(error) => {
                    self.turn.fail(&error);
                    return Err(StreamFailure::Transport(error.into()));
                }
            };
            let event = match read_event(&text) {
                Ok(event) => event,
                Err(error) => {
                    self.turn.fail(&error);
                    return Err(error.into());
                }
            };
            let answer = match text_of(&event, "type") {
                Some("ping") => continue,
                Some("response.interrupt.accepted") => Some(InterruptAnswer::Accepted),
                Some("response.interrupt.failed") => Some(InterruptAnswer::Rejected),
                _ => None,
            };
            if let Some(answer) = answer {
                self.interrupts.answered(&event, answer);
                self.turn.record(text + "\n");
                continue;
            }
            self.interrupts.see(&event);
            if self.control_events.as_mut().is_some_and(|handle| handle(&event)) {
                continue;
            }
            if !is_stream_event(&event) {
                let error = ProtocolStreamError::Parse {
                    message: MISSING_TYPE.to_owned(),
                    raw: text,
                    source: None,
                };
                self.turn.fail(&error);
                return Err(error.into());
            }
            return Ok((event, text));
        }
    }

    /// Notes an event, and whether it is the last.
    fn note(&mut self, event: &Json, text: &str) -> bool {
        self.turn.record(format!("{text}\n"));
        let is_terminal = is_terminal_event(event);
        if !is_terminal && text_of(event, "type") != Some("error") {
            return false;
        }
        self.turn.afterwards = if !is_terminal {
            Afterwards::Close("upstream emitted mid-stream error event")
        } else if self.interrupts.awaits_answer {
            Afterwards::Close("terminal event arrived with unacknowledged response.interrupt in flight")
        } else if self.interrupts.is_confused {
            Afterwards::Close("upstream emitted unexpected response.interrupt acknowledgement")
        } else {
            Afterwards::Keep
        };
        self.interrupts = Interrupts::default();
        if let Some(recorder) = self.turn.recorder.take() {
            recorder.finish();
        }
        true
    }

    /// `createOpenAIResponsesWebSocketEventStream`.
    fn stream(mut self, first: (Json, String)) -> EventStream {
        Box::pin(stream! {
            let mut normalizer = EventNormalizer::default();
            let mut first = Some(first);
            loop {
                let received = match first.take() {
                    Some(first) => {
                        self.interrupts.see(&first.0);
                        Ok(first)
                    }
                    None => self.next().await,
                };
                let (event, text) = match received {
                    Ok(received) => received,
                    Err(failure) => {
                        self.turn.break_off();
                        yield Err(failure);
                        return;
                    }
                };
                let is_last = self.note(&event, &text);
                match normalizer.accept(event, &text) {
                    Ok(Decoded::Skip) => {}
                    Ok(Decoded::Event(event)) => yield Ok(event),
                    Ok(Decoded::Last(event)) => {
                        yield Ok(event);
                        return;
                    }
                    Ok(Decoded::Rest(events)) => {
                        for event in events {
                            yield Ok(event);
                        }
                        return;
                    }
                    Ok(Decoded::End) => return,
                    Err(error) => {
                        yield Err(error.into());
                        return;
                    }
                }
                if is_last {
                    return;
                }
            }
        })
    }
}

/// `createSendOpenAIResponsesWebSocketStage`.
pub async fn send_responses_turn(
    services: &UpstreamServices,
    slot: &Arc<WebSocketSlot>,
    upstream: &UpstreamSnapshot,
    turn: ResponsesTurn<'_>,
) -> Exchange<OperationOk<EventStream>> {
    let body = json_body(&turn.message, &services.files);
    let recorder = services.capture.as_ref().map(|capture| {
        capture.begin(CapturedRequest {
            upstream_id: &upstream.id,
            url: &turn.url,
            method: "WS",
            headers: &turn.headers,
            body: Some(body.clone()),
        })
    });
    let dialer = services.http.web_socket_dialer(upstream);
    let dial_started_at = Some(Instant::now());
    let acquired = slot.acquire(
        &*dialer,
        upstream,
        OpenAIResponses::NAME,
        turn.connection_key,
        &turn.url,
        &turn.headers,
    );
    let outcome = match acquired.await {
        Ok(handle) => run_turn(services, handle, recorder, body, turn).await,
        Err(error) => Err(refused_connection(error, recorder)),
    };
    Exchange {
        outcome,
        dial_started_at,
    }
}

fn refused_connection(error: HttpError, recorder: Option<Box<dyn HttpCaptureRecorder>>) -> OperationError {
    let HttpError::UpgradeRejected {
        status, headers, body, ..
    } = &error
    else {
        if let Some(recorder) = recorder {
            recorder.fail(&error);
        }
        return match is_failover_transport_error(&error) {
            true => OperationError::transport(error),
            false => OperationError::Internal(error.into()),
        };
    };
    let head = ResponseHead {
        status: *status,
        headers: headers.iter().cloned().collect(),
    };
    if let Some(mut recorder) = recorder {
        recorder.response(&head);
        if !body.is_empty() {
            recorder.chunk(body);
        }
        recorder.finish();
    }
    // These say something about the credentials and the quota.
    if matches!(status, 401 | 429) {
        let body = parse_buffered_body(body.clone(), head.content_type());
        return decode_error_body::<OpenAIResponses>(head, body);
    }
    OperationError::transport(error)
}

async fn run_turn(
    services: &UpstreamServices,
    handle: WebSocketHandle,
    recorder: Option<Box<dyn HttpCaptureRecorder>>,
    body: RequestBody,
    options: ResponsesTurn<'_>,
) -> Result<OperationOk<EventStream>, OperationError> {
    let mut turn = LiveTurn {
        handle,
        recorder,
        afterwards: Afterwards::Keep,
    };
    let length = body.content_length();
    let limit = options.max_message_bytes;
    let limit = limit.and_then(|limit| limit(turn.handle.connection.response_headers()));
    if let Some(limit) = limit.filter(|limit| length > *limit) {
        let error = WebSocketMessageTooLargeError { length, limit };
        turn.fail(&error);
        return Err(OperationError::transport(error));
    }

    turn.afterwards = Afterwards::Abort;
    if let Err(error) = turn.handle.connection.send_text(body).await {
        if let Some(own) = floway_http::find_body_source_error(&error) {
            turn.fail(own);
            return Err(OperationError::Internal(error.into()));
        }
        turn.fail(&error);
        return Err(turn.connection_failure(error));
    }

    let mut control_events = options.control_events;
    let first = turn.first_event(&mut control_events).await?;
    let head = ResponseHead {
        status: 200,
        headers: match turn.handle.is_reused {
            true => HttpHeaders::default(),
            false => first_turn_headers(turn.handle.connection.response_headers()),
        },
    };
    if let Some(recorder) = &mut turn.recorder {
        recorder.response(&head);
    }
    let control = services.graceful_interrupt.clone();
    let events = Events {
        turn,
        interrupts: Interrupts {
            control: control.filter(|_| options.can_interrupt),
            ..Interrupts::default()
        },
        control_events,
    };
    Ok(OperationOk {
        head,
        body: events.stream(first),
    })
}
