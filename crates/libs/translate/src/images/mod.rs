//! Port of `images`: OpenAI's image API over Gemini's GenerateContent and the
//! other way.

mod gemini;
mod openai;

use floway_json::string::trim;
use floway_json::{Json, JsonNumber, JsonObject, Text, json_object};
use floway_protocols::common::Frame;
use floway_protocols::common::media_type::MediaType;
pub use gemini::{GeminiImageRequest, parse_gemini_request, to_gemini_payload};
pub use openai::{
    OpenAiImageRequest, ResponseEcho, parse_edits_for_gemini, parse_generations, result_to_frames, to_openai_parameters,
};

use crate::Protocol;
use crate::error::TranslateError;
use crate::protocols::{self, chat_error_of_event, gemini_error_of_event, gemini_error_to_send};

/// Images as base64, each with its format, and the usage reported with them.
type Produced<F> = (Vec<(F, Json)>, Option<Usage>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageOperation {
    Generate,
    Edit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Background {
    Auto,
    Transparent,
    Opaque,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Png,
    Jpeg,
    Webp,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Dimensions {
    width: f64,
    height: f64,
}

#[derive(Debug, Clone, PartialEq)]
enum Size {
    Auto,
    Pixels(String, Dimensions),
}

/// `CanonicalImageRequest`: what both APIs can state of a request, apart from
/// its prompt and images.
#[derive(Debug, Clone, PartialEq)]
pub struct ImageRequest {
    pub operation: ImageOperation,
    has_mask: bool,
    count: f64,
    size: Option<Size>,
    /// A ratio as it is spelled and measured.
    aspect_ratio: Option<(String, Dimensions)>,
    background: Option<Background>,
    output_format: Option<ImageFormat>,
    output_compression: Option<f64>,
    wants_url: bool,
}

/// `CanonicalInlineImage`.
#[derive(Debug, Clone, PartialEq)]
pub struct InlineImage {
    pub mime_type: String,
    /// In base64.
    pub data: Text,
}

/// `CanonicalImageUsage`.
#[derive(Debug, Default, PartialEq)]
struct Usage {
    input: Option<f64>,
    output: Option<f64>,
    total: Option<f64>,
    input_text: Option<f64>,
    input_image: Option<f64>,
    output_text: Option<f64>,
    output_image: Option<f64>,
}

impl ImageFormat {
    fn name(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpeg",
            Self::Webp => "webp",
        }
    }

    fn mime_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
        }
    }

    /// `mimeToOutputFormat`.
    fn of_mime_type(mime_type: &str) -> Option<Self> {
        match MediaType::parse(mime_type)?.essence() {
            "image/png" | "image/x-png" => Some(Self::Png),
            "image/jpeg" | "image/jpg" | "image/pjpeg" => Some(Self::Jpeg),
            "image/webp" => Some(Self::Webp),
            _ => None,
        }
    }
}

/// Two positive finite numbers around a separator.
fn dimensions(text: &str, separators: &[char], is_side: impl Fn(&str) -> bool) -> Option<Dimensions> {
    let (width, height) = trim(text).split_once(separators)?;
    let side = |text: &str| {
        let side: f64 = is_side(text).then(|| text.parse().ok())??;
        (side.is_finite() && side > 0.0).then_some(side)
    };
    Some(Dimensions {
        width: side(width)?,
        height: side(height)?,
    })
}

fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// `parsePixelDimensions`.
fn pixels(size: &str) -> Option<Dimensions> {
    dimensions(size, &['x', 'X'], is_digits)
}

/// `parseAspectRatio`.
fn aspect_ratio(ratio: &str) -> Option<Dimensions> {
    dimensions(ratio, &[':'], |side| match side.split_once('.') {
        Some((whole, fraction)) => is_digits(whole) && is_digits(fraction),
        None => is_digits(side),
    })
}

/// A JavaScript number, which one that only its token spells is not.
fn number(value: &Json) -> Option<f64> {
    match value {
        Json::Number(JsonNumber::Float(value)) => Some(*value),
        _ => None,
    }
}

fn integer(value: &Json) -> Option<f64> {
    number(value).filter(|value| value.fract() == 0.0)
}

