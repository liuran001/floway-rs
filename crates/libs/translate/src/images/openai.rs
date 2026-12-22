//! Port of `images/protocols/openai-images.ts`.

use floway_json::string::trim;
use floway_json::{Json, JsonObject, json, json_object};
use floway_protocols::common::Frame;
use floway_protocols::openai_images::{ImagesEditsRequest, is_completed_event, is_error_event};

use super::gemini::check_compatible;
use super::{
    Background, Dimensions, ImageFormat, ImageOperation, ImageRequest, Produced, Size, Usage, chat_error_of_event,
    integer, ir_error, number, pixels,
};
use crate::Protocol;
use crate::error::TranslateError;
use crate::protocols;
use crate::shared::array;

/// `OpenAIImagesResponseEcho`: what of the request the answer repeats.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ResponseEcho {
    background: Option<&'static str>,
    output_format: Option<ImageFormat>,
    size: Option<String>,
    quality: Option<String>,
}

/// `ParsedOpenAIImagesRequest`.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenAiImageRequest {
    pub request: ImageRequest,
    pub prompt: String,
    pub stream: bool,
    pub echo: ResponseEcho,
}

fn unlike(field: &str, expected: &str) -> TranslateError {
    TranslateError::input_at(format!("{field} must be {expected}."), field)
}

/// The fields of a request, of a form's if they are all texts.
struct Parameters<'j> {
    fields: &'j JsonObject,
    is_form: bool,
}

impl<'j> Parameters<'j> {
    fn text(&self, field: &str) -> Result<Option<&'j str>, TranslateError> {
        let value = self.fields.get(field);
        let value = value.map(|value| value.as_str().ok_or_else(|| unlike(field, "a string")));
        value.transpose()
    }

    fn form_text(&self, value: &'j Json) -> Option<&'j str> {
        value.as_str().filter(|_| self.is_form).map(trim)
    }

    fn integer(&self, field: &str) -> Result<Option<f64>, TranslateError> {
        let Some(value) = self.fields.get(field) else {
            return Ok(None);
        };
        let of_form = || {
            let text = self.form_text(value)?;
            let digits = text.strip_prefix('-').unwrap_or(text);
            let is_integer = !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit());
            let value: f64 = is_integer.then(|| text.parse().ok())??;
            (value.abs() <= 9_007_199_254_740_991.0).then_some(value)
        };
        let value = integer(value).or_else(of_form);
        value.map(Some).ok_or_else(|| unlike(field, "an integer"))
    }

    fn boolean(&self, field: &str) -> Result<Option<bool>, TranslateError> {
        let Some(value) = self.fields.get(field) else {
            return Ok(None);
        };
        let of_form = || match self.form_text(value)?.to_lowercase().as_str() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        };
        let value = value.as_bool().or_else(of_form);
        value.map(Some).ok_or_else(|| unlike(field, "a boolean"))
    }

    /// `readOpenAIParams`.
    fn read(&self, operation: ImageOperation, has_mask: bool) -> Result<OpenAiImageRequest, TranslateError> {
        let unsupported = |field: &str, message: String| Err(TranslateError::input_at(message, field));
        let prompt = self.text("prompt")?.map(trim).unwrap_or_default();
        if prompt.is_empty() {
            return Err(unlike("prompt", "a non-empty string"));
        }
        let count = self.integer("n")?;
        if count.is_some_and(|count| count < 1.0) {
            return Err(unlike("n", "a positive integer"));
        }
        let wants_url = match self.text("response_format")? {
            None => false,
            Some(format) => match trim(format).to_lowercase().as_str() {
                "b64_json" => false,
                "url" => true,
                _ => return unsupported("response_format", format!("Unsupported response_format '{format}'.")),
            },
        };
        let stream = self.boolean("stream")?.unwrap_or(false);
        let size = self.text("size")?;
        let size = match size.map(trim) {
            None | Some("") => None,
            Some(trimmed) if trimmed.to_lowercase() == "auto" => Some(Size::Auto),
            Some(trimmed) => match pixels(trimmed) {
                Some(dimensions) => Some(Size::Pixels(trimmed.to_owned(), dimensions)),
                None => {
                    let size = size.unwrap_or_default();
                    let message = format!("Unsupported image size '{size}'. Expected 'auto' or '<width>x<height>'.");
                    return unsupported("size", message);
                }
            },
        };
        let background = match self.text("background")? {
            None => None,
            Some(background) => match trim(background).to_lowercase().as_str() {
                "auto" => Some(Background::Auto),
                "transparent" => Some(Background::Transparent),
                "opaque" => Some(Background::Opaque),
                _ => {
                    let message =
                        format!("Unsupported background '{background}'. Expected 'auto', 'transparent', or 'opaque'.");
                    return unsupported("background", message);
                }
            },
        };
        let named = |format: &str| match trim(format).to_lowercase().as_str() {
            "png" => Some(ImageFormat::Png),
            "jpeg" | "jpg" => Some(ImageFormat::Jpeg),
            "webp" => Some(ImageFormat::Webp),
            _ => None,
        };
        let output_format = match self.text("output_format")? {
            None => None,
            Some(format) => match ImageFormat::of_mime_type(format).or_else(|| named(format)) {
                None => {
                    let message = format!("Unsupported output_format '{format}'. Expected 'png', 'jpeg', or 'webp'.");
                    return unsupported("output_format", message);
                }
                format => format,
            },
        };
        let output_compression = self.integer("output_compression")?;
        if output_compression.is_some_and(|compression| !(0.0..=100.0).contains(&compression)) {
            return Err(unlike("output_compression", "an integer between 0 and 100"));
        }
        let quality = self.text("quality")?.map(trim);
        let quality = quality.filter(|quality| quality.to_lowercase() != "auto");

        let echo = ResponseEcho {
            background: match background {
                Some(Background::Transparent) => Some("transparent"),
                Some(Background::Opaque) => Some("opaque"),
                Some(Background::Auto) | None => None,
            },
            output_format,
            size: match &size {
                Some(Size::Pixels(size, _)) => Some(size.clone()),
                _ => None,
            },
            quality: quality.map(str::to_owned),
        };
        Ok(OpenAiImageRequest {
            request: ImageRequest {
                operation,
                has_mask,
                count: count.unwrap_or(1.0),
                size,
                aspect_ratio: None,
                background,
                output_format,
                output_compression,
                wants_url,
            },
            prompt: prompt.to_owned(),
            stream,
            echo,
        })
    }
}

