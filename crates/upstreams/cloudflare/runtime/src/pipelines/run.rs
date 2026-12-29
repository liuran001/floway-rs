//! `/ai/run/{model}`, where every hosted model has a request and an answer of
//! its own. The answer is the `result` of an envelope.
//! <https://developers.cloudflare.com/workers-ai/get-started/rest-api/>
//!
//! Rerankers, Clef and EmbeddingGemma are of this server only. The shapes come from the
//! schemas of the models:
//! <https://developers.cloudflare.com/workers-ai/models/bge-reranker-base/>
//! <https://developers.cloudflare.com/workers-ai/models/clef/>

use anyhow::{Context as _, Result, bail};
use floway_json::string::encode_uri_component;
use floway_json::{Json, ObjectExt as _, json, json_object};
use floway_protocols::common::{BufferedHttpBody, HttpRequestBody};
use floway_protocols::decision::DecisionProtocol;
use floway_upstream_runtime::OutboundHttpRequest;
use floway_upstream_runtime::error::OperationError;
use floway_upstream_runtime::ops::{
    Decision, OpenAIEmbeddings, OperationOk, ProtocolOp, Rerank, UpstreamCall, decode_response,
};
use floway_upstream_runtime::send::{Exchange, FramedBody, exchange};

use crate::models::RERANK_PROTOCOL;

/// `cloudflareRunModelPath`. Ids are paths, such as `@cf/openai/whisper`: with
/// their slashes encoded, Workers AI answers 400 (code 7000, "No route for that
/// URI").
pub fn run_model_path(model: &str) -> Result<String> {
    let segments: Vec<_> = model.split('/').filter(|segment| !segment.is_empty()).collect();
    if segments.is_empty() || segments.iter().any(|segment| matches!(*segment, "." | "..")) {
        bail!("Invalid Cloudflare Workers AI model id: {model}");
    }
    let encoded = segments
        .iter()
        .map(|segment| format!("/{}", encode_uri_component(segment).replace("%40", "@")));
    Ok(format!("/run{}", encoded.collect::<String>()))
}

/// The JSON of a body, whatever it says it is.
pub fn parsed(body: &BufferedHttpBody) -> Option<Json> {
    match body {
        BufferedHttpBody::Json(value) => Some(value.clone()),
        BufferedHttpBody::Text(text) => floway_json::parse(text).ok(),
        BufferedHttpBody::Bytes(_) | BufferedHttpBody::None => None,
    }
}

/// Sends `built` and decodes what `translate` makes of the answer. Refusals,
/// and answers it makes nothing of, are decoded as they are.
pub async fn ask<Op: ProtocolOp>(
    call: &UpstreamCall<Op>,
    built: Result<OutboundHttpRequest>,
    translate: impl FnOnce(&BufferedHttpBody) -> Option<Json>,
) -> Exchange<OperationOk<Op::Response>> {
    let outbound = match built {
        Ok(outbound) => outbound,
        Err(error) => return Exchange::undialed(OperationError::Internal(error)),
    };
    let sent = exchange(&call.services, &call.upstream, outbound).await;
    Exchange {
        outcome: sent.outcome.and_then(|mut response| {
            if response.head.is_success()
                && let FramedBody::Buffered(body) = &mut response.body
                && let Some(translated) = translate(body)
            {
                response.head.headers.set("content-type", "application/json");
                *body = BufferedHttpBody::Json(translated);
            }
            decode_response::<Op>(&call.request, &call.model, response)
        }),
        dial_started_at: sent.dial_started_at,
    }
}

/// EmbeddingGemma 2 takes OpenAI's request and answers as OpenAI does, but only
/// here: `/v1/embeddings` hands it another shape and gets HTTP 400, as of
/// 2026-12-30.
/// <https://developers.cloudflare.com/workers-ai/models/embeddinggemma-2/>
pub fn embeds_here(model: &str) -> bool {
    model.contains("/embeddinggemma-")
}

pub async fn embed(call: &UpstreamCall<OpenAIEmbeddings>) -> Exchange<OperationOk<Json>> {
    let build = || {
        let model = &call.model.upstream_model_id;
        let mut body = call.request.as_object().context("Expected a JSON object")?.clone();
        body.shift_remove("model");
        let body = HttpRequestBody::Json(body.into());
        Ok(super::json_request(&call.upstream, &run_model_path(model)?, body)?)
    };
    ask(call, build(), result).await
}

/// What the envelope holds.
fn result(body: &BufferedHttpBody) -> Option<Json> {
    parsed(body)?.get("result").cloned()
}

fn rerank_request(call: &UpstreamCall<Rerank>) -> Result<OutboundHttpRequest> {
    let model = &call.model.upstream_model_id;
    let request = call.request.serialize(RERANK_PROTOCOL, model)?;
    let documents = request.get("documents").and_then(Json::as_array);
    let contexts = documents.into_iter().flatten().map(|text| json!({ "text": text }));
    let body = json_object! {
        "query"?: request.get("query"),
        "contexts": contexts.collect::<Vec<_>>(),
        "top_k"?: request.get("top_n"),
    };
    let body = HttpRequestBody::Json(body.into());
    Ok(super::json_request(&call.upstream, &run_model_path(model)?, body)?)
}

/// `{ response: [{ id, score }] }` as Cohere's results.
fn rerank_results(body: &BufferedHttpBody) -> Option<Json> {
    let answer = parsed(body)?;
    let ranked = answer.get("result")?.get("response")?.as_array()?.iter();
    let results =
        ranked.map(|ranked| Some(json!({ "index": ranked.get("id")?, "relevance_score": ranked.get("score")? })));
    Some(json!({ "results": results.collect::<Option<Vec<_>>>()? }))
}

pub async fn rerank(call: &UpstreamCall<Rerank>) -> Exchange<OperationOk<<Rerank as ProtocolOp>::Response>> {
    ask(call, rerank_request(call), rerank_results).await
}

/// Clef speaks System One. In the body it goes by the last part of its id.
/// <https://developers.cloudflare.com/workers-ai/concepts/decision-models/>
fn decision_request(call: &UpstreamCall<Decision>) -> Result<OutboundHttpRequest> {
    let model = &call.model.upstream_model_id;
    let name = model.rsplit('/').next().unwrap_or(model);
    let mut body = call.request.serialize(DecisionProtocol::TypesafeSystemone, name)?;
    body.set("model", name);
    let body = HttpRequestBody::Json(body.into());
    Ok(super::json_request(&call.upstream, &run_model_path(model)?, body)?)
}

pub async fn decide(call: &UpstreamCall<Decision>) -> Exchange<OperationOk<<Decision as ProtocolOp>::Response>> {
    ask(call, decision_request(call), result).await
}