fn ir_error(message: impl Into<String>, kind: &str, code: Option<&str>) -> JsonObject {
    json_object! { "message": message.into(), "type": kind, "code"?: code }
}

/// The error of an upstream of one of the two protocols in the other's.
fn restate_error(source: Protocol, target: Protocol, status: u16, body: &Json) -> Option<(u16, Json)> {
    let error = protocols::target(target).read_error(body)?;
    let (restated, body) = protocols::source(source).write_error(&error, status);
    Some((restated.unwrap_or(status), body))
}

/// `composeImageErrorTranslator` for a client of OpenAI's API and a Gemini
/// upstream.
pub fn gemini_error_to_openai(status: u16, body: &Json) -> Option<(u16, Json)> {
    restate_error(
        Protocol::OpenAiChatCompletions,
        Protocol::GeminiGenerateContent,
        status,
        body,
    )
}

/// `composeImageErrorTranslator` for a client of Gemini's API and an OpenAI
/// upstream.
pub fn openai_error_to_gemini(status: u16, body: &Json) -> Option<(u16, Json)> {
    restate_error(
        Protocol::GeminiGenerateContent,
        Protocol::OpenAiChatCompletions,
        status,
        body,
    )
}

/// Translates the events of one answer.
pub struct ImageEvents {
    direction: Direction,
    has_ended: bool,
}

enum Direction {
    ToOpenAi(gemini::Reader, openai::Writer),
    ToGemini(openai::Reader, String),
}

impl ImageEvents {
    /// Of a Gemini upstream for a client of OpenAI's API, who sent `request`.
    /// `created` is in seconds since 1970.
    pub fn to_openai(request: &OpenAiImageRequest, created: i64) -> Self {
        let writer = openai::Writer::new(request.request.operation, request.echo.clone(), created);
        Self::new(Direction::ToOpenAi(gemini::Reader::default(), writer))
    }

    /// Of an OpenAI upstream for a client of Gemini's API.
    pub fn to_gemini(model_version: impl Into<String>) -> Self {
        Self::new(Direction::ToGemini(openai::Reader::default(), model_version.into()))
    }

    fn new(direction: Direction) -> Self {
        let has_ended = false;
        Self { direction, has_ended }
    }

    /// Adds what `frame` comes to to `out`. What follows an error or the end
    /// comes to nothing.
    pub fn accept(&mut self, frame: &Frame, out: &mut Vec<Frame>) -> Result<(), TranslateError> {
        if self.has_ended {
            return Ok(());
        }
        let Frame::Event(event) = frame else {
            return self.finish(out);
        };
        let error = match &mut self.direction {
            Direction::ToOpenAi(reader, _) => reader.accept(event)?.map(|error| openai::error_event(&error)),
            Direction::ToGemini(reader, _) => {
                let error = reader.accept(event);
                error.map(|error| gemini::error_event(gemini_error_to_send(&error, None)))
            }
        };
        self.end_with(error, out);
        Ok(())
    }

    /// Whether what follows comes to nothing.
    pub fn is_finished(&self) -> bool {
        self.has_ended
    }

    /// Adds what is left at the end of the stream.
    pub fn finish(&mut self, out: &mut Vec<Frame>) -> Result<(), TranslateError> {
        if self.has_ended {
            return Ok(());
        }
        let events = match &mut self.direction {
            Direction::ToOpenAi(reader, writer) => match reader.finish() {
                Ok((images, usage)) => writer.write(images, usage),
                Err(error) => vec![openai::error_event(&error)],
            },
            Direction::ToGemini(reader, model_version) => match reader.finish() {
                Ok((images, usage)) => vec![gemini::write(images, usage, model_version)],
                Err(error) => vec![gemini::error_event(gemini_error_to_send(&error, Some(502)))],
            },
        };
        self.end_with(events, out);
        Ok(())
    }

    fn end_with(&mut self, events: impl IntoIterator<Item = Json>, out: &mut Vec<Frame>) {
        let length = out.len();
        out.extend(events.into_iter().map(Frame::Event));
        if out.len() > length {
            out.push(Frame::Done);
            self.has_ended = true;
        }
    }
}
