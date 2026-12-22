//! Port of `openai-images`: image generation and edits.

mod edits_request;

use floway_json::{Json, SpilledTextError, json};

use crate::common::{
    Decoded, Frame, ProtocolStreamError, SseFrame, SseReadable, StreamDecoder, TargetFrame, TargetFrames,
    openai_error_payload_message,
};
pub use edits_request::{ImagesEditsRequest, ImagesEditsSource};

/// Generations and edits prefix their events differently (`image_generation.*`
/// and `image_edit.*`), so the suffix tells what an event is.
/// <https://developers.openai.com/api/reference/resources/images/methods/generate>
fn has_type_suffix(event: &Json, suffix: &str) -> bool {
    event
        .get("type")
        .and_then(Json::as_str)
        .is_some_and(|kind| kind.ends_with(suffix))
}

pub fn is_partial_image_event(event: &Json) -> bool {
    has_type_suffix(event, ".partial_image")
}

pub fn is_completed_event(event: &Json) -> bool {
    has_type_suffix(event, ".completed")
}

pub fn is_error_event(event: &Json) -> bool {
    event.get("type").and_then(Json::as_str) == Some("error") || openai_error_payload_message(event).is_some()
}

/// `decodeOpenAIImagesStream`.
#[derive(Debug, Default)]
pub struct ImagesDecoder;

const INCOMPLETE: ProtocolStreamError =
    ProtocolStreamError::Incomplete("Image backend stream ended without a completed image.");

impl StreamDecoder for ImagesDecoder {
    fn frame(&mut self, frame: &SseReadable) -> Result<Decoded, ProtocolStreamError> {
        match TargetFrames::new("OpenAI Images").read(frame)? {
            TargetFrame::Skip => Ok(Decoded::Skip),
            TargetFrame::Done => Err(INCOMPLETE),
            TargetFrame::Json(event) if is_error_event(&event) || is_completed_event(&event) => {
                Ok(Decoded::Last(event))
            }
            TargetFrame::Json(event) => Ok(Decoded::Event(event)),
        }
    }

    fn finish(&mut self) -> Result<(), ProtocolStreamError> {
        Err(INCOMPLETE)
    }
}

pub fn to_sse(frame: &Frame) -> Result<Option<SseFrame>, SpilledTextError> {
    let Frame::Event(event) = frame else { return Ok(None) };
    Ok(Some(SseFrame {
        event: event.get("type").and_then(Json::as_str).map(str::to_owned),
        data: event.stringify()?,
    }))
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ImagesStreamError {
    #[error("{0}")]
    Upstream(String),
    #[error("Image stream ended without a completed event.")]
    Incomplete,
}

/// A stream folded into the scalar response of
/// `POST /v1/images/generations` and `/v1/images/edits`.
#[derive(Debug, Default)]
pub struct ImagesAccumulator {
    completed: bool,
    created: Option<Json>,
    data: Vec<Json>,
    background: Option<Json>,
    output_format: Option<Json>,
    size: Option<Json>,
    quality: Option<Json>,
    usage: Option<Json>,
}

impl ImagesAccumulator {
    pub fn accept(&mut self, event: &Json) {
        if !is_completed_event(event) {
            return;
        }
        self.completed = true;
        let text = |key: &str| event.get(key).filter(|value| value.as_str().is_some()).cloned();
        if let Some(created) = event.get("created_at").filter(|created| created.as_number().is_some()) {
            self.created = Some(created.clone());
        }
        if let Some(image) = text("b64_json").filter(Json::is_truthy) {
            self.data.push(json!({ "b64_json": image }));
        }
        for (field, key) in [
            (&mut self.background, "background"),
            (&mut self.output_format, "output_format"),
            (&mut self.size, "size"),
            (&mut self.quality, "quality"),
        ] {
            if let Some(value) = text(key) {
                *field = Some(value);
            }
        }
        if let Some(usage) = event.get("usage").filter(|usage| usage.as_object().is_some()) {
            self.usage = Some(usage.clone());
        }
    }

    /// `None` before a completed event.
    pub fn result(&self) -> Option<Json> {
        self.completed.then(|| {
            json!({
                "created": self.created.clone().unwrap_or_else(|| 0.0.into()),
                "data": self.data.clone(),
                "background"?: self.background.as_ref(),
                "output_format"?: self.output_format.as_ref(),
                "size"?: self.size.as_ref(),
                "quality"?: self.quality.as_ref(),
                "usage"?: self.usage.as_ref(),
            })
        })
    }
}

pub fn collect_to_result<'f>(frames: impl IntoIterator<Item = &'f Frame>) -> Result<Json, ImagesStreamError> {
    let mut accumulator = ImagesAccumulator::default();
    for frame in frames {
        let Frame::Event(event) = frame else { continue };
        if is_error_event(event) {
            return Err(ImagesStreamError::Upstream(
                openai_error_payload_message(event).unwrap_or_else(|| "Image stream reported an error.".to_owned()),
            ));
        }
        accumulator.accept(event);
    }
    accumulator.result().ok_or(ImagesStreamError::Incomplete)
}
