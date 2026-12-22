//! Port of `pipelines/image/openai-images/generations`.

use std::sync::Arc;

use anyhow::Error;
use floway_gateway_catalog::GatewayModelCandidate;
use floway_gateway_contracts::metrics::PerformanceOperation;
use floway_http::HttpHeaders;
use floway_json::{Json, JsonObject};
use floway_translate::images::parse_generations;
use floway_upstream_runtime::OperationError;
use floway_upstream_runtime::ops::{FramedEvent, OpenAIImagesGenerations, OperationResult};
use floway_upstream_shared::endpoints::ModelEndpoint;

use super::{ImagesReply, call_gemini, candidates, response, unsupported_model, untranslatable, usage};
use crate::pipelines::chat::Attempt;
use crate::pipelines::common::openai_errors::{openai_unsupported_upstream, read_model_request};
use crate::pipelines::common::{
    Attempted, ClientReply, InboundRequest, InboundResponse, Metered, Services, dispatch, run_failover,
};

const OWN: ModelEndpoint = ModelEndpoint::OpenaiImagesGenerations;

/// `openaiImagesGenerationsTarget`.
pub async fn target(attempt: Attempt<'_>, payload: Json) -> OperationResult<ImagesReply> {
    let Attempt {
        services,
        candidate,
        headers,
    } = attempt;
    let exchange =
        dispatch::<OpenAIImagesGenerations>(services, candidate, headers, payload, openai_unsupported_upstream).await;
    let metered = Metered::new(services, candidate, PerformanceOperation::ImageGeneration);
    metered.reply(exchange, usage::measure, usage::Meter::default)
}

/// `routeOpenAIImagesGenerationsTargetStage`.
async fn ask(attempt: Attempt<'_>, payload: Json) -> Attempted<ImagesReply> {
    if attempt.candidate.model.endpoints.has(OWN) {
        return Attempted::from(target(attempt, payload).await);
    }
    match parse_generations(payload.as_object().unwrap_or(&JsonObject::new())) {
        Ok(request) => call_gemini(attempt, &request, &[]).await,
        Err(error) => Attempted::from(Err(untranslatable(error))),
    }
}

fn unsupported(model: &str) -> OperationError {
    unsupported_model(model, "/images/generations")
}

/// `openaiImagesGenerationsCore`.
pub async fn respond(
    services: &Services,
    headers: &Arc<HttpHeaders>,
    model: String,
    payload: Json,
) -> ClientReply<FramedEvent> {
    let streams = payload.get("stream").and_then(Json::as_bool) == Some(true);
    let candidates = candidates(services, model, OWN, unsupported).await?;
    let attempt = |candidate: GatewayModelCandidate| {
        let payload = payload.clone();
        async move {
            let attempt = Attempt {
                services,
                candidate: &candidate,
                headers,
            };
            ask(attempt, payload).await
        }
    };
    let response = run_failover(services, candidates, attempt).await;
    response::collected(services, response, streams).await
}

/// `openaiImagesGenerationsRoute`.
pub async fn openai_images_generations(services: Services, request: InboundRequest) -> Result<InboundResponse, Error> {
    let InboundRequest { headers, body, .. } = request;
    let (model, payload) = match read_model_request(&services, "OpenAI Images Generations", body) {
        Ok(read) => read,
        Err(refusal) => return Ok(refusal),
    };
    let reply = respond(&services, &headers, model, payload).await;
    response::encode(&services, reply)
}
