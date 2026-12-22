//! Operations of upstreams that take one request over HTTP, and Responses
//! turns whose conversations the upstream may keep: the stages every vendor's
//! `compose` puts together in TS.

use std::sync::Arc;

use anyhow::{Context as _, Result};
use floway_json::{Json, JsonObject, ObjectExt as _};
use floway_protocols::common::HttpRequestBody;
use floway_protocols::openai_responses::{to_compact_payload, websocket_body};

use crate::error::OperationError;
use crate::http::{OutboundHttpRequest, ResponseHead};
use crate::ops::{
    EventStream, Handler, OpenAIResponses, OperationOk, ProtocolOp, ResponsesAction, ResponsesRequest, UpstreamCall,
    decode_response,
};
use crate::responses_session::{SessionCall, manage_responses_session};
use crate::responses_turn::{ResponsesTurn, send_responses_turn};
use crate::send::{Exchange, exchange};

/// What an operation sends for a call.
pub type BuildRequest<Op> = fn(&UpstreamCall<Op>, &<Op as ProtocolOp>::Request) -> Result<OutboundHttpRequest>;

/// An operation that sends what `build` makes of a call and decodes the
/// answer.
pub fn over_http<Op: ProtocolOp>(build: BuildRequest<Op>) -> Option<Handler<Op>> {
    Some(Arc::new(move |call: UpstreamCall<Op>| {
        Box::pin(async move { send_built(&call, &call.request, build(&call, &call.request)).await })
    }))
}

/// Sends a request made for `call`, whose answer is decoded as one to
/// `request`.
pub async fn send_built<Op: ProtocolOp>(
    call: &UpstreamCall<Op>,
    request: &Op::Request,
    built: Result<OutboundHttpRequest>,
) -> Exchange<OperationOk<Op::Response>> {
    send_built_and(call, request, built, |_| {}).await
}

/// [`send_built`], with a look at the head of whatever the upstream answers.
pub async fn send_built_and<Op: ProtocolOp>(
    call: &UpstreamCall<Op>,
    request: &Op::Request,
    built: Result<OutboundHttpRequest>,
    answered: impl FnOnce(&ResponseHead),
) -> Exchange<OperationOk<Op::Response>> {
    let outbound = match built {
        Ok(outbound) => outbound,
        Err(error) => return Exchange::undialed(OperationError::Internal(error)),
    };
    let sent = exchange(&call.services, &call.upstream, outbound).await;
    Exchange {
        outcome: sent
            .outcome
            .inspect(|response| answered(&response.head))
            .and_then(|response| decode_response::<Op>(request, &call.model, response)),
        dial_started_at: sent.dial_started_at,
    }
}

fn object(payload: &Json) -> Result<&JsonObject> {
    payload.as_object().context("Expected a JSON object")
}

/// `{ ...payload, model }`.
pub fn with_model(payload: &Json, model: &str) -> Result<HttpRequestBody> {
    let mut body = object(payload)?.clone();
    body.set("model", model);
    Ok(HttpRequestBody::Json(body.into()))
}

/// `{ ...payload, stream: true, model }`.
pub fn streamed_with_model(payload: &Json, model: &str) -> Result<HttpRequestBody> {
    let mut body = object(payload)?.clone();
    body.set("stream", true);
    body.set("model", model);
    Ok(HttpRequestBody::Json(body.into()))
}

/// The body of a Responses request over HTTP.
pub fn responses_body(request: &ResponsesRequest, model: &str) -> Result<HttpRequestBody> {
    match request.action {
        ResponsesAction::Generate => streamed_with_model(&request.payload, model),
        ResponsesAction::Compact => with_model(&to_compact_payload(object(&request.payload)?).into(), model),
    }
}

/// The message that asks for a response over a WebSocket.
pub fn responses_message(payload: &Json, model: &str) -> Result<Json> {
    Ok(websocket_body(object(payload)?, model).into())
}

/// Where the conversations of a call are kept.
pub struct ResponsesHome {
    /// How long the upstream keeps responses; 0 if it does not.
    pub retention_seconds: i64,
    /// The endpoint and account that hold the responses.
    pub scope_key: String,
    pub allows_web_socket: bool,
}

type ResponsesCall = UpstreamCall<OpenAIResponses>;

/// How an upstream serves Responses.
#[derive(Clone, Copy)]
pub struct ResponsesRoute {
    pub home: fn(&ResponsesCall) -> Result<ResponsesHome>,
    pub http: BuildRequest<OpenAIResponses>,
    /// The turn that asks for the payload over the connection of a key.
    pub web_socket: for<'t> fn(&ResponsesCall, &Json, &'t str) -> Result<ResponsesTurn<'t>>,
}

impl ResponsesRoute {
    pub fn handler(self) -> Option<Handler<OpenAIResponses>> {
        Some(Arc::new(move |call: ResponsesCall| {
            Box::pin(async move { self.serve(&call).await })
        }))
    }

    pub async fn serve(self, call: &ResponsesCall) -> Exchange<OperationOk<EventStream>> {
        if call.request.action == ResponsesAction::Compact {
            return send_built(call, &call.request, (self.http)(call, &call.request)).await;
        }
        let home = match (self.home)(call) {
            Ok(home) => home,
            Err(error) => return Exchange::undialed(OperationError::Internal(error)),
        };
        manage_responses_session(SessionCall {
            services: &call.services,
            upstream: &call.upstream,
            model: &call.model,
            payload: &call.request.payload,
            retention_seconds: home.retention_seconds,
            scope_key: home.scope_key,
            allows_web_socket: home.allows_web_socket,
            send_http: &|payload| {
                Box::pin(async move {
                    let request = ResponsesRequest {
                        payload,
                        action: ResponsesAction::Generate,
                    };
                    send_built(call, &request, (self.http)(call, &request)).await
                })
            },
            send_web_socket: &|payload, connection_key| {
                Box::pin(async move {
                    let turn = (self.web_socket)(call, &payload, &connection_key);
                    let slot = call.services.web_sockets.as_ref();
                    let turn = turn.and_then(|turn| Ok((turn, slot.context("No WebSocket slot for the call")?)));
                    match turn {
                        Ok((turn, slot)) => send_responses_turn(&call.services, slot, &call.upstream, turn).await,
                        Err(error) => Exchange::undialed(OperationError::Internal(error)),
                    }
                })
            },
        })
        .await
    }
}
