//! Lets a client of one protocol talk to an upstream of another. Port of
//! `libs/translate`.
//!
//! A request is read into the intermediate representation (`ir`) of the source
//! protocol and written from it in the target's, and the response goes the
//! other way. So each of the four protocols is ported once as either, and any
//! two compose.

mod compose;
pub mod decision;
mod error;
pub mod images;
mod ir;
pub mod lowering;
mod protocols;
pub mod rerank;
mod round_trip;
mod shared;

use std::sync::Arc;

use floway_json::Json;
use floway_platform::FileStore;
use floway_protocols::common::Frame;

pub use error::{InputError, TranslateError};
use ir::output::{Ir, Output, Record};
use protocols::{EventReader, ResponseContext, SourceProtocol, TargetProtocol};
use round_trip::RoundTrip;
pub use round_trip::{SidecarCodec, SidecarValue};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Protocol {
    OpenAiChatCompletions,
    OpenAiResponses,
    AnthropicMessages,
    GeminiGenerateContent,
}

impl Protocol {
    /// The name sidecars state the protocol by.
    pub fn name(self) -> &'static str {
        match self {
            Self::OpenAiChatCompletions => "openaiChatCompletions",
            Self::OpenAiResponses => "openaiResponses",
            Self::AnthropicMessages => "anthropicMessages",
            Self::GeminiGenerateContent => "geminiGenerateContent",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        [
            Self::OpenAiChatCompletions,
            Self::OpenAiResponses,
            Self::AnthropicMessages,
            Self::GeminiGenerateContent,
        ]
        .into_iter()
        .find(|protocol| protocol.name() == name)
    }
}

pub struct TranslateOptions<'a> {
    pub sidecar_codec: Arc<dyn SidecarCodec>,
    /// Where the request's spilled texts are.
    pub files: &'a FileStore,
    /// The upstream's own output limit, for a target that requires one when
    /// the client states none.
    pub fallback_max_output_tokens: Option<u64>,
    /// The model to name when a Gemini upstream names none.
    pub fallback_model: Option<String>,
    pub ambient: Ambient,
}

/// What a translation takes from its surroundings.
#[derive(Debug, Clone, Copy)]
pub struct Ambient {
    /// Fills the bytes ids are made of.
    pub random: fn(&mut [u8]),
}

impl Ambient {
    pub(crate) fn random<const N: usize>(&self) -> [u8; N] {
        let mut bytes = [0; N];
        (self.random)(&mut bytes);
        bytes
    }
}

/// `TranslateTrip`: a request in the target's protocol, and the way back.
pub struct Translation {
    pub payload: Json,
    source: &'static dyn SourceProtocol,
    target: &'static dyn TargetProtocol,
    source_payload: Json,
    context: ResponseContext,
    sidecar_codec: Arc<dyn SidecarCodec>,
    ambient: Ambient,
}

/// `composeTranslation`: states `payload`, a request in `source`'s protocol, in
/// `target`'s. Reads spilled texts, so it may block.
pub fn translate(
    source: Protocol,
    target: Protocol,
    payload: &Json,
    options: &TranslateOptions<'_>,
) -> Result<Translation, TranslateError> {
    let (source, target) = (protocols::source(source), protocols::target(target));
    let reading = source.read(payload)?;
    let mut request = reading.request;
    let mut pieces = compose::resolve(reading.turns, |turn| {
        round_trip::restore_turn(source, target.protocol(), target.lazy_schema(), turn, options)
    })?;
    ir::unspill::unspill(&mut pieces, options.files, target.unspill())?;
    let (target_payload, context) = target.write(&mut request, pieces, options)?;
    Ok(Translation {
        payload: target_payload,
        source,
        target,
        source_payload: payload.clone(),
        context,
        sidecar_codec: options.sidecar_codec.clone(),
        ambient: options.ambient,
    })
}

impl Translation {
    /// The upstream's error in the source's protocol, or `None` for a body that
    /// states no error the target's protocol knows.
    pub fn error(&self, status: u16, body: &Json) -> Option<(u16, Json)> {
        let error = self.target.read_error(body)?;
        let (restated, body) = self.source.write_error(&error, status);
        Some((restated.unwrap_or(status), body))
    }

    /// Translates one response, which begins `now`, in seconds since 1970.
    pub fn events(&self, now: i64) -> EventTranslator {
        let writer = self.source.event_writer(&self.source_payload);
        let round_trip = RoundTrip::new(
            self.source.protocol(),
            self.target.protocol(),
            self.sidecar_codec.clone(),
        );
        EventTranslator {
            ir: Ir::new(writer, round_trip, self.ambient, now),
            reader: self.target.event_reader(&self.context),
        }
    }
}

/// Translates the frames of a stream as they come.
pub struct EventTranslator {
    ir: Ir,
    reader: Box<dyn EventReader>,
}

impl EventTranslator {
    /// Adds what `frame` comes to in the source's protocol to `out`. A failure
    /// ends the stream after what is in `out`.
    pub fn accept(&mut self, frame: &Frame, out: &mut Vec<Frame>) -> Result<(), TranslateError> {
        if self.is_finished() {
            return Ok(());
        }
        let read = self.reader.frame(&mut self.ir, frame);
        self.ir.take(read, out)
    }

    /// The response is complete. What else the upstream sends means nothing.
    pub fn is_finished(&self) -> bool {
        self.ir.is_finished()
    }

    /// The upstream has sent its last frame.
    pub fn finish(&mut self, out: &mut Vec<Frame>) -> Result<(), TranslateError> {
        if self.is_finished() {
            return Ok(());
        }
        let read = self.reader.end(&mut self.ir);
        self.ir.take(read, out)?;
        if self.is_finished() {
            Ok(())
        } else {
            Err(TranslateError::stream("output IR stream ended without finish"))
        }
    }
}

/// What a writer sees of a response.
pub(crate) struct WriteContext<'c> {
    pub output: &'c Output,
    pub round_trip: &'c mut RoundTrip,
    pub ambient: &'c Ambient,
    /// Seconds since 1970 when the response began.
    pub now: i64,
    pub out: &'c mut Vec<Frame>,
}

/// Writes a response in the source's protocol as it is read.
pub(crate) trait EventWriter: Send {
    fn record(&mut self, context: &mut WriteContext<'_>, record: &Record<'_>) -> Result<(), TranslateError>;
}
