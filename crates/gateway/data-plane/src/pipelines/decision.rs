//! The decision APIs of TypeSafe, OpenAI and Gemini. Port of
//! `pipelines/decision`.

use std::sync::Arc;

use anyhow::Error;
use floway_gateway_catalog::GatewayModelCandidate;
use floway_gateway_contracts::metrics::PerformanceOperation;
use floway_gateway_contracts::usage_metrics::TokenUsage;
use floway_gateway_runtime::DebugError;
use floway_http::HttpHeaders;
use floway_json::{Json, json, string};
use floway_protocols::common::media_type::MediaType;
use floway_protocols::common::{HttpRequestBody, OpenAIErrorExtra, split_inclusive_input_tokens};
use floway_protocols::decision::DecisionProtocol;
use floway_translate::decision::{
    DecisionRequest, DecisionResponse, parse_decision_request, parse_system_one_multipart_request,
};
use floway_upstream_runtime::OperationError;
use floway_upstream_runtime::ops::{Decision, OperationOk, OperationResult};
use floway_upstream_shared::endpoints::{ModelEndpoint, ModelKind};

use super::common::dialects::{compatible_candidates, rendered};
use super::common::errors::{panic_status, protocol_error, render_operation_error};
use super::common::gemini_errors::{gemini_rpc_error, render_gemini_host_error};
use super::common::openai_errors::{invalid_request, render_openai_host_error, wrap_api_error};
use super::common::{
    Attempted, CandidateErrors, HostError, InboundRequest, InboundResponse, Measured, Metered, Services, dispatch,
    json_response, resolve_candidates, run_failover,
};
use crate::shared::usage::token_usage;

/// `decisionErrorBody`. A Gemini client reads Floway's errors in Google's RPC
/// envelope. System One's own errors carry a `detail` body; Floway answers its
/// clients in the OpenAI envelope.
/// <https://docs.typesafe.ai/api/errors>
fn error_body(source: DecisionProtocol, status: u16, message: &str, code: Option<&str>) -> Json {
    if source == DecisionProtocol::GeminiDecisions {
        return gemini_rpc_error(status, message, code.map(|code| json!({ "code": code }))).1;
    }
    let extra = OpenAIErrorExtra {
        code: code.map(|code| Some(code.to_owned())),
        ..OpenAIErrorExtra::default()
    };
    invalid_request(message, extra)
}

/// `renderDecisionHostError`.
pub fn render_host_error(source: DecisionProtocol, error: HostError<'_>) -> InboundResponse {
    match (source, error) {
        (DecisionProtocol::GeminiDecisions, error) => render_gemini_host_error(error, panic_status),
        (DecisionProtocol::TypesafeSystemone, HostError::Panic(error)) => {
            let debug = DebugError::new(error);
            let body = json!({
                "error": json!({
                    "type": "internal_error",
                    "name": debug.name,
                    "message": debug.message,
                    "stack": debug.stack,
                    "cause"?: debug.cause,
                }),
            });
            json_response(panic_status(error), body)
        }
        (_, error) => render_openai_host_error(error),
    }
}

/// `decisionTokenUsage`. Output is free of charge and not recorded.
fn measure(response: &DecisionResponse) -> anyhow::Result<Vec<Measured>> {
    let usage = &response.usage;
    let Some(input) = usage.input_tokens else {
        return Ok(vec![Measured::default()]);
    };
    let split = split_inclusive_input_tokens(input, usage.cached_tokens, usage.cache_write_tokens)?;
    let used = token_usage(TokenUsage {
        input: Some(split.input),
        input_cache_read: Some(split.cache_read),
        input_cache_write: Some(split.cache_write),
        ..TokenUsage::default()
    });
    Ok(vec![used.into()])
}

fn target(candidate: &GatewayModelCandidate) -> anyhow::Result<DecisionProtocol> {
    Ok(candidate.model.require_decision_target()?.protocol)
}

