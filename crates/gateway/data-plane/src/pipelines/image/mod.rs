//! OpenAI's image generation and edits. Port of `pipelines/image`.
//!
//! Upstreams answer them in their own protocol or with a Gemini model that
//! makes images.

mod edits;
mod generations;
mod response;
mod sources;
mod usage;

use floway_gateway_catalog::GatewayModelCandidate;
use floway_gateway_contracts::dump::DumpTargetApi;
use floway_json::Json;
use floway_protocols::common::{Frame, OpenAIErrorExtra, SseReadable};
use floway_protocols::openai_images::to_sse;
use floway_translate::images::{
    ImageEvents, InlineImage, OpenAiImageRequest, gemini_error_to_openai, to_gemini_payload,
};
use floway_translate::{InputError, TranslateError};
use floway_upstream_runtime::OperationError;
use floway_upstream_runtime::ops::{FramedEvent, OperationOk, Reply};
use floway_upstream_shared::endpoints::{ModelEndpoint, ModelKind};
use futures_util::StreamExt;

pub use self::edits::{openai_images_edits, respond as edit_images, target as edits_target};
pub use self::generations::{openai_images_generations, respond as generate_images, target as generations_target};
use super::chat::{Attempt, gemini_generate_content};
use super::common::openai_errors::local_api_error;
use super::common::translation::{Bridge, translate_upstream_error};
use super::common::{Attempted, CandidateErrors, Services, TranslationRecord, resolve_candidates, transform};

type ImagesReply = Reply<Json, FramedEvent>;

fn coded_error(status: u16, message: &str, code: &str) -> OperationError {
    let extra = OpenAIErrorExtra {
        code: Some(Some(code.to_owned())),
        ..OpenAIErrorExtra::default()
    };
    local_api_error(status, message, extra)
}

fn missing_model(model: &str) -> OperationError {
    let message = format!("Model {model} is not available on any configured upstream.");
    coded_error(404, &message, "model_not_found")
}

fn unsupported_model(model: &str, path: &str) -> OperationError {
    let message = format!("Model {model} does not support the {path} endpoint.");
    coded_error(400, &message, "model_not_supported")
}

/// `renderOpenAIInputError`.
fn input_error(error: InputError) -> OperationError {
    let extra = OpenAIErrorExtra {
        param: error.param,
        code: error.code.map(Some),
    };
    local_api_error(400, &error.message, extra)
}

fn untranslatable(error: TranslateError) -> OperationError {
    match error {
        TranslateError::Input(error) => input_error(error),
        error => OperationError::Internal(error.into()),
    }
}

/// `imageTargetPicker.canServe`. A Gemini model has to say that it makes
/// images.
async fn candidates(
    services: &Services,
    model: String,
    own: ModelEndpoint,
    unsupported: fn(&str) -> OperationError,
) -> Result<Vec<GatewayModelCandidate>, OperationError> {
    let can_serve = move |candidate: &GatewayModelCandidate| {
        let model = &candidate.model;
        let translates = model.endpoints.has(ModelEndpoint::GeminiGenerateContent) && model.supports_image_output();
        model.endpoints.has(own) || translates
    };
    let errors = CandidateErrors {
        missing: &missing_model,
        unsupported: &unsupported,
    };
    resolve_candidates(services, model, ModelKind::Generation, can_serve, errors).await
}

fn framed(event: Json) -> FramedEvent {
    let frame = Frame::Event(event);
    let sse = to_sse(&frame).expect("an image event holds no spilled text");
    let Frame::Event(event) = frame else { unreachable!() };
    FramedEvent {
        frame: SseReadable::Event(sse.expect("an event has a frame")),
        event,
    }
}

/// `dispatchImageTripViaGemini`: has a Gemini model make the images.
async fn call_gemini(
    attempt: Attempt<'_>,
    request: &OpenAiImageRequest,
    images: &[InlineImage],
) -> Attempted<ImagesReply> {
    const TARGET_API: DumpTargetApi = DumpTargetApi::GeminiGenerateContent;
    let services = attempt.services;
    let payload = match to_gemini_payload(request, images) {
        Ok(payload) => payload,
        Err(error) => return Attempted::from(Err(untranslatable(error))),
    };
    match gemini_generate_content::target(attempt, payload).await {
        Ok(OperationOk { head, body }) => {
            let events = ImageEvents::to_openai(request, services.repo().now_ms() / 1000);
            let events = transform(body, Bridge::new(services, events));
            Attempted {
                outcome: Ok(OperationOk {
                    head,
                    body: Reply::Stream(Box::pin(events.map(|event| event.map(framed)))),
                }),
                translation: Some(TranslationRecord {
                    target_api: TARGET_API,
                    error: None,
                }),
            }
        }
        Err(error) => translate_upstream_error(error, TARGET_API, gemini_error_to_openai, None),
    }
}
