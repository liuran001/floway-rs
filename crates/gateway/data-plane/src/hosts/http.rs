//! Serves a route over HTTP: reads the request, runs the route, sends the
//! answer, and writes the request's record when all of it is over. Port of
//! `gateway/data-plane/src/hosts/http.ts`.

use std::net::SocketAddr;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use anyhow::{Context as _, Error, Result, anyhow};
use axum::body::{Body, HttpBody};
use axum::extract::{ConnectInfo, Request};
use axum::response::Response;
use bytes::{Bytes, BytesMut};
use floway_gateway_contracts::request_log::{CLIENT_LEFT_STREAM, RequestLogOperation};
use floway_gateway_dump::accumulator::one_line_error;
use floway_gateway_dump::record::HeaderLines;
use floway_gateway_dump::{CapturedResponse, DumpAccumulator, RequestLogConfig, RequestSnapshot};
use floway_gateway_runtime::{ApiKeyCaller, client_ip};
use floway_http::{BoxFuture, HttpHeaders};
use floway_json::string::trim;
use floway_protocols::common::HttpRequestBody;
use floway_protocols::common::media_type::MediaType;
use futures_util::{FutureExt, Stream, StreamExt};
use http::request::Parts;
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};

use super::multipart::{decode_lossy, decode_strict, parse_multipart};
use crate::pipelines::common::errors::{contract_violation, filter_response_headers};
use crate::pipelines::common::response::{ByteStream, InboundBody, body_bytes};
use crate::pipelines::common::services::{Environment, Services};
use crate::pipelines::common::{HostError, InboundRequest, InboundResponse};

