//! Port of `gemini-generate-content`: the Gemini Developer API's REST wire
//! contract with Vertex AI's GenerateContent extensions.
//! <https://generativelanguage.googleapis.com/$discovery/rest?version=v1beta>
//! <https://github.com/googleapis/js-genai/blob/ca5690c0999f499f69bb69ea6187ef29d26ddfef/src/types.ts>

mod part;
mod reassemble;

use std::collections::BTreeMap;

use floway_json::{Json, SpilledTextError};

use crate::common::media_type::MediaType;
use crate::common::{
    BufferedHttpBody, Decoded, Frame, ProtocolStreamError, SseFrame, SseReadable, SseWritable, StreamDecoder,
    TargetFrame, TargetFrames,
};
pub use part::{PartError, PartKind, has_part_data, part_kind};
pub use reassemble::{GenerateContentAccumulator, GenerateContentStreamError, Parts, merge_logprobs_result};

/// The fields reassembly and affinity transport handle on typed paths. Both
/// use one definition, so an unknown upstream field stays an extra until
/// every stage handles it.
pub const RESULT_KEYS: &[&str] = &["candidates", "modelVersion", "responseId", "turnToken", "usageMetadata"];
pub const CANDIDATE_KEYS: &[&str] = &[
    "index",
    "content",
    "finishReason",
    "finishMessage",
    "safetyRatings",
    "logprobsResult",
];

/// Official Google GenAI SDKs treat a chunk as an error only when `error` is
/// an object; relays may emit `"error": null` beside ordinary candidates.
/// <https://github.com/googleapis/js-genai/blob/97eabfecdbaf7765eb15cf727253965044ae79ff/src/_api_client.ts#L1151-L1157>
/// <https://github.com/googleapis/go-genai/blob/ecccb17b76e7569a3e2fd2e9fc2e7cc5c689854d/api_client.go#L511-L519>
pub fn is_error_event(event: &Json) -> bool {
    event.get("error").is_some_and(|error| error.as_object().is_some())
}

/// The Google RPC error in an error response. `:streamGenerateContent` wraps
/// it in a list of one.
/// <https://ai.google.dev/api/generate-content#method:-models.streamgeneratecontent>
pub fn decode_error(body: &BufferedHttpBody) -> Option<&Json> {
    let BufferedHttpBody::Json(value) = body else {
        return None;
    };
    let value = match value.as_array() {
        Some([value]) => value,
        _ => value,
    };
    let error = value.get("error")?;
    let is_text = |key: &str| error.get(key).is_some_and(|value| value.as_str().is_some());
    let is_error = error.get("code").is_some_and(|code| code.as_number().is_some());
    (is_error && is_text("message") && is_text("status")).then_some(value)
}

pub fn wants_image_output(payload: &Json) -> bool {
    let modalities = payload
        .get("generationConfig")
        .and_then(|config| config.get("responseModalities")?.as_array());
    (modalities.unwrap_or_default().iter()).any(|modality| {
        modality
            .as_str()
            .is_some_and(|modality| modality.to_uppercase() == "IMAGE")
    })
}

pub fn has_inline_input_images(payload: &Json) -> bool {
    let list = |value: &Json, key: &str| value.get(key).and_then(Json::as_array).unwrap_or_default().to_vec();
    list(payload, "contents")
        .iter()
        .flat_map(|content| list(content, "parts"))
        .filter(|part| part.get("thought") != Some(&Json::Bool(true)))
        .filter_map(|part| MediaType::parse(part.get("inlineData")?.get("mimeType")?.as_str()?))
        .any(|media_type| media_type.is_image())
}

/// Whether the reason ends its candidate. Relays (e.g. New API) and Vertex
/// chunks can carry empty or unspecified reasons before the end.
/// <https://github.com/googleapis/googleapis/blob/e7513c828b8db536fa12fc5493d541f323aedf90/google/ai/generativelanguage/v1beta/generative_service.proto#L686-L762>
pub fn is_terminal_finish_reason(reason: Option<&Json>) -> bool {
    !matches!(
        reason.and_then(Json::as_str),
        None | Some("" | "FINISH_REASON_UNSPECIFIED")
    )
}

/// Whether `promptFeedback.blockReason` blocks. Protobuf's zero value
/// (`BLOCK_REASON_UNSPECIFIED` in the REST proto, `BLOCKED_REASON_UNSPECIFIED`
/// in `@google/genai`) and the empty string do not.
/// <https://github.com/googleapis/googleapis/blob/e7513c828b8db536fa12fc5493d541f323aedf90/google/ai/generativelanguage/v1beta/generative_service.proto#L596-L618>
/// <https://ai.google.dev/api/generate-content#BlockReason>
pub fn is_prompt_block_reason(reason: Option<&Json>) -> bool {
    !matches!(
        reason.and_then(Json::as_str),
        None | Some("" | "BLOCK_REASON_UNSPECIFIED" | "BLOCKED_REASON_UNSPECIFIED")
    )
}

