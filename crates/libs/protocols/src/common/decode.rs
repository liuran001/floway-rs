//! From SSE frames to a protocol's events. Port of `common/decode-stream.ts`.
//!
//! Decoders are state machines without I/O. Their driver feeds them frames,
//! and reports transport failures and cancellation itself. It also has the
//! frame an event came in, which image and audio streams pass on unchanged.

use floway_json::{Json, ParseError, parse, string};

use super::sse::SseReadable;

/// Why an upstream's stream is not one of its protocol.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProtocolStreamError {
    #[error("{message}")]
    Parse {
        message: String,
        raw: String,
        source: Option<ParseError>,
    },
    #[error("{0}")]
    Incomplete(&'static str),
}

/// What a decoder makes of one SSE frame.
#[derive(Debug, Clone, PartialEq)]
pub enum Decoded {
    /// The frame carries nothing.
    Skip,
    Event(Json),
    /// An event after which the stream is over.
    Last(Json),
    /// The events that end the stream, more than the frame had.
    Rest(Vec<Json>),
    /// The stream is over.
    End,
}

pub trait StreamDecoder {
    fn frame(&mut self, frame: &SseReadable) -> Result<Decoded, ProtocolStreamError>;

    /// The upstream closed its stream before the decoder saw its end.
    fn finish(&mut self) -> Result<(), ProtocolStreamError>;
}

/// A frame's payload before a protocol looks into it.
#[derive(Debug, Clone, PartialEq)]
pub enum TargetFrame {
    Skip,
    Done,
    Json(Json),
}

/// `decodeTargetStreamFrames`.
#[derive(Debug, Clone, Copy)]
pub struct TargetFrames {
    pub protocol: &'static str,
    /// Names frames without an `event` field in errors.
    pub default_event_name: Option<&'static str>,
    /// Whether the protocol expects payloads without SSE framing.
    pub raw_frames: bool,
}

impl TargetFrames {
    pub const fn new(protocol: &'static str) -> Self {
        Self {
            protocol,
            default_event_name: None,
            raw_frames: false,
        }
    }

    pub fn read(&self, frame: &SseReadable) -> Result<TargetFrame, ProtocolStreamError> {
        let (event, data) = match frame {
            SseReadable::Event(frame) => (frame.event.as_deref(), &frame.data),
            SseReadable::Raw(_) if !self.raw_frames => return Ok(TargetFrame::Skip),
            SseReadable::Raw(data) => (None, data),
        };
        let data = string::trim(data);
        if data.is_empty() {
            return Ok(TargetFrame::Skip);
        }
        if data == "[DONE]" {
            return Ok(TargetFrame::Done);
        }
        let malformed = |what: &str, source| {
            let context = match event.or(self.default_event_name) {
                Some(name) if !name.is_empty() => format!(" for event \"{name}\""),
                _ => String::new(),
            };
            ProtocolStreamError::Parse {
                message: format!("Malformed upstream {} SSE JSON{context}: {what}", self.protocol),
                raw: data.to_owned(),
                source,
            }
        };
        match parse(data) {
            Ok(value @ Json::Object(_)) => Ok(TargetFrame::Json(value)),
            Ok(_) => Err(malformed("expected JSON object", None)),
            Err(error) => Err(malformed(data, Some(error))),
        }
    }
}