/// `readOpenAIImagesGenerationsRequest`.
pub fn parse_generations(payload: &JsonObject) -> Result<OpenAiImageRequest, TranslateError> {
    let parameters = Parameters {
        fields: payload,
        is_form: false,
    };
    parameters.read(ImageOperation::Generate, false)
}

/// `parseOpenAIImagesEditsForGeminiGenerateContent`: also fails for what Gemini
/// cannot do.
pub fn parse_edits_for_gemini(request: &ImagesEditsRequest) -> Result<OpenAiImageRequest, TranslateError> {
    if request.images.is_empty() {
        let message = "Image edits require at least one input image.";
        return Err(TranslateError::input_at(message, "image"));
    }
    let parameters = Parameters {
        fields: &request.parameters,
        is_form: true,
    };
    let parsed = parameters.read(ImageOperation::Edit, request.mask.is_some())?;
    check_compatible(&parsed.request)?;
    Ok(parsed)
}

fn standard_size(of: Dimensions) -> &'static str {
    if of.width == of.height {
        "1024x1024"
    } else if of.width > of.height {
        "1536x1024"
    } else {
        "1024x1536"
    }
}

/// `sharedOpenAIImageParameters`: the payload of a generation and the
/// parameters of an edit.
pub fn to_openai_parameters(request: &ImageRequest, prompt: &str) -> JsonObject {
    let size = match (&request.size, &request.aspect_ratio) {
        (Some(Size::Auto), _) => Some("auto"),
        (Some(Size::Pixels(_, dimensions)), _) | (None, Some((_, dimensions))) => Some(standard_size(*dimensions)),
        (None, None) => None,
    };
    let background = request.background.map(|background| match background {
        Background::Auto => "auto",
        Background::Transparent => "transparent",
        Background::Opaque => "opaque",
    });
    let can_compress = matches!(request.output_format, Some(ImageFormat::Jpeg | ImageFormat::Webp));
    json_object! {
        "prompt": prompt,
        "n": request.count,
        "size"?: size,
        "background"?: background,
        "output_format"?: request.output_format.map(ImageFormat::name),
        "output_compression"?: request.output_compression.filter(|_| can_compress),
    }
}

fn event_type(operation: ImageOperation) -> &'static str {
    match operation {
        ImageOperation::Generate => "image_generation.completed",
        ImageOperation::Edit => "image_edit.completed",
    }
}

/// The value unless it is an empty text or none.
fn image_data(value: &Json) -> Option<&Json> {
    let data = value.get("b64_json")?;
    data.as_str().is_some_and(|data| !data.is_empty()).then_some(data)
}

