//! Responses, which Workers AI serves for gpt-oss and never streams. Port of
//! `pipelines/stages/responses-json-to-sse.ts`. Models of other providers
//! stream theirs, which is of this server only.

use anyhow::{Context as _, Result, bail};
use floway_json::{Json, ObjectExt as _};
use floway_protocols::common::{BufferedHttpBody, HttpRequestBody};
use floway_protocols::openai_responses::result_to_events;
use floway_upstream_runtime::OutboundHttpRequest;
use floway_upstream_runtime::error::OperationError;
use floway_upstream_runtime::ops::{
    EventStream, OpenAIResponses, OperationOk, OperationResult, ResponsesAction, UpstreamCall, decode_response,
};
use floway_upstream_runtime::send::{Exchange, FramedBody, FramedResponse, exchange};

fn build(call: &UpstreamCall<OpenAIResponses>) -> Result<OutboundHttpRequest> {
    if call.request.action == ResponsesAction::Compact {
        bail!("Cloudflare Workers AI does not support OpenAI Responses compaction");
    }
    let payload = call.request.payload.as_object().context("Expected a JSON object")?;
    let model = &call.model.upstream_model_id;
    let mut body = payload.clone();
    body.set("stream", !super::is_hosted(model));
    body.set("model", model.as_str());
    let body = HttpRequestBody::Json(body.into());
    let mut request = super::json_request(&call.upstream, "/v1/responses", body)?;
    super::keep_session(
        &mut request,
        &call.upstream,
        model,
        &call.headers,
        &call.request.payload,
    );
    Ok(request)
}

/// The events that a complete response would have come as; `None` if the body
/// holds none.
fn expand(body: &BufferedHttpBody) -> Option<Vec<Json>> {
    let parsed;
    let result = match body {
        BufferedHttpBody::Json(value) => value,
        BufferedHttpBody::Text(text) => {
            parsed = floway_json::parse(text).ok()?;
            &parsed
        }
        BufferedHttpBody::Bytes(bytes) => {
            parsed = floway_json::parse(&String::from_utf8_lossy(bytes)).ok()?;
            &parsed
        }
        BufferedHttpBody::None => return None,
    };
    result_to_events(result).ok()
}

/// Reads a complete response as the stream it stands for. Anything else goes
/// the way of every upstream's answers.
fn decode(call: &UpstreamCall<OpenAIResponses>, response: FramedResponse) -> OperationResult<EventStream> {
    let FramedResponse { mut head, body } = response;
    if head.is_success()
        && let FramedBody::Buffered(body) = &body
        && let Some(events) = expand(body)
    {
        head.headers.set("content-type", "text/event-stream");
        let body: EventStream = Box::pin(futures_util::stream::iter(events.into_iter().map(Ok)));
        return Ok(OperationOk { head, body });
    }
    decode_response::<OpenAIResponses>(&call.request, &call.model, FramedResponse { head, body })
}

pub async fn serve(call: &UpstreamCall<OpenAIResponses>) -> Exchange<OperationOk<EventStream>> {
    let outbound = match build(call) {
        Ok(outbound) => outbound,
        Err(error) => return Exchange::undialed(OperationError::Internal(error)),
    };
    let sent = exchange(&call.services, &call.upstream, outbound).await;
    Exchange {
        outcome: sent.outcome.and_then(|response| decode(call, response)),
        dial_started_at: sent.dial_started_at,
    }
}