/// A route, and how its protocol says that Floway failed.
#[derive(Clone, Copy)]
pub struct Route {
    pub run: fn(Services, InboundRequest) -> BoxFuture<'static, Result<InboundResponse>>,
    pub render_error: fn(HostError<'_>) -> InboundResponse,
}

/// `operationForPath`.
fn operation_for_path(path: &str) -> RequestLogOperation {
    let ends = |suffix: &str| path.ends_with(suffix);
    let has = |part: &str| path.contains(part);
    let chat = [
        "/chat/completions",
        "/messages",
        "/responses",
        ":generateContent",
        ":streamGenerateContent",
    ];
    if ends("/responses/compact") {
        RequestLogOperation::Compact
    } else if ends("/count_tokens") || ends(":countTokens") {
        RequestLogOperation::CountTokens
    } else if chat.into_iter().any(has) {
        RequestLogOperation::Chat
    } else if ends("/completions") {
        RequestLogOperation::Completions
    } else if ends("/embeddings") {
        RequestLogOperation::Embeddings
    } else if has("/images/") {
        RequestLogOperation::Images
    } else if has("/audio/") {
        RequestLogOperation::Audio
    } else if ends("/rerank") {
        RequestLogOperation::Rerank
    } else if has("/decisions") || has("/system_one") {
        RequestLogOperation::Decision
    } else if ends("/search") {
        RequestLogOperation::Search
    } else {
        RequestLogOperation::Unknown
    }
}

/// `parseHttpRequestBody`.
pub fn parse_request_body(bytes: &Bytes, content_type: Option<&str>) -> HttpRequestBody {
    if bytes.is_empty() {
        return HttpRequestBody::None;
    }
    if let Some(content_type) = content_type
        && MediaType::parse(content_type).is_some_and(|kind| kind.is_multipart_form_data())
    {
        return match parse_multipart(bytes, content_type) {
            Some(parts) => HttpRequestBody::Multipart(parts),
            None => HttpRequestBody::Text(decode_lossy(bytes)),
        };
    }
    let Some(text) = decode_strict(bytes) else {
        return HttpRequestBody::Text(decode_lossy(bytes));
    };
    // What is no JSON the routes refuse in the client's protocol.
    match floway_json::parse(trim(text)) {
        Ok(value) => HttpRequestBody::Json(value),
        Err(_) => HttpRequestBody::Text(text.to_owned()),
    }
}

/// What to reserve for a body at most because its length was announced.
const MAX_RESERVED_BYTES: u64 = 64 * 1024 * 1024;

async fn read_body(body: Body) -> Result<Bytes, axum::Error> {
    let announced = HttpBody::size_hint(&body).lower().min(MAX_RESERVED_BYTES);
    let mut chunks = body.into_data_stream();
    let Some(first) = chunks.next().await.transpose()? else {
        return Ok(Bytes::new());
    };
    let Some(second) = chunks.next().await.transpose()? else {
        return Ok(first);
    };
    let mut bytes = BytesMut::with_capacity((announced as usize).max(first.len() + second.len()));
    bytes.extend_from_slice(&first);
    bytes.extend_from_slice(&second);
    while let Some(chunk) = chunks.next().await {
        bytes.extend_from_slice(&chunk?);
    }
    Ok(bytes.freeze())
}

/// Credentials for Floway itself, which upstreams must not see.
const FLOWAY_AUTH_HEADERS: [&str; 5] = [
    "authorization",
    "x-api-key",
    "x-goog-api-key",
    "x-floway-admin-key",
    "x-floway-session",
];

/// `stripFlowayAuthHeaders`.
pub fn strip_floway_auth(mut headers: HttpHeaders) -> HttpHeaders {
    headers.retain(|name| {
        let is = |header: &&str| name.eq_ignore_ascii_case(header);
        !FLOWAY_AUTH_HEADERS.iter().any(is)
    });
    headers
}

/// The status of a client that left before it was answered.
const CLIENT_CLOSED_REQUEST: u16 = 499;

/// Whether RFC 9110 §6.4.1 lets a response with this status have a body.
fn allows_body(status: u16) -> bool {
    !(matches!(status, 204 | 205 | 304) || (100..200).contains(&status))
}

fn wire_headers(lines: &[(String, String)]) -> Result<HeaderMap> {
    let mut headers = HeaderMap::with_capacity(lines.len());
    for (name, value) in lines {
        // The characters of a value are its bytes.
        let bytes: Option<Vec<u8>> = value.chars().map(|char| u8::try_from(char).ok()).collect();
        let parsed = bytes.and_then(|bytes| HeaderValue::from_maybe_shared(Bytes::from(bytes)).ok());
        let value = parsed.with_context(|| format!("the response header {name} has an invalid value"))?;
        headers.append(HeaderName::from_bytes(name.as_bytes())?, value);
    }
    Ok(headers)
}

fn response(status: u16, headers: &[(String, String)], body: Body) -> Result<Response> {
    let mut response = Response::new(body);
    *response.status_mut() = StatusCode::from_u16(status)?;
    *response.headers_mut() = wire_headers(headers)?;
    Ok(response)
}

/// A request nobody keeps a record of.
pub fn unrecorded(rendered: InboundResponse) -> Result<Response> {
    let InboundBody::Buffered(body) = rendered.body else {
        return Err(anyhow!("an error must be answered with a buffered response"));
    };
    let status = rendered.head.status;
    let bytes = if allows_body(status) {
        body_bytes(body)
    } else {
        Bytes::new()
    };
    response(status, &rendered.head.headers.to_wire(), Body::from(bytes))
}

/// `answer`, or how a route says that Floway failed.
fn answer_or_fail(answer: Result<Response>, render_error: fn(HostError<'_>) -> InboundResponse) -> Response {
    answer.unwrap_or_else(|error| {
        tracing::error!("answering a request failed: {error:#}");
        let rendered = unrecorded(render_error(HostError::Panic(&error)));
        rendered.expect("errors are rendered without upstream headers")
    })
}

/// A route that lists what Floway has. Nobody keeps a record of its requests.
#[derive(Clone, Copy)]
pub struct ListingRoute {
    pub run: fn(Arc<Environment>, ApiKeyCaller, Parts) -> BoxFuture<'static, Result<Response>>,
    /// How the protocol of a client with these headers says that Floway failed.
    pub render_error: fn(&HeaderMap) -> fn(HostError<'_>) -> InboundResponse,
}

impl ListingRoute {
    pub async fn serve(self, environment: Arc<Environment>, request: Request) -> Response {
        let (parts, _) = request.into_parts();
        let render_error = (self.render_error)(&parts.headers);
        let answered = match environment.auth.data_plane(&parts.headers, &parts.uri).await {
            Ok(Ok(caller)) => (self.run)(environment, caller, parts).await,
            Ok(Err(failure)) => unrecorded(render_error(HostError::Unauthorized(&failure))),
            Err(error) => Err(error),
        };
        answer_or_fail(answered, render_error)
    }
}

/// The record of a request that is written when the request is over, however
/// it ends.
struct Record {
    dump: Arc<DumpAccumulator>,
    services: Services,
}

impl Record {
    /// Writes the record after the background work of the request, which adds
    /// to it. It is not awaited: the client has its answer.
    fn write(self, captured: Option<CapturedResponse>) {
        let Self { dump, services } = self;
        let runtime = services.runtime().clone();
        runtime.spawn(async move {
            services.drain().await;
            let written = match captured {
                Some(captured) => dump.write_captured(captured).await,
                None if dump.logs_request() => dump.write_aborted().await,
                None => Ok(()),
            };
            if let Err(error) = written {
                tracing::error!("[dump] archive write failed: {error:#}");
            }
        });
    }
}

/// Holds the record while the route runs. Dropped with it, the client left.
struct Unanswered(Option<Record>);

impl Drop for Unanswered {
    fn drop(&mut self) {
        if let Some(record) = self.0.take() {
            record.write(None);
        }
    }
}

/// An event stream on its way to the client, of which the record keeps count
/// and, if it is to have them, the bytes.
struct Recorded {
    events: Option<ByteStream>,
    record: Option<Record>,
    status: u16,
    headers: HeaderLines,
    chunks: Vec<Bytes>,
    payload_bytes: u64,
}

impl Recorded {
    fn finish(&mut self, stream_error: Option<String>) {
        // Dropped first: that settles what is still open upstream, which the
        // record waits for.
        self.events = None;
        let Some(record) = self.record.take() else { return };
        let captures = record.dump.captures_payloads();
        record.write(Some(CapturedResponse {
            status: self.status,
            headers: std::mem::take(&mut self.headers),
            raw_captured: captures,
            streamed: true,
            bytes: std::mem::take(&mut self.chunks).concat().into(),
            payload_bytes: self.payload_bytes,
            stream_error,
        }));
    }
}

impl Stream for Recorded {
    type Item = Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let Some(events) = &mut self.events else {
            return Poll::Ready(None);
        };
        let Poll::Ready(step) = events.poll_next_unpin(cx) else {
            return Poll::Pending;
        };
        match &step {
            Some(Ok(chunk)) => {
                self.payload_bytes += chunk.len() as u64;
                if self
                    .record
                    .as_ref()
                    .is_some_and(|record| record.dump.captures_payloads())
                {
                    self.chunks.push(chunk.clone());
                }
            }
            Some(Err(error)) => {
                if let Some(record) = &self.record {
                    record.dump.failed_with(error);
                }
                let message = error.to_string();
                self.finish(Some(message));
            }
            None => self.finish(None),
        }
        Poll::Ready(step)
    }
}

impl Drop for Recorded {
    fn drop(&mut self) {
        if self.record.is_some() {
            self.finish(Some(CLIENT_LEFT_STREAM.to_owned()));
        }
    }
}

struct Inbound {
    path: String,
    remote: Option<SocketAddr>,
    request: Request,
}

impl Route {
    /// Answers a request of whoever its headers say.
    pub async fn serve(self, environment: Arc<Environment>, request: Request) -> Response {
        let caller = environment.auth.data_plane(request.headers(), request.uri()).await;
        let answered = match caller {
            Ok(Ok(caller)) => self.answer(environment, caller, request).await,
            Ok(Err(failure)) => unrecorded((self.render_error)(HostError::Unauthorized(&failure))),
            Err(error) => Err(error),
        };
        answer_or_fail(answered, self.render_error)
    }

    async fn answer(self, environment: Arc<Environment>, caller: ApiKeyCaller, request: Request) -> Result<Response> {
        let started_at = environment.repo.now_ms();
        let remote = request.extensions().get::<ConnectInfo<SocketAddr>>().map(|info| info.0);
        let path = request.uri().path().to_owned();
        let inbound = Inbound { path, remote, request };
        let (parts, body) = inbound.request.into_parts();
        let (body, upload_error) = match read_body(body).await {
            Ok(body) => (body, None),
            Err(error) => (Bytes::new(), Some(one_line_error(&error.to_string()))),
        };
        let is_cut_off = upload_error.is_some();

        let settings = environment.repo.call(|repo| repo.site_settings().get()).await?;
        let headers = HttpHeaders::from_response(&parts.headers);
        let captures = caller.api_key.dump_retention_seconds.is_some();
        let dump = (captures || settings.request_logs.enabled).then(|| {
            let snapshot = RequestSnapshot {
                method: parts.method.to_string(),
                path: inbound.path.clone(),
                headers: if captures { headers.to_wire() } else { Vec::new() },
                body_length: body.len() as u64,
                stream_error: upload_error,
            };
            let request_log = settings.request_logs.enabled.then(|| RequestLogConfig {
                user_id: caller.user.id,
                operation: operation_for_path(&inbound.path),
                runtime_location: environment.runtime_location.clone(),
                client_ip: settings
                    .request_logs
                    .record_ip
                    .then(|| client_ip(&parts.headers, inbound.remote))
                    .flatten(),
            });
            Arc::new(DumpAccumulator::new(
                environment.repo.clone(),
                caller.api_key.id.clone(),
                snapshot,
                if captures { body.clone() } else { Bytes::new() },
                started_at,
                captures.then(|| environment.dumps.clone()),
                request_log,
            ))
        });

        let services = Services::new(environment, caller, started_at, dump.clone(), None)?;
        let mut unanswered = Unanswered(dump.map(|dump| Record {
            dump,
            services: services.clone(),
        }));
        if is_cut_off {
            return response(CLIENT_CLOSED_REQUEST, &[], Body::empty());
        }

        let content_type = headers.get("content-type").map(str::to_owned);
        let inbound = InboundRequest {
            uri: parts.uri,
            headers: Arc::new(strip_floway_auth(headers)),
            body: parse_request_body(&body, content_type.as_deref()),
        };
        drop(body);
        let run = AssertUnwindSafe((self.run)(services, inbound)).catch_unwind();
        let answer = match run.await {
            Ok(Ok(answer)) => answer,
            Ok(Err(error)) => self.fail(&error, unanswered.0.as_ref()),
            Err(panic) => {
                let message = panic
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| panic.downcast_ref::<&str>().copied());
                let error = anyhow!("{}", message.unwrap_or("a route panicked"));
                self.fail(&error, unanswered.0.as_ref())
            }
        };
        send(answer, &mut unanswered).or_else(|error| {
            let rendered = self.fail(&error, unanswered.0.as_ref());
            send(rendered, &mut unanswered)
        })
    }

    fn fail(self, error: &Error, record: Option<&Record>) -> InboundResponse {
        if let Some(record) = record {
            record.dump.failed_with(error);
        }
        let mut rendered = (self.render_error)(HostError::Panic(error));
        if let Some(violation) = contract_violation(error) {
            let mut headers = violation.head.headers.clone();
            filter_response_headers(&mut headers);
            headers.remove("content-type");
            for (name, value) in headers.to_wire() {
                rendered.head.headers.append(name, value);
            }
        }
        rendered
    }
}

fn send(answer: InboundResponse, unanswered: &mut Unanswered) -> Result<Response> {
    let status = answer.head.status;
    let headers = answer.head.headers.to_wire();
    let streamed = |events| {
        let captures = unanswered
            .0
            .as_ref()
            .is_some_and(|record| record.dump.captures_payloads());
        Recorded {
            events: Some(events),
            record: None,
            status,
            headers: if captures { headers.clone() } else { Vec::new() },
            chunks: Vec::new(),
            payload_bytes: 0,
        }
    };
    let bytes = match answer.body {
        InboundBody::Events(events) if allows_body(status) => {
            let mut events = streamed(events);
            // The headers are checked before the record is let go of.
            let mut response = response(status, &headers, Body::empty())?;
            events.record = unanswered.0.take();
            *response.body_mut() = match events.record {
                Some(_) => Body::from_stream(events),
                None => Body::from_stream(events.events.take().expect("not started")),
            };
            return Ok(response);
        }
        InboundBody::Buffered(body) if allows_body(status) => body_bytes(body),
        InboundBody::Events(_) | InboundBody::Buffered(_) => Bytes::new(),
    };
    let response = response(status, &headers, Body::from(bytes.clone()))?;
    if let Some(record) = unanswered.0.take() {
        let captures = record.dump.captures_payloads();
        let captured = CapturedResponse {
            status,
            payload_bytes: bytes.len() as u64,
            headers: if captures { headers } else { Vec::new() },
            raw_captured: captures,
            streamed: false,
            bytes: if captures { bytes } else { Bytes::new() },
            stream_error: None,
        };
        record.write(Some(captured));
    }
    Ok(response)
}