/// `openAIImagesResultToProtocolFrames`: an answer that is no stream as one, or
/// `None` if it has no image in it.
pub fn result_to_frames(result: &Json, operation: ImageOperation) -> Option<Vec<Frame>> {
    let images: Vec<&Json> = array(result, "data").iter().filter_map(image_data).collect();
    let last = images.len().checked_sub(1)?;
    let events = images.into_iter().enumerate().map(|(index, image)| {
        let usage = result.get("usage").filter(|_| index == last);
        Frame::Event(json!({
            "type": event_type(operation),
            "b64_json": image,
            "created_at"?: result.get("created"),
            "background"?: result.get("background"),
            "output_format"?: result.get("output_format"),
            "size"?: result.get("size"),
            "quality"?: result.get("quality"),
            "usage"?: usage,
        }))
    });
    Some(events.chain([Frame::Done]).collect())
}

/// `readOpenAIImagesEvents`. The previews on the way are of no use to Gemini's
/// clients.
#[derive(Default)]
pub(super) struct Reader {
    images: Vec<(ImageFormat, Json)>,
    usage: Option<Usage>,
}

impl Reader {
    /// The error `event` states, if it does.
    pub(super) fn accept(&mut self, event: &Json) -> Option<JsonObject> {
        if is_error_event(event) {
            return Some(chat_error_of_event(event));
        }
        if is_completed_event(event) {
            let format = event.get("output_format").and_then(Json::as_str).unwrap_or_default();
            let format = match format.to_lowercase().as_str() {
                "jpeg" | "jpg" => ImageFormat::Jpeg,
                "webp" => ImageFormat::Webp,
                _ => ImageFormat::Png,
            };
            self.images.extend(image_data(event).map(|data| (format, data.clone())));
            if let Some(usage) = event.get("usage").and_then(read_usage) {
                self.usage = Some(usage);
            }
        }
        None
    }

    /// The images and their usage, or an error if there are none.
    pub(super) fn finish(&mut self) -> Result<Produced<ImageFormat>, JsonObject> {
        if self.images.is_empty() {
            let message = "Image upstream stream ended without a completed image.";
            return Err(ir_error(message, "server_error", Some("bad_gateway")));
        }
        Ok((std::mem::take(&mut self.images), self.usage.take()))
    }
}

/// `canonicalUsageFromOpenAI`.
fn read_usage(usage: &Json) -> Option<Usage> {
    let count = |usage: &Json, key: &str| usage.get(key).and_then(number);
    let detail = |details: &str, key: &str| count(usage.get(details)?, key);
    let read = Usage {
        input: count(usage, "input_tokens"),
        output: count(usage, "output_tokens"),
        total: count(usage, "total_tokens"),
        input_text: detail("input_tokens_details", "text_tokens"),
        input_image: detail("input_tokens_details", "image_tokens"),
        output_text: detail("output_tokens_details", "text_tokens"),
        output_image: detail("output_tokens_details", "image_tokens"),
    };
    (read != Usage::default()).then_some(read)
}

/// `openAIUsageFromCanonical`.
fn write_usage(usage: &Usage) -> JsonObject {
    let details = |text: Option<f64>, image: Option<f64>| {
        let is_stated = text.is_some() || image.is_some();
        let count = |count: Option<f64>| count.unwrap_or(0.0);
        is_stated.then(|| json!({ "text_tokens": count(text), "image_tokens": count(image) }))
    };
    json_object! {
        "input_tokens"?: usage.input,
        "output_tokens"?: usage.output,
        "total_tokens"?: usage.total,
        "input_tokens_details"?: details(usage.input_text, usage.input_image),
        "output_tokens_details"?: details(usage.output_text, usage.output_image),
    }
}

pub(super) fn error_event(error: &JsonObject) -> Json {
    let (_, mut body) = protocols::source(Protocol::OpenAiChatCompletions).write_error(error, 0);
    let error = body.as_object_mut().and_then(|body| body.shift_remove("error"));
    json!({ "type": "error", "error"?: error })
}

/// `writeOpenAIImagesEvents`.
pub(super) struct Writer {
    operation: ImageOperation,
    echo: ResponseEcho,
    created: i64,
}

impl Writer {
    pub(super) fn new(operation: ImageOperation, echo: ResponseEcho, created: i64) -> Self {
        Self {
            operation,
            echo,
            created,
        }
    }

    /// An event for each image, the last with the usage.
    pub(super) fn write(&self, images: Vec<(Option<ImageFormat>, Json)>, usage: Option<Usage>) -> Vec<Json> {
        let last = images.len().saturating_sub(1);
        let images = images.into_iter().enumerate();
        let events = images.map(|(index, (format, data))| {
            let usage = usage.as_ref().filter(|_| index == last).map(write_usage);
            json!({
                "type": event_type(self.operation),
                "b64_json": data,
                "created_at": self.created as f64,
                "background"?: self.echo.background,
                "output_format"?: format.or(self.echo.output_format).map(ImageFormat::name),
                "size"?: self.echo.size.as_deref(),
                "quality"?: self.echo.quality.as_deref(),
                "usage"?: usage,
            })
        });
        events.collect()
    }
}
