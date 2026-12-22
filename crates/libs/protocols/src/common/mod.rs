//! What the protocols share: SSE framing, stream decoding, error bodies,
//! media types and field-preserving reassembly.

mod decode;
mod error;
mod extras;
mod image_data_url;
pub mod media_type;
mod openai_stream;
mod request_body;
mod service_tier;
mod sse;
mod usage;

pub use decode::{Decoded, ProtocolStreamError, StreamDecoder, TargetFrame, TargetFrames};
pub use error::{
    OpenAIErrorExtra, decode_openai_error, google_rpc_http_status_code, google_rpc_status_for_http_status,
    is_openai_error_body, openai_error_body,
};
pub use extras::Extras;
pub use image_data_url::{Base64ImageDataUrl, is_base64_image_data_url, parse_base64_image_data_url};
pub use openai_stream::{is_openai_usage_only_event_shape, openai_error_payload_message};
pub use request_body::{BufferedHttpBody, FileContent, HttpMultipartPart, HttpRequestBody, PartValue, UploadedFile};
pub use service_tier::{FAST_SERVICE_TIER, is_fast_service_tier};
pub use sse::{Frame, InvalidEventName, SseFrame, SseParser, SseReadable, SseWritable};
pub(crate) use usage::token_count;
pub use usage::{
    InputTokens, OutputTokens, TokenCountError, split_inclusive_input_tokens, split_inclusive_output_tokens,
};

use floway_json::Json;

/// What a template literal makes of a member an upstream may have left out.
pub(crate) fn interpolate(value: Option<&Json>) -> String {
    match value {
        None => "undefined".to_owned(),
        Some(Json::Text(_)) => value.and_then(Json::as_str).unwrap_or_default().to_owned(),
        Some(value) => value.stringify().unwrap_or_default(),
    }
}

/// A map key that JavaScript reads from an `index` member: the number, or
/// `None` for anything else, which sorts first.
pub(crate) type Index = Option<u64>;

pub(crate) fn index_of(value: &Json) -> Index {
    value.get("index").and_then(Json::as_index)
}
