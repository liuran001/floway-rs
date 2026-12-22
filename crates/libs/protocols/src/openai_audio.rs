//! Port of `openai-audio`: OpenAI-compatible audio transcription. The wire
//! stays open so provider additions pass through, while the gateway looks
//! only for the terminal event.
//! <https://github.com/openai/openai-openapi/blob/db3e53198a66732cfe161339ea63bf36fc0137ad/openapi.yaml#L61780-L61924>

use floway_json::Json;

use crate::common::{
    Decoded, HttpMultipartPart, HttpRequestBody, PartValue, ProtocolStreamError, SseReadable, StreamDecoder,
    TargetFrame, TargetFrames, openai_error_payload_message,
};

pub fn is_transcription_done_event(event: &Json) -> bool {
    let text = |key: &str| event.get(key).and_then(Json::as_str);
    text("type") == Some("transcript.text.done") && text("text").is_some()
}

/// `decodeOpenAIAudioTranscriptionsStream`.
#[derive(Debug, Default)]
pub struct TranscriptionsDecoder;

const INCOMPLETE: ProtocolStreamError =
    ProtocolStreamError::Incomplete("OpenAI Transcriptions stream ended without a transcript.text.done event.");

impl StreamDecoder for TranscriptionsDecoder {
    fn frame(&mut self, frame: &SseReadable) -> Result<Decoded, ProtocolStreamError> {
        match TargetFrames::new("OpenAI Audio Transcriptions").read(frame)? {
            TargetFrame::Skip => Ok(Decoded::Skip),
            TargetFrame::Done => Err(INCOMPLETE),
            TargetFrame::Json(event) => {
                let last = openai_error_payload_message(&event).is_some() || is_transcription_done_event(&event);
                Ok(if last {
                    Decoded::Last(event)
                } else {
                    Decoded::Event(event)
                })
            }
        }
    }

    fn finish(&mut self) -> Result<(), ProtocolStreamError> {
        Err(INCOMPLETE)
    }
}

/// A buffered multipart form. Entries stay ordered and may repeat, as in
/// FormData.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptionRequest {
    pub entries: Vec<(String, PartValue)>,
}

impl TranscriptionRequest {
    /// The form for an upstream that reads the model from the `model` field,
    /// or, with `None`, for one that reads it from the path.
    pub fn serialize(&self, model: Option<&str>) -> HttpRequestBody {
        let entries = self.entries.iter().filter(|(name, _)| name != "model").cloned();
        let model = model.map(|model| ("model".to_owned(), PartValue::Text(model.to_owned())));
        HttpRequestBody::Multipart(
            entries
                .chain(model)
                .map(|(name, value)| HttpMultipartPart {
                    name,
                    value,
                    content_type: None,
                })
                .collect(),
        )
    }
}