/// `createTranslateDecisionStage` above the metered target.
async fn ask(
    services: &Services,
    headers: &Arc<HttpHeaders>,
    candidate: GatewayModelCandidate,
    request: DecisionRequest,
) -> OperationResult<Json> {
    let source = request.source;
    let refuse = |message: &str, code| protocol_error(400, error_body(source, 400, message, code));
    let unsupported = |operation: &str, kind: &str| {
        let message = format!("Upstream kind '{kind}' does not support operation '{operation}'.");
        refuse(&message, Some("model_not_supported"))
    };
    let exchange = dispatch::<Decision>(services, &candidate, headers, request, unsupported).await;
    let metered = Metered::new(services, &candidate, PerformanceOperation::Decision);
    let answer = metered.body(exchange, measure)?;
    if target(&candidate).map_err(OperationError::Internal)? == source {
        return Ok(OperationOk {
            head: answer.head,
            body: answer.body.raw.into(),
        });
    }
    // No question was answered, which a client of another API reads as an
    // error of its request.
    if let Some(blocked) = answer.body.blocked() {
        let message = format!("The upstream blocked the prompt under its input policy ({blocked}).");
        return Err(refuse(&message, None));
    }
    rendered(answer.head, answer.body.render(source))
}

async fn respond(services: &Services, headers: &Arc<HttpHeaders>, request: DecisionRequest) -> OperationResult<Json> {
    let source = request.source;
    let refuse = |status, message: &str| protocol_error(status, error_body(source, status, message, None));
    let candidates = resolve_candidates(
        services,
        request.model.clone(),
        ModelKind::Decision,
        |candidate| candidate.model.endpoints.has(ModelEndpoint::Decision) && candidate.model.decision_target.is_some(),
        CandidateErrors {
            missing: &|model| {
                let message = format!("Model {model} is not available on any configured upstream.");
                refuse(404, &message)
            },
            unsupported: &|model| refuse(400, &format!("Model {model} does not support decision.")),
        },
    )
    .await?;
    let incompatibility = |candidate: &GatewayModelCandidate| Ok(request.incompatibility(target(candidate)?));
    let refusal = |message: &str| refuse(400, message);
    let candidates = compatible_candidates(services, candidates, "decision", incompatibility, refusal)?;
    let attempt = |candidate| {
        let request = request.clone();
        async move { Attempted::from(ask(services, headers, candidate, request).await) }
    };
    run_failover(services, candidates, attempt).await
}

/// `createParseDecisionHttpStage`.
fn parse(source: DecisionProtocol, request: &InboundRequest) -> Result<DecisionRequest, String> {
    let content_type = request.headers.get("content-type").and_then(MediaType::parse);
    let takes_form = source == DecisionProtocol::TypesafeSystemone;
    let parsed = if takes_form && content_type.is_some_and(|media| media.is_multipart_form_data()) {
        let HttpRequestBody::Multipart(parts) = &request.body else {
            return Err("System One multipart/form-data request body is malformed".to_owned());
        };
        parse_system_one_multipart_request(parts)
    } else {
        let HttpRequestBody::Json(body) = &request.body else {
            return Err("Decision request body must be valid JSON".to_owned());
        };
        parse_decision_request(source, body)
    };
    parsed.map_err(|error| error.0)
}

/// `createDecisionRoute`.
pub async fn decision(
    source: DecisionProtocol,
    services: Services,
    request: InboundRequest,
) -> Result<InboundResponse, Error> {
    let parsed = match parse(source, &request) {
        Ok(parsed) => parsed,
        Err(message) => {
            if let Some(dump) = &services.dump {
                dump.gateway_error();
            }
            return Ok(json_response(400, error_body(source, 400, &message, None)));
        }
    };
    match respond(&services, &request.headers, parsed).await {
        Ok(ok) => Ok(InboundResponse::json(ok.head, ok.body)),
        Err(error) => {
            let wrap = |text: &str, status: u16| {
                if source != DecisionProtocol::GeminiDecisions {
                    return wrap_api_error(text, status);
                }
                let message = match string::trim(text) {
                    "" => format!("Upstream returned HTTP {status}"),
                    text => text.to_owned(),
                };
                gemini_rpc_error(status, &message, None).1
            };
            let (head, body) = render_operation_error(error, wrap)?;
            Ok(InboundResponse::json(head, body))
        }
    }
}
