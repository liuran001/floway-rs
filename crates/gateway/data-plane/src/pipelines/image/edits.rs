//! Port of `pipelines/image/openai-images/edits`.

use std::sync::Arc;

use anyhow::Error;
use floway_gateway_catalog::GatewayModelCandidate;
use floway_gateway_contracts::metrics::PerformanceOperation;
use floway_http::HttpHeaders;
use floway_json::{Json, JsonObject, ObjectExt, string};
use floway_protocols::common::media_type::MediaType;
use floway_protocols::common::{HttpMultipartPart, HttpRequestBody, PartValue, is_base64_image_data_url};
use floway_protocols::openai_images::{ImagesEditsRequest, ImagesEditsSource};
use floway_translate::images::parse_edits_for_gemini;
use floway_upstream_runtime::OperationError;
use floway_upstream_runtime::ops::{FramedEvent, OpenAIImagesEdits, OperationResult};
use floway_upstream_shared::endpoints::ModelEndpoint;

use super::sources::inline_images;
use super::{ImagesReply, call_gemini, candidates, response, unsupported_model, untranslatable, usage};
use crate::pipelines::chat::Attempt;
use crate::pipelines::common::openai_errors::{openai_unsupported_upstream, refuse};
use crate::pipelines::common::{
    Attempted, ClientReply, InboundRequest, InboundResponse, Metered, Services, dispatch, run_failover, take_model,
};

const OWN: ModelEndpoint = ModelEndpoint::OpenaiImagesEdits;

/// `openaiImagesEditsTarget`.
pub async fn target(attempt: Attempt<'_>, request: ImagesEditsRequest) -> OperationResult<ImagesReply> {
    let Attempt {
        services,
        candidate,
        headers,
    } = attempt;
    let exchange =
        dispatch::<OpenAIImagesEdits>(services, candidate, headers, request, openai_unsupported_upstream).await;
    let metered = Metered::new(services, candidate, PerformanceOperation::ImageEdit);
    metered.reply(exchange, usage::measure, usage::Meter::default)
}

/// `routeOpenAIImagesEditsTargetStage`.
async fn ask(attempt: Attempt<'_>, request: ImagesEditsRequest) -> Attempted<ImagesReply> {
    if attempt.candidate.model.endpoints.has(OWN) {
        return Attempted::from(target(attempt, request).await);
    }
    // What Gemini cannot do is refused before any image is fetched.
    let parsed = match parse_edits_for_gemini(&request) {
        Ok(parsed) => parsed,
        Err(error) => return Attempted::from(Err(untranslatable(error))),
    };
    match inline_images(attempt.services, &request.images).await {
        Ok(images) => call_gemini(attempt, &parsed, &images).await,
        Err(error) => Attempted::from(Err(error)),
    }
}

fn unsupported(model: &str) -> OperationError {
    unsupported_model(model, "/images/edits")
}

/// `editWantsStream`. In a form everything is text.
fn wants_stream(stream: Option<&Json>) -> bool {
    match stream {
        Some(Json::Bool(stream)) => *stream,
        Some(stream) => {
            let is_true = |text: &str| string::trim(text).eq_ignore_ascii_case("true");
            stream.as_str().is_some_and(is_true)
        }
        None => false,
    }
}

/// `openaiImagesEditsCore`.
pub async fn respond(
    services: &Services,
    headers: &Arc<HttpHeaders>,
    model: String,
    request: ImagesEditsRequest,
) -> ClientReply<FramedEvent> {
    let streams = wants_stream(request.parameters.get("stream"));
    let candidates = candidates(services, model, OWN, unsupported).await?;
    let attempt = |candidate: GatewayModelCandidate| {
        let request = request.clone();
        async move {
            let attempt = Attempt {
                services,
                candidate: &candidate,
                headers,
            };
            ask(attempt, request).await
        }
    };
    let response = run_failover(services, candidates, attempt).await;
    response::collected(services, response, streams).await
}

