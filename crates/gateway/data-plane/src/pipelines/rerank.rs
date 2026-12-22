//! The rerank APIs of Cohere, Jina and Voyage. Port of `pipelines/rerank`.

use std::sync::Arc;

use anyhow::Error;
use floway_gateway_catalog::GatewayModelCandidate;
use floway_gateway_contracts::metrics::PerformanceOperation;
use floway_gateway_contracts::usage_metrics::UsageQuantities;
use floway_gateway_runtime::DebugError;
use floway_http::HttpHeaders;
use floway_json::{Json, JsonNumber, json, string};
use floway_pricing::{BillingMetric, parse_decimal_string};
use floway_protocols::common::HttpRequestBody;
use floway_protocols::rerank::RerankProtocol;
use floway_translate::rerank::{RerankRequest, RerankResponse, parse_rerank_request};
use floway_upstream_runtime::OperationError;
use floway_upstream_runtime::ops::{OperationResult, Rerank};
use floway_upstream_shared::endpoints::{ModelEndpoint, ModelKind};

use super::common::dialects::{compatible_candidates, rendered};
use super::common::errors::{panic_status, protocol_error, render_operation_error};
use super::common::{
    Attempted, CandidateErrors, HostError, InboundRequest, InboundResponse, Measured, Metered, Services, dispatch,
    json_response, resolve_candidates, run_failover,
};

/// `rerankProtocolErrorBody`.
fn error_body(source: RerankProtocol, message: &str, extension: Option<Json>) -> Json {
    let field = match source {
        RerankProtocol::CohereV1 | RerankProtocol::CohereV2 => "message",
        _ => "detail",
    };
    let mut body = floway_json::JsonObject::from_iter([(field.to_owned(), Json::from(message))]);
    if let Some(extension) = extension {
        body.insert("provider_specific_fields".to_owned(), extension);
    }
    body.into()
}

/// `renderRerankHostError`.
pub fn render_host_error(source: RerankProtocol, error: HostError<'_>) -> InboundResponse {
    match error {
        HostError::Panic(error) => {
            let debug = DebugError::new(error);
            let details = json!({
                "type": "internal_error",
                "name": debug.name,
                "stack": debug.stack,
                "cause"?: debug.cause,
            });
            json_response(panic_status(error), error_body(source, &debug.message, Some(details)))
        }
        HostError::Unauthorized(failure) => json_response(401, error_body(source, failure.message, None)),
    }
}

fn quantity(count: f64) -> anyhow::Result<String> {
    let count = JsonNumber::Float(count).to_string();
    Ok(parse_decimal_string(&count, "decimal")?)
}

fn measure(response: &RerankResponse) -> anyhow::Result<Vec<Measured>> {
    let mut quantities = UsageQuantities::new();
    if let Some(searches) = response.search_units {
        quantities.insert(BillingMetric::RerankSearches, quantity(searches)?);
    }
    if let Some(tokens) = response.total_tokens {
        quantities.insert(BillingMetric::InputTokens, quantity(tokens)?);
    }
    Ok(vec![Measured {
        quantities,
        service_tier: None,
    }])
}

fn target(candidate: &GatewayModelCandidate) -> anyhow::Result<RerankProtocol> {
    Ok(candidate.model.require_rerank_target()?.protocol)
}

/// `createTranslateRerankStage` above the metered target.
async fn ask(
    services: &Services,
    headers: &Arc<HttpHeaders>,
    candidate: GatewayModelCandidate,
    request: RerankRequest,
) -> OperationResult<Json> {
    let source = request.source;
    let unsupported = |operation: &str, kind: &str| {
        let message = format!("Upstream kind '{kind}' does not support operation '{operation}'.");
        protocol_error(400, error_body(source, &message, None))
    };
    let exchange = dispatch::<Rerank>(services, &candidate, headers, request.clone(), unsupported).await;
    let metered = Metered::new(services, &candidate, PerformanceOperation::Rerank);
    let answer = metered.body(exchange, measure)?;
    rendered(
        answer.head,
        answer
            .body
            .render(target(&candidate).map_err(OperationError::Internal)?, &request),
    )
}

async fn respond(services: &Services, headers: &Arc<HttpHeaders>, request: RerankRequest) -> OperationResult<Json> {
    let source = request.source;
    let refuse = |status: u16, message: &str| protocol_error(status, error_body(source, message, None));
    let candidates = resolve_candidates(
        services,
        request.model.clone(),
        ModelKind::Rerank,
        |candidate| candidate.model.endpoints.has(ModelEndpoint::Rerank) && candidate.model.rerank_target.is_some(),
        CandidateErrors {
            missing: &|model| {
                let message = format!("Model {model} is not available on any configured upstream.");
                refuse(404, &message)
            },
            unsupported: &|model| refuse(400, &format!("Model {model} does not support rerank.")),
        },
    )
    .await?;
    let incompatibility = |candidate: &GatewayModelCandidate| {
        let reason = request.incompatibility(target(candidate)?);
        Ok(reason.map(str::to_owned))
    };
    let refusal = |message: &str| refuse(400, message);
    let candidates = compatible_candidates(services, candidates, "rerank", incompatibility, refusal)?;
    let attempt = |candidate| {
        let request = request.clone();
        async move { Attempted::from(ask(services, headers, candidate, request).await) }
    };
    run_failover(services, candidates, attempt).await
}

/// `createRerankRoute`.
pub async fn rerank(
    source: RerankProtocol,
    services: Services,
    request: InboundRequest,
) -> Result<InboundResponse, Error> {
    let parsed = match &request.body {
        HttpRequestBody::Json(body) => parse_rerank_request(source, body).map_err(|error| error.0),
        _ => Err("Rerank request body must be valid JSON".to_owned()),
    };
    let parsed = match parsed {
        Ok(parsed) => parsed,
        Err(message) => {
            if let Some(dump) = &services.dump {
                dump.gateway_error();
            }
            return Ok(json_response(400, error_body(source, &message, None)));
        }
    };
    match respond(&services, &request.headers, parsed).await {
        Ok(ok) => Ok(InboundResponse::json(ok.head, ok.body)),
        Err(error) => {
            let wrap = |text: &str, status: u16| {
                let message = match string::trim(text) {
                    "" => format!("Upstream returned HTTP {status}"),
                    _ => text.to_owned(),
                };
                error_body(source, &message, None)
            };
            let (head, body) = render_operation_error(error, wrap)?;
            Ok(InboundResponse::json(head, body))
        }
    }
}
