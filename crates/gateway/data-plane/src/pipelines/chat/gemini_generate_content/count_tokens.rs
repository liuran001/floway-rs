//! How many tokens a request has. Port of
//! `gemini-generate-content/count-tokens` and of
//! `geminiGenerateContentCountTokensTarget`.

use std::sync::Arc;

use anyhow::Result;
use floway_gateway_catalog::GatewayModelCandidate;
use floway_gateway_contracts::metrics::PerformanceOperation;
use floway_http::HttpHeaders;
use floway_json::{Json, ObjectExt, json, string};
use floway_upstream_runtime::OperationError;
use floway_upstream_runtime::ops::{GeminiGenerateContentCountTokens, OperationOk, OperationResult};
use floway_upstream_shared::endpoints::ModelKind;

use super::{affinity, errors, hosted_tools, parse_body, refuse, shape_request};
use crate::pipelines::chat::affinity::{compatibility_of, select_candidates};
use crate::pipelines::chat::count_tokens::{CountTokens, call_translated_count};
use crate::pipelines::chat::{Attempt, Protocol, pick_target};
use crate::pipelines::common::errors::render_operation_error;
use crate::pipelines::common::gemini_errors::gemini_rpc_error;
use crate::pipelines::common::{
    Attempted, CandidateErrors, InboundRequest, InboundResponse, Metered, Services, dispatch, resolve_candidates,
    run_failover,
};

const TARGETS: [Protocol; 2] = [Protocol::GeminiGenerateContent, Protocol::AnthropicMessages];

/// `geminiGenerateContentCountTokensTarget`.
pub async fn target(attempt: Attempt<'_>, mut payload: Json) -> OperationResult<Json> {
    let Attempt {
        services,
        candidate,
        headers,
    } = attempt;
    shape_request(&mut payload, candidate);
    let unsupported = errors::unsupported_upstream;
    let exchange = dispatch::<GeminiGenerateContentCountTokens>(services, candidate, headers, payload, unsupported);
    let metered = Metered::new(services, candidate, PerformanceOperation::Chat);
    metered.body(exchange.await, |_| Ok(Vec::new()))
}

/// `extractCountTokensPayload`. Google's API for developers has the request
/// within `generateContentRequest`, Vertex AI has its fields at the top.
fn request_of(mut body: Json) -> Json {
    if let Some(request) = body.get("generateContentRequest").filter(|it| it.as_object().is_some()) {
        body = request.clone();
    }
    if let Some(body) = body.as_object_mut() {
        body.shift_remove("model");
        if body.get("contents").and_then(Json::as_array).is_none() {
            body.set("contents", Vec::new());
        }
    }
    body
}

async fn respond(
    services: &Services,
    headers: Arc<HttpHeaders>,
    model: String,
    payload: Json,
) -> OperationResult<Json> {
    let errors = CandidateErrors {
        missing: &errors::missing_model,
        unsupported: &|model| errors::unsupported_model(model, "countTokens"),
    };
    let is_served = |candidate: &GatewayModelCandidate| pick_target(&TARGETS, candidate.model.endpoints).is_some();
    let candidates = resolve_candidates(services, model, ModelKind::Generation, is_served, errors).await?;
    let carriers = affinity::Carriers::read(&payload, &services.chat().affinity).map_err(OperationError::Internal)?;
    let candidates = select_candidates(candidates, &[], |candidate| carriers.rank(&payload, candidate));
    let candidates = candidates.map_err(|message| {
        if let Some(dump) = &services.dump {
            dump.gateway_error();
        }
        errors::routing_unavailable(&message)
    })?;
    let attempt = |candidate: GatewayModelCandidate| {
        let (headers, carriers) = (&headers, &carriers);
        let mut payload = payload.clone();
        async move {
            let attempt = Attempt {
                services,
                candidate: &candidate,
                headers,
            };
            if let Some(payload) = payload.as_object_mut() {
                carriers.project(payload, &compatibility_of(&candidate.upstream, &candidate.model));
            }
            let own = Protocol::GeminiGenerateContent;
            let target_protocol = pick_target(&TARGETS, candidate.model.endpoints).unwrap_or(own);
            if target_protocol == own {
                return Attempted::from(target(attempt, payload).await);
            }
            let payload = match hosted_tools::rewrite(attempt, target_protocol, payload) {
                Ok(payload) => payload,
                Err(error) => return Attempted::from(Err(error)),
            };
            let count = CountTokens {
                source: own,
                refuse: errors::input_error,
                invalid_response: |message| gemini_rpc_error(502, message, None).1,
                fallback: Some(|status, message| gemini_rpc_error(status, message, None).1),
                encode: |count| json!({ "totalTokens": count }),
            };
            call_translated_count(attempt, target_protocol, payload, count).await
        }
    };
    run_failover(services, candidates, attempt).await
}

fn wrap_error(text: &str, status: u16) -> Json {
    let message = match string::trim(text) {
        "" => "Upstream token counting request failed.",
        text => text,
    };
    gemini_rpc_error(status, message, None).1
}

pub async fn count_tokens(services: Services, model: String, request: InboundRequest) -> Result<InboundResponse> {
    let payload = match parse_body(request.body) {
        Ok(body) => request_of(body),
        Err(message) => return Ok(refuse(&services, 400, &message)),
    };
    let (head, body) = match respond(&services, request.headers, model, payload).await {
        Ok(OperationOk { head, body }) => (head, body),
        Err(error) => render_operation_error(error, wrap_error)?,
    };
    Ok(InboundResponse::json(head, body))
}