/// Whether nothing follows the event, whatever its candidates say.
pub fn is_terminal_event(event: &Json) -> bool {
    let block_reason = event
        .get("promptFeedback")
        .and_then(|feedback| feedback.get("blockReason"));
    is_error_event(event) || is_prompt_block_reason(block_reason)
}

/// `decodeGeminiGenerateContentStream`.
///
/// `streamGenerateContent?alt=sse` closes without a `[DONE]` sentinel, so the
/// stream ends with its bytes, and [`CandidateCompletion`] tells whether the
/// upstream had finished. A stream that has produced events can still fail
/// with a bare JSON body, without SSE framing, which both official clients
/// treat as an error.
/// <https://github.com/googleapis/js-genai/blob/2cdb3b219eefced7fba83fa76474eea58d836d70/test/unit/api_client_test.ts#L136-L183>
/// <https://github.com/googleapis/go-genai/blob/1f7179b48142fffa8bc0fa6aa1a632633688b16a/api_client_test.go#L431-L439>
#[derive(Debug, Default)]
pub struct GenerateContentDecoder;

impl StreamDecoder for GenerateContentDecoder {
    fn frame(&mut self, frame: &SseReadable) -> Result<Decoded, ProtocolStreamError> {
        const FRAMES: TargetFrames = TargetFrames {
            raw_frames: true,
            ..TargetFrames::new("Gemini generateContent")
        };
        Ok(match FRAMES.read(frame)? {
            TargetFrame::Skip => Decoded::Skip,
            TargetFrame::Done => Decoded::End,
            TargetFrame::Json(event) if is_terminal_event(&event) => Decoded::Last(event),
            TargetFrame::Json(event) => Decoded::Event(event),
        })
    }

    fn finish(&mut self) -> Result<(), ProtocolStreamError> {
        Ok(())
    }
}

/// The frame for the client. A late error goes out bare, as Google sends it.
pub fn to_sse(frame: &Frame) -> Result<Option<SseWritable>, SpilledTextError> {
    let Frame::Event(event) = frame else { return Ok(None) };
    let data = event.stringify()?;
    Ok(Some(if is_error_event(event) {
        SseWritable::Raw(data)
    } else {
        SseWritable::Event(SseFrame::new(data))
    }))
}

/// The candidates of an event with their indices. Protobuf omits an index
/// whose value is zero.
/// <https://github.com/googleapis/googleapis/blob/e09e85d32ca349e1b205514a412817a7692595c6/google/ai/generativelanguage/v1beta/generative_service.proto>
pub fn candidates_of(event: &Json) -> impl Iterator<Item = (u64, &Json)> {
    let candidates = event.get("candidates").and_then(Json::as_array).unwrap_or_default();
    candidates
        .iter()
        .map(|candidate| (candidate.get("index").and_then(Json::as_index).unwrap_or(0), candidate))
}

/// Whether every candidate that appeared has finished. Their indices are
/// independent, and a later one may appear before an earlier one finishes.
/// <https://github.com/googleapis/googleapis/blob/e7513c828b8db536fa12fc5493d541f323aedf90/google/ai/generativelanguage/v1beta/generative_service.proto#L686-L762>
#[derive(Debug, Default)]
pub struct CandidateCompletion(BTreeMap<u64, bool>);

impl CandidateCompletion {
    pub fn observe(&mut self, event: &Json) {
        for (index, candidate) in candidates_of(event) {
            *self.0.entry(index).or_default() |= is_terminal_finish_reason(candidate.get("finishReason"));
        }
    }

    pub fn is_complete(&self) -> bool {
        !self.0.is_empty() && self.0.values().all(|finished| *finished)
    }
}

pub const MISSING_TERMINAL_MESSAGE: &str = "Gemini generateContent stream ended without a terminal event.";

pub fn collect_to_result<'f>(frames: impl IntoIterator<Item = &'f Frame>) -> Result<Json, GenerateContentStreamError> {
    let mut accumulator = GenerateContentAccumulator::default();
    let mut completion = CandidateCompletion::default();
    for frame in frames {
        let Frame::Event(event) = frame else { break };
        accumulator.accept(event)?;
        if is_terminal_event(event) {
            return Ok(accumulator.result());
        }
        completion.observe(event);
    }
    if !completion.is_complete() {
        return Err(GenerateContentStreamError::MissingTerminal);
    }
    Ok(accumulator.result())
}
