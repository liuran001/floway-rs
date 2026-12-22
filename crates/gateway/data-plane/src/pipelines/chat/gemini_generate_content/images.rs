//! Images for clients of Gemini from upstreams of OpenAI's image API. Port of
//! the image half of `route-target.ts` and of
//! `prepareOpenAIImagesEditsUploadFromInline`.

use bytes::Bytes;
use floway_gateway_contracts::dump::DumpTargetApi;
use floway_json::{Json, Text, decode_forgiving_base64, string};
use floway_protocols::common::{FileContent, Frame, UploadedFile};
use floway_protocols::gemini_generate_content::has_inline_input_images;
use floway_protocols::openai_images::{ImagesEditsRequest, ImagesEditsSource};
use floway_translate::images::{
    GeminiImageRequest, ImageEvents, ImageOperation, InlineImage, openai_error_to_gemini, parse_gemini_request,
    result_to_frames, to_openai_parameters,
};
use floway_translate::{InputError, TranslateError};
use floway_upstream_runtime::ops::{EventStream, FramedEvent, OperationOk, OperationResult, Reply};
use floway_upstream_runtime::{OperationError, ResponseHead};
use futures_util::future::try_join_all;
use futures_util::{StreamExt, stream};

use super::errors;
use crate::pipelines::chat::Attempt;
use crate::pipelines::common::gemini_errors::gemini_rpc_error;
use crate::pipelines::common::image_bytes::{EditFormat, sniff, sniff_base64};
use crate::pipelines::common::translation::{Bridge, translate_upstream_error};
use crate::pipelines::common::{Attempted, Services, TranslationRecord, transform};
use crate::pipelines::image::{edits_target, generations_target};

fn undecodable(error: impl std::fmt::Display) -> OperationError {
    errors::input_error(InputError {
        message: format!("Failed to decode input image: {error}"),
        param: Some("contents".to_owned()),
        code: Some("invalid_value".to_owned()),
    })
}

/// `resolvePromptSegments`.
async fn read_prompt(services: &Services, segments: Vec<Text>) -> Result<String, OperationError> {
    let mut prompt = String::new();
    for segment in segments {
        let text = read_text(services, segment).await?;
        let text = string::trim(&text);
        if !text.is_empty() {
            if !prompt.is_empty() {
                prompt.push_str("\n\n");
            }
            prompt.push_str(text);
        }
    }
    Ok(prompt)
}

async fn read_text(services: &Services, text: Text) -> Result<std::sync::Arc<str>, OperationError> {
    if let Text::Inline(text) = text {
        return Ok(text);
    }
    let read = services.read_files(move |files| floway_json::Unspiller::new(files).text(&text));
    read.await.map_err(|error| OperationError::Internal(error.into()))
}

/// `prepareOpenAIImagesEditsUploadFromInline`: the file of an image, in a
/// format that OpenAI edits.
async fn prepare_upload(services: &Services, image: InlineImage, index: usize) -> Result<UploadedFile, OperationError> {
    let InlineImage { mime_type, data } = image;
    let file = |format: EditFormat, content| UploadedFile {
        name: format!("image_{index}.{}", format.extension()),
        media_type: format.mime_type().to_owned(),
        content,
    };
    if let Text::Lazy(lazy) = &data
        && let Some(byte_length) = lazy.strict_binary_base64_decoded_byte_length()
    {
        let image = data.clone();
        let sniffed = services.read_files(move |files| sniff_base64(&image, files)).await;
        let sniffed = sniffed.map_err(OperationError::Internal)?;
        if let Some(format) = EditFormat::of_mime_type(sniffed.unwrap_or(&mime_type)) {
            let content = FileContent::LazyBase64 {
                text: data,
                byte_length,
            };
            return Ok(file(format, content));
        }
    }
    let text = read_text(services, data).await?;
    let bytes = Bytes::from(decode_forgiving_base64(&text).map_err(undecodable)?);
    if let Some(format) = EditFormat::of_mime_type(sniff(&bytes).unwrap_or(&mime_type)) {
        return Ok(file(format, FileContent::Bytes(bytes)));
    }
    let webp = services.environment.images.compress_to_webp(bytes, None).await;
    let webp = webp.map_err(undecodable)?;
    Ok(file(EditFormat::Webp, FileContent::Bytes(webp)))
}

