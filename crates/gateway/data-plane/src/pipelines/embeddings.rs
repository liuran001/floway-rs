//! OpenAI's embeddings. Port of `pipelines/embeddings/openai-embeddings`.

use anyhow::Error;
use floway_gateway_contracts::metrics::PerformanceOperation;
use floway_gateway_contracts::usage_metrics::TokenUsage;
use floway_json::Json;
use floway_protocols::common::OpenAIErrorExtra;
use floway_upstream_runtime::OperationError;
use floway_upstream_runtime::ops::{OpenAIEmbeddings, OperationOk};
use floway_upstream_shared::endpoints::{ModelEndpoint, ModelKind};

use super::common::errors::render_operation_error;
use super::common::metering::Measured;
use super::common::openai_errors::{
    local_api_error, missing_model, openai_unsupported_upstream, read_model_request, wrap_api_error,
};
use super::common::{
    Attempted, CandidateErrors, InboundRequest, InboundResponse, Metered, Services, dispatch, resolve_candidates,
    run_failover,
};
use crate::shared::usage::{count, number, token_usage};

fn unsupported_model(model: &str) -> OperationError {
    let message = format!("Model {model} does not support the /embeddings endpoint.");
    local_api_error(400, &message, OpenAIErrorExtra::default())
}

fn measure(body: &Json) -> Measured {
    let tokens = number(body.get("usage").and_then(|usage| usage.get("prompt_tokens")));
    token_usage(TokenUsage {
        input: tokens.and_then(count),
        ..TokenUsage::default()
    })
    .into()
}

pub async fn openai_embeddings(services: Services, request: InboundRequest) -> Result<InboundResponse, Error> {
    let InboundRequest { headers, body, .. } = request;
    let (model, payload) = match read_model_request(&services, "OpenAI Embeddings", body) {
        Ok(read) => read,
        Err(refusal) => return Ok(refusal),
    };
    let candidates = resolve_candidates(
        &services,
        model,
        ModelKind::Embedding,
        |candidate| candidate.model.endpoints.has(ModelEndpoint::OpenaiEmbeddings),
        CandidateErrors {
            missing: &missing_model,
            unsupported: &unsupported_model,
        },
    );
    let response = match candidates.await {
        Ok(candidates) => {
            let attempt = |candidate| {
                let (services, headers, payload) = (&services, &headers, payload.clone());
                async move {
                    let exchange = dispatch::<OpenAIEmbeddings>(
                        services,
                        &candidate,
                        headers,
                        payload,
                        openai_unsupported_upstream,
                    )
                    .await;
                    let metered = Metered::new(services, &candidate, PerformanceOperation::Embeddings);
                    Attempted::from(metered.body(exchange, |body| Ok(vec![measure(body)])))
                }
            };
            run_failover(&services, candidates, attempt).await
        }
        Err(error) => Err(error),
    };
    match response {
        Ok(OperationOk { head, body }) => Ok(InboundResponse::json(head, body)),
        Err(error) => {
            let (head, body) = render_operation_error(error, wrap_api_error)?;
            Ok(InboundResponse::json(head, body))
        }
    }
}
