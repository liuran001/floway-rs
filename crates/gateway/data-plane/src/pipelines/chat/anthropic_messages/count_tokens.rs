//! How many tokens a request has. Port of `anthropic-messages/count-tokens`
//! and of `anthropicMessagesCountTokensTarget`.

use std::sync::Arc;

use anyhow::Result;
use floway_gateway_contracts::metrics::PerformanceOperation;
use floway_http::HttpHeaders;
use floway_json::{Json, json};
use floway_upstream_runtime::OperationError;
use floway_upstream_runtime::ops::{AnthropicMessagesCountTokens, MessagesRequest, OperationOk, OperationResult};

use super::{Parsed, affinity, errors, finish_request, parse, shape, sticky, web_search};
use crate::pipelines::chat::affinity::compatibility_of;
use crate::pipelines::chat::count_tokens::{CountTokens, call_translated_count};
use crate::pipelines::chat::{Attempt, Protocol, affine_candidates, pick_target};
use crate::pipelines::common::errors::render_operation_error;
use crate::pipelines::common::{
    Attempted, CandidateErrors, InboundRequest, InboundResponse, Metered, Services, dispatch, run_failover,
};

const TARGETS: [Protocol; 2] = [Protocol::AnthropicMessages, Protocol::GeminiGenerateContent];

/// `anthropicMessagesCountTokensTarget`.
pub async fn target(attempt: Attempt<'_>, mut request: MessagesRequest) -> OperationResult<Json> {
    let Attempt {
        services,
        candidate,
        headers,
    } = attempt;
    finish_request(attempt, &mut request);
    let exchange =
        dispatch::<AnthropicMessagesCountTokens>(services, candidate, headers, request, errors::unsupported_upstream);
    let metered = Metered::new(services, candidate, PerformanceOperation::Chat);
    metered.body(exchange.await, |_| Ok(Vec::new()))
}

async fn respond(
    services: &Services,
    headers: Arc<HttpHeaders>,
    model: String,
    request: MessagesRequest,
) -> OperationResult<Json> {
    let affinity = &services.chat().affinity;
    let carriers = affinity::Carriers::read(&request.payload, affinity).map_err(OperationError::Internal)?;
    let errors = CandidateErrors {
        missing: &errors::missing_model,
        unsupported: &|model| errors::unsupported_model(model, "/messages/count_tokens"),
    };
    let rank = |candidate: &_| carriers.rank(&request.payload, candidate);
    let mut candidates = affine_candidates(
        services,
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
    let attempt = |candidate| {
        let (headers, carriers) = (&headers, &carriers);
        let mut request = request.clone();
        async move {
            let attempt = Attempt {
                services,
                candidate: &candidate,
                headers,
            };
            let own = Protocol::AnthropicMessages;
            let target_protocol = pick_target(&TARGETS, candidate.model.endpoints).unwrap_or(own);
            if let Some(payload) = request.payload.as_object_mut() {
                carriers.project(payload, &compatibility_of(&candidate.upstream, &candidate.model));
                if web_search::runs_for(target_protocol, &candidate)
                    && let Err(error) = web_search::prepare_count(payload)
                {
                    return Attempted::from(Err(error));
                }
                shape::strip_billing_attribution(payload, &mut request.anthropic_beta, &candidate.model.options);
            }
            if target_protocol == own {
                return Attempted::from(target(attempt, request).await);
            }
            let count = CountTokens {
                source: own,
                refuse: errors::input_error,
                invalid_response: |message| errors::error_body("api_error", message, None),
                fallback: None,
                encode: |count| json!({ "input_tokens": count }),
            };
            call_translated_count(attempt, target_protocol, request.payload, count).await
        }
    };
    run_failover(services, candidates, attempt).await
}

pub async fn anthropic_messages_count_tokens(services: Services, request: InboundRequest) -> Result<InboundResponse> {
    let Parsed {
        model,
        headers,
        request,
    } = match parse(&services, request) {
        Ok(parsed) => parsed,
        Err(refusal) => return Ok(refusal),
    };
    let response = respond(&services, headers, model, request).await;
    let (head, body) = match response {
        Ok(OperationOk { head, body }) => (head, body),
        Err(error) => render_operation_error(error, errors::wrap_error)?,
    };
    Ok(InboundResponse::json(head, body))
}