/// `emptyScalarImageError`.
fn no_image(head: ResponseHead) -> OperationError {
    let (status, error) = gemini_rpc_error(502, "Image upstream response did not contain inline image data.", None);
    OperationError::Protocol {
        head: ResponseHead {
            status,
            headers: head.headers,
        },
        error,
    }
}

/// The events that come to one body of an upstream.
fn events_of_body(mut events: ImageEvents, frames: &[Frame]) -> Result<EventStream, OperationError> {
    let mut made = Vec::new();
    let mut translate = || -> Result<(), TranslateError> {
        for frame in frames {
            events.accept(frame, &mut made)?;
        }
        events.finish(&mut made)
    };
    translate().map_err(|error| OperationError::Internal(error.into()))?;
    let made = made.into_iter().filter_map(|frame| match frame {
        Frame::Event(event) => Some(Ok(event)),
        Frame::Done => None,
    });
    Ok(stream::iter(made.collect::<Vec<_>>()).boxed())
}

/// `executeImageResponseTranslation`.
fn translated(
    services: &Services,
    events: ImageEvents,
    operation: ImageOperation,
    target_api: DumpTargetApi,
    response: OperationResult<Reply<Json, FramedEvent>>,
) -> Attempted<EventStream> {
    let OperationOk { head, body } = match response {
        Ok(ok) => ok,
        Err(error) => return translate_upstream_error(error, target_api, openai_error_to_gemini, None),
    };
    let body = match body {
        Reply::Stream(framed) => {
            let target: EventStream = Box::pin(framed.map(|event| event.map(|event| event.event)));
            Ok(transform(target, Bridge::new(services, events)))
        }
        Reply::Body(body) => match result_to_frames(&body, operation) {
            Some(frames) => events_of_body(events, &frames),
            None => Err(no_image(head.clone())),
        },
    };
    Attempted {
        outcome: body.map(|body| OperationOk { head, body }),
        translation: Some(TranslationRecord {
            target_api,
            error: None,
        }),
    }
}

/// Has an upstream of OpenAI's image API answer.
pub async fn ask(attempt: Attempt<'_>, payload: &Json) -> Attempted<EventStream> {
    let services = attempt.services;
    let prepare = async {
        let parsed = parse_gemini_request(payload).map_err(|error| match error {
            TranslateError::Input(error) => errors::input_error(error),
            error => OperationError::Internal(error.into()),
        })?;
        let GeminiImageRequest {
            request,
            prompt_segments,
            input_images,
        } = parsed;
        let prompt = read_prompt(services, prompt_segments).await?;
        if prompt.is_empty() {
            return Err(errors::input_error(InputError {
                message: "Image generation requires a non-empty text prompt.".to_owned(),
                param: Some("contents".to_owned()),
                code: None,
            }));
        }
        let uploads = input_images.into_iter().enumerate();
        let uploads = uploads.map(|(index, image)| prepare_upload(services, image, index));
        let uploads = try_join_all(uploads).await?;
        Ok((to_openai_parameters(&request, &prompt), uploads))
    };
    let (parameters, uploads) = match prepare.await {
        Ok(prepared) => prepared,
        Err(error) => return Attempted::from(Err(error)),
    };
    let operation = match has_inline_input_images(payload) {
        true => ImageOperation::Edit,
        false => ImageOperation::Generate,
    };
    let (target_api, response) = match operation {
        ImageOperation::Generate => (
            DumpTargetApi::OpenAIImagesGenerations,
            generations_target(attempt, parameters.into()).await,
        ),
        ImageOperation::Edit => {
            let request = ImagesEditsRequest {
                images: uploads.into_iter().map(ImagesEditsSource::Upload).collect(),
                mask: None,
                parameters,
            };
            (DumpTargetApi::OpenAIImagesEdits, edits_target(attempt, request).await)
        }
    };
    let events = ImageEvents::to_gemini(&*attempt.candidate.model.id);
    translated(services, events, operation, target_api, response)
}