/// `openaiImageEditSource`.
fn read_source(value: &Json, path: &str) -> Result<ImagesEditsSource, String> {
    let Some(reference) = value.as_object() else {
        return Err(format!("OpenAI Images Edits {path} must be an object."));
    };
    match (reference.get("image_url"), reference.get("file_id")) {
        (Some(Json::Text(url)), None) => Ok(if is_base64_image_data_url(url) {
            ImagesEditsSource::Inline(reference.clone())
        } else {
            ImagesEditsSource::Reference(reference.clone())
        }),
        (None, Some(Json::Text(_))) => Ok(ImagesEditsSource::Reference(reference.clone())),
        _ => Err(format!(
            "OpenAI Images Edits {path} must contain exactly one string field: image_url or file_id."
        )),
    }
}

fn invalid_body(what: &str) -> String {
    format!("OpenAI Images Edits request body must {what}.")
}

/// `parseJsonOpenAIImagesEdit`.
fn parse_json(body: HttpRequestBody) -> Result<(String, ImagesEditsRequest), String> {
    let HttpRequestBody::Json(mut body) = body else {
        return Err(invalid_body("be valid JSON"));
    };
    let Some(parameters) = body.as_object_mut() else {
        return Err(invalid_body("be an object"));
    };
    let model = take_model(parameters).ok_or_else(|| invalid_body("include a model string"))?;
    let images = parameters.shift_remove("images");
    let Some(images) = images.as_ref().and_then(Json::as_array) else {
        return Err(invalid_body("include an images array"));
    };
    let images = images.iter().enumerate();
    let images = images.map(|(index, image)| read_source(image, &format!("images[{index}]")));
    let images = images.collect::<Result<_, _>>()?;
    let mask = parameters.shift_remove("mask");
    let request = ImagesEditsRequest {
        images,
        mask: mask.map(|mask| read_source(&mask, "mask")).transpose()?,
        parameters: std::mem::take(parameters),
    };
    Ok((model, request))
}

/// `parseMultipartOpenAIImagesEdit`.
fn parse_multipart(body: HttpRequestBody) -> Result<(String, ImagesEditsRequest), String> {
    let HttpRequestBody::Multipart(parts) = body else {
        return Err(invalid_body("be valid multipart/form-data"));
    };
    let model = match parts.iter().find(|part| part.name == "model").map(|part| &part.value) {
        Some(PartValue::Text(model)) if !model.is_empty() => model.clone(),
        _ => return Err(invalid_body("include a model field")),
    };
    let mut request = ImagesEditsRequest {
        images: Vec::new(),
        mask: None,
        parameters: JsonObject::new(),
    };
    for HttpMultipartPart { name, value, .. } in parts {
        match (name.as_str(), value) {
            ("model", _) => {}
            ("image" | "image[]", PartValue::File(file)) => request.images.push(ImagesEditsSource::Upload(file)),
            ("image" | "image[]", PartValue::Text(_)) => {
                return Err(format!("OpenAI Images Edits {name} fields must be files."));
            }
            ("mask", PartValue::File(file)) => request.mask = Some(ImagesEditsSource::Upload(file)),
            ("mask", PartValue::Text(_)) => return Err("OpenAI Images Edits mask field must be a file.".to_owned()),
            (_, PartValue::Text(value)) => {
                request.parameters.set(&name, value);
            }
            (_, PartValue::File(_)) => return Err(format!("OpenAI Images Edits {name} field must be text.")),
        }
    }
    Ok((model, request))
}

/// `openaiImagesEditsRoute`.
pub async fn openai_images_edits(services: Services, request: InboundRequest) -> Result<InboundResponse, Error> {
    let InboundRequest { headers, body, .. } = request;
    let parsed = match headers.get("content-type").and_then(MediaType::parse) {
        Some(media) if media.is_json() => parse_json(body),
        Some(media) if media.is_multipart_form_data() => parse_multipart(body),
        _ => Err(invalid_body("use application/json or multipart/form-data")),
    };
    let (model, request) = match parsed {
        Ok(parsed) => parsed,
        Err(message) => return Ok(refuse(&services, &message)),
    };
    let reply = respond(&services, &headers, model, request).await;
    response::encode(&services, reply)
}
