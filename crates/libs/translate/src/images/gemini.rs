//! Port of `images/protocols/gemini-generate-content.ts`.

use floway_json::string::trim;
use floway_json::{Json, JsonObject, ObjectExt, Text, json, json_object};
use floway_protocols::common::media_type::MediaType;
use floway_protocols::gemini_generate_content::{GenerateContentAccumulator, PartKind, is_error_event, part_kind};

use super::openai::OpenAiImageRequest;
use super::{
    Background, Dimensions, ImageFormat, ImageOperation, ImageRequest, InlineImage, Produced, Size, Usage,
    aspect_ratio, gemini_error_of_event, ir_error, number, pixels,
};
use crate::error::TranslateError;
use crate::protocols::gemini_part_name;
use crate::shared::{array, utf16_prefix};

/// The ratios all of Gemini's image models support.
/// <https://github.com/googleapis/js-genai/blob/6637766b46492c185db94cbf760124cd921a780c/src/types.ts#L3208-L3212>
const ASPECT_RATIOS: [(&str, f64); 10] = [
    ("1:1", 1.0),
    ("3:2", 3.0 / 2.0),
    ("2:3", 2.0 / 3.0),
    ("4:3", 4.0 / 3.0),
    ("3:4", 3.0 / 4.0),
    ("5:4", 5.0 / 4.0),
    ("4:5", 4.0 / 5.0),
    ("16:9", 16.0 / 9.0),
    ("9:16", 9.0 / 16.0),
    ("21:9", 21.0 / 9.0),
];

fn closest_aspect_ratio(size: Dimensions) -> &'static str {
    let ratio = size.width / size.height;
    let distance = |(_, candidate): &(&str, f64)| (ratio / candidate).ln().abs();
    let closest = ASPECT_RATIOS
        .iter()
        .min_by(|left, right| distance(left).total_cmp(&distance(right)));
    closest.map_or("1:1", |(label, _)| label)
}

/// Whether the size is one of `ImageSize`'s names.
/// <https://github.com/googleapis/js-genai/blob/6637766b46492c185db94cbf760124cd921a780c/src/types.ts#L3213-L3218>
fn is_symbolic_size(size: &str) -> bool {
    matches!(
        size,
        "IMAGE_SIZE_UNSPECIFIED"
            | "IMAGE_SIZE_FIVE_TWELVE"
            | "IMAGE_SIZE_ONE_K"
            | "IMAGE_SIZE_TWO_K"
            | "IMAGE_SIZE_FOUR_K"
            | "512"
            | "512PX"
            | "0.5K"
            | "1K"
            | "2K"
            | "4K"
            | "8K"
    )
}

/// The ratio one of `AspectRatio`'s names stands for.
/// <https://github.com/googleapis/js-genai/blob/6637766b46492c185db94cbf760124cd921a780c/src/types.ts#L3208-L3212>
fn named_aspect_ratio(name: &str) -> Option<&'static str> {
    Some(match name.strip_prefix("ASPECT_RATIO_")? {
        "ONE_BY_ONE" => "1:1",
        "TWO_BY_THREE" => "2:3",
        "THREE_BY_TWO" => "3:2",
        "THREE_BY_FOUR" => "3:4",
        "FOUR_BY_THREE" => "4:3",
        "FOUR_BY_FIVE" => "4:5",
        "FIVE_BY_FOUR" => "5:4",
        "NINE_BY_SIXTEEN" => "9:16",
        "SIXTEEN_BY_NINE" => "16:9",
        "TWENTY_ONE_BY_NINE" => "21:9",
        "ONE_BY_EIGHT" => "1:8",
        "EIGHT_BY_ONE" => "8:1",
        "ONE_BY_FOUR" => "1:4",
        "FOUR_BY_ONE" => "4:1",
        _ => return None,
    })
}

/// Whether Gemini refused rather than failed.
/// <https://ai.google.dev/api/generate-content#FinishReason>
fn is_refusal(finish_reason: &str) -> bool {
    matches!(
        finish_reason,
        "SAFETY"
            | "RECITATION"
            | "BLOCKLIST"
            | "PROHIBITED_CONTENT"
            | "SPII"
            | "IMAGE_SAFETY"
            | "IMAGE_PROHIBITED_CONTENT"
            | "IMAGE_RECITATION"
    )
}

/// `ParsedGeminiGenerateContentImageRequest`.
#[derive(Debug, Clone)]
pub struct GeminiImageRequest {
    pub request: ImageRequest,
    pub prompt_segments: Vec<Text>,
    pub input_images: Vec<InlineImage>,
}

/// The member at a path of an object.
fn at<'j>(value: &'j Json, path: &[&str]) -> Option<&'j Json> {
    path.iter().try_fold(value, |value, key| value.get(key))
}

fn text_at<'j>(value: &'j Json, path: &[&str]) -> Option<&'j str> {
    at(value, path)?.as_str()
}

fn read_size(size: &str) -> Result<Option<Size>, TranslateError> {
    let trimmed = trim(size);
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.to_lowercase() == "auto" {
        return Ok(Some(Size::Auto));
    }
    if let Some(dimensions) = pixels(trimmed) {
        return Ok(Some(Size::Pixels(trimmed.to_owned(), dimensions)));
    }
    if is_symbolic_size(&trimmed.to_uppercase()) {
        return Ok(None);
    }
    Err(TranslateError::input_at(
        format!("Unsupported generationConfig.imageConfig.imageSize '{size}'."),
        "generationConfig.imageConfig.imageSize",
    ))
}

fn read_aspect_ratio(ratio: &str) -> Result<Option<(String, Dimensions)>, TranslateError> {
    let trimmed = trim(ratio);
    let name = trimmed.to_uppercase();
    if trimmed.is_empty() || name == "ASPECT_RATIO_UNSPECIFIED" {
        return Ok(None);
    }
    let label = named_aspect_ratio(&name).map(str::to_owned).unwrap_or_else(|| {
        const PREFIX: &str = "ASPECT_RATIO_";
        let has_prefix = trimmed
            .get(..PREFIX.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(PREFIX));
        let label = if has_prefix { &trimmed[PREFIX.len()..] } else { trimmed };
        label.replacen('_', ":", 1)
    });
    let dimensions = aspect_ratio(&label).ok_or_else(|| {
        TranslateError::input_at(
            format!("Unsupported generationConfig.imageConfig.aspectRatio '{ratio}'."),
            "generationConfig.imageConfig.aspectRatio",
        )
    })?;
    Ok(Some((label, dimensions)))
}

/// <https://github.com/googleapis/js-genai/blob/6637766b46492c185db94cbf760124cd921a780c/src/types.ts#L1464-L1481>
fn read_background(background: &str) -> Result<Background, TranslateError> {
    match background.to_uppercase().as_str() {
        "BACKGROUND_UNSPECIFIED" | "AUTO" => Ok(Background::Auto),
        "TRANSPARENT" => Ok(Background::Transparent),
        "OPAQUE" => Ok(Background::Opaque),
        _ => Err(TranslateError::input_at(
            format!("Unsupported generationConfig.imageConfig.background '{background}'."),
            "generationConfig.imageConfig.background",
        )),
    }
}

fn read_format(mime_type: &str) -> Result<ImageFormat, TranslateError> {
    let named = || match trim(mime_type).to_lowercase().as_str() {
        "image_png" => Some(ImageFormat::Png),
        "image_jpeg" => Some(ImageFormat::Jpeg),
        "image_webp" => Some(ImageFormat::Webp),
        _ => None,
    };
    ImageFormat::of_mime_type(mime_type).or_else(named).ok_or_else(|| {
        TranslateError::input_at(
            format!("Unsupported Gemini image output mimeType '{mime_type}'."),
            "generationConfig.imageConfig.imageOutputOptions.mimeType",
        )
    })
}

/// The parts of a content that are no thoughts, with what they carry.
fn parts<'j>(
    content: &'j Json,
    param: &'static str,
) -> impl Iterator<Item = Result<(PartKind, &'j Json), TranslateError>> {
    array(content, "parts").iter().filter_map(move |part| {
        let kind = part.as_object().map(part_kind).transpose();
        match kind.map(Option::flatten) {
            Err(error) => Some(Err(TranslateError::input_at(error.to_string(), param))),
            Ok(kind) if part.get("thought") != Some(&Json::Bool(true)) => Some(Ok((kind?, part))),
            Ok(_) => None,
        }
    })
}

fn input_image(part: &Json) -> Result<InlineImage, TranslateError> {
    let mime_type = text_at(part, &["inlineData", "mimeType"]).unwrap_or("undefined");
    let parsed = MediaType::parse(mime_type).filter(MediaType::is_image);
    let parsed = parsed.ok_or_else(|| {
        let message = format!("Unsupported non-image inlineData MIME type '{mime_type}' for image generation.");
        TranslateError::input_at(message, "contents")
    })?;
    let data = at(part, &["inlineData", "data"]).and_then(Json::as_text);
    Ok(InlineImage {
        mime_type: parsed.essence().to_owned(),
        data: data.cloned().unwrap_or_else(|| "".into()),
    })
}

/// `parseGeminiGenerateContentImageRequest`: what a request asks of a model
/// that only makes images. The prompt is the text of the system and the user;
/// what the model said is none, but its images may be edited.
pub fn parse_gemini_request(payload: &Json) -> Result<GeminiImageRequest, TranslateError> {
    if !array(payload, "tools").is_empty() {
        let message = "Image generation targets do not support Gemini tools.";
        return Err(TranslateError::input_at(message, "tools"));
    }
    let config = payload.get("generationConfig").unwrap_or(&Json::Null);
    let stated = |key: &str| {
        let own = text_at(config, &["imageConfig", key]);
        own.or_else(|| text_at(config, &["responseFormat", "image", key]))
    };
    let size = stated("imageSize").map(read_size).transpose()?.flatten();
    let aspect_ratio = stated("aspectRatio").map(read_aspect_ratio).transpose()?.flatten();
    let background = text_at(config, &["imageConfig", "background"]);
    let background = background.map(read_background).transpose()?;
    let mime_type = text_at(config, &["imageConfig", "imageOutputOptions", "mimeType"])
        .or_else(|| text_at(config, &["responseFormat", "image", "mimeType"]));
    let output_format = mime_type.map(read_format).transpose()?;
    let compression = at(config, &["imageConfig", "imageOutputOptions", "compressionQuality"]);
    let is_percentage = |compression: &f64| (0.0..=100.0).contains(compression);
    let compression = compression.map(|compression| {
        const PARAM: &str = "generationConfig.imageConfig.imageOutputOptions.compressionQuality";
        compression
            .as_safe_integer()
            .filter(is_percentage)
            .ok_or_else(|| TranslateError::input_at(format!("{PARAM} must be an integer between 0 and 100."), PARAM))
    });
    let output_compression = compression.transpose()?;
    let count = config.get("candidateCount").map(|count| {
        const PARAM: &str = "generationConfig.candidateCount";
        let count = count.as_safe_integer().filter(|count| *count >= 1.0);
        count.ok_or_else(|| TranslateError::input_at(format!("{PARAM} must be a positive integer."), PARAM))
    });
    let count = count.transpose()?.unwrap_or(1.0);

    let mut prompt_segments = Vec::new();
    let mut input_images = Vec::new();
    let text = |part: &Json| part.get("text").and_then(Json::as_text).cloned();
    let system = payload.get("systemInstruction").unwrap_or(&Json::Null);
    for part in parts(system, "systemInstruction") {
        let (kind, part) = part?;
        if kind != PartKind::Text {
            let kind = gemini_part_name(kind);
            let message = format!("Image generation targets do not support '{kind}' parts in systemInstruction.");
            return Err(TranslateError::input_at(message, "systemInstruction"));
        }
        prompt_segments.extend(text(part));
    }
    for content in array(payload, "contents") {
        let is_model = content.get("role").and_then(Json::as_str) == Some("model");
        for part in parts(content, "contents") {
            let (kind, part) = part?;
            match kind {
                PartKind::Text if is_model => {}
                PartKind::Text => prompt_segments.extend(text(part)),
                PartKind::InlineData => input_images.push(input_image(part)?),
                kind => {
                    let kind = gemini_part_name(kind);
                    let message = format!("Image generation targets do not support '{kind}' parts.");
                    return Err(TranslateError::input_at(message, "contents"));
                }
            }
        }
    }
    let operation = match input_images.is_empty() {
        true => ImageOperation::Generate,
        false => ImageOperation::Edit,
    };
    Ok(GeminiImageRequest {
        request: ImageRequest {
            operation,
            has_mask: false,
            count,
            size,
            aspect_ratio,
            background,
            output_format,
            output_compression,
            wants_url: false,
        },
        prompt_segments,
        input_images,
    })
}

/// `assertGeminiGenerateContentImageRequestCompatible`: fails for what Gemini
/// cannot do, before anything is done about the images.
pub(super) fn check_compatible(request: &ImageRequest) -> Result<(), TranslateError> {
    if request.has_mask {
        let message = "Gemini image targets do not support image edit masks.";
        return Err(TranslateError::input_at(message, "mask"));
    }
    if request.count > 1.0 {
        let count = Json::from(request.count).stringify()?;
        let message = format!("Gemini image targets support n = 1 only; received n = {count}.");
        return Err(TranslateError::input_at(message, "n"));
    }
    if request.wants_url {
        let message = "Gemini image targets do not support response_format 'url'; use 'b64_json'.";
        return Err(TranslateError::input_at(message, "response_format"));
    }
    Ok(())
}

/// `writeGeminiGenerateContentImagePayload`: the request for a Gemini upstream,
/// with the images of an edit. States no `imageSize`: some models only accept
/// a ratio.
pub fn to_gemini_payload(request: &OpenAiImageRequest, images: &[InlineImage]) -> Result<Json, TranslateError> {
    let OpenAiImageRequest { request, prompt, .. } = request;
    check_compatible(request)?;
    if request.operation == ImageOperation::Edit && images.is_empty() {
        let message = "Image edits require at least one input image.";
        return Err(TranslateError::input_at(message, "image"));
    }
    let size = match &request.size {
        Some(Size::Pixels(_, dimensions)) => Some(closest_aspect_ratio(*dimensions)),
        _ => None,
    };
    let background = request.background.map(|background| match background {
        Background::Auto => "AUTO",
        Background::Transparent => "TRANSPARENT",
        Background::Opaque => "OPAQUE",
    });
    let options = json_object! {
        "mimeType"?: request.output_format.map(ImageFormat::mime_type),
        "compressionQuality"?: request.output_compression,
    };
    let config = json_object! {
        "aspectRatio"?: size,
        "background"?: background,
        "imageOutputOptions"?: Some(options).filter(|options| !options.is_empty()),
    };
    let images = images.iter().map(|image| {
        let data = json!({ "mimeType": image.mime_type.as_str(), "data": image.data.clone() });
        json!({ "inlineData": data })
    });
    let parts: Vec<Json> = images.chain([json!({ "text": prompt.as_str() })]).collect();
    Ok(json!({
        "contents": json!([json!({ "role": "user", "parts": parts })]),
        "generationConfig": json!({
            "responseModalities": json!(["IMAGE"]),
            "imageConfig"?: Some(config).filter(|config| !config.is_empty()),
        }),
    }))
}

/// `readGeminiGenerateContentImageEvents`: puts the answer together.
#[derive(Default)]
pub(super) struct Reader(GenerateContentAccumulator);

impl Reader {
    /// The error `event` states, if it does.
    pub(super) fn accept(&mut self, event: &Json) -> Result<Option<JsonObject>, TranslateError> {
        if is_error_event(event) {
            return Ok(Some(gemini_error_of_event(event)));
        }
        let accepted = self.0.accept(event);
        accepted.map_err(|error| TranslateError::stream(error.to_string()))?;
        Ok(None)
    }

    /// The images with their formats and the usage, or an error if there is no
    /// image.
    pub(super) fn finish(&self) -> Result<Produced<Option<ImageFormat>>, JsonObject> {
        let response = self.0.result();
        let mut images = Vec::new();
        let mut texts = Vec::new();
        let mut reasons = Vec::new();
        for candidate in array(&response, "candidates") {
            let reason = candidate.get("finishReason").and_then(Json::as_str);
            reasons.extend(reason.filter(|reason| !reason.is_empty()));
            for part in candidate
                .get("content")
                .map_or(&[][..], |content| array(content, "parts"))
            {
                if part.get("thought") == Some(&Json::Bool(true)) {
                    continue;
                }
                if part.get("inlineData").is_none() {
                    let text = part.get("text").and_then(Json::as_str).map(trim);
                    texts.extend(text.filter(|text| !text.is_empty()));
                    continue;
                }
                let mime_type = text_at(part, &["inlineData", "mimeType"]).and_then(MediaType::parse);
                let data = at(part, &["inlineData", "data"]);
                let data = data.filter(|data| data.as_str().is_some_and(|data| !data.is_empty()));
                if let (Some(mime_type), Some(data)) = (mime_type.filter(MediaType::is_image), data) {
                    images.push((ImageFormat::of_mime_type(mime_type.essence()), data.clone()));
                }
            }
        }
        if images.is_empty() {
            let block = text_at(&response, &["promptFeedback", "blockReason"]);
            return Err(no_image(block.filter(|block| !block.is_empty()), &reasons, &texts));
        }
        Ok((images, response.get("usageMetadata").and_then(read_usage)))
    }
}

/// Why there is no image, as far as Gemini says so.
fn no_image(block: Option<&str>, reasons: &[&str], texts: &[&str]) -> JsonObject {
    let mut details = Vec::new();
    details.extend(block.map(|block| format!("blockReason={block}")));
    if !reasons.is_empty() {
        details.push(format!("finishReason={}", reasons.join(",")));
    }
    if !texts.is_empty() {
        let text = Json::from(utf16_prefix(&texts.join(" "), 200));
        details.push(format!("text={}", text.stringify().unwrap_or_default()));
    }
    let suffix = match details.is_empty() {
        true => String::new(),
        false => format!(" ({})", details.join("; ")),
    };
    if block.is_some() || reasons.iter().any(|reason| is_refusal(reason)) {
        let message = format!("Gemini upstream refused image generation due to content policy{suffix}.");
        return ir_error(message, "invalid_request_error", Some("content_policy_violation"));
    }
    let message = format!("Gemini upstream did not return an image{suffix}.");
    ir_error(message, "server_error", Some("bad_gateway"))
}

/// `canonicalUsageFromGemini`. Tokens of no stated modality are text.
fn read_usage(usage: &Json) -> Option<Usage> {
    let has = |key: &str| usage.get(key).is_some();
    let count = |key: &str| usage.get(key).and_then(number).unwrap_or(0.0);
    let has_input = has("promptTokenCount") || has("toolUsePromptTokenCount");
    let has_output = has("candidatesTokenCount") || has("thoughtsTokenCount");
    if !has_input && !has_output && !has("totalTokenCount") {
        return None;
    }
    let input = count("promptTokenCount") + count("toolUsePromptTokenCount");
    let candidates = count("candidatesTokenCount");
    let output = candidates + count("thoughtsTokenCount");
    let total = usage.get("totalTokenCount").and_then(number);
    let images = |key: &str, most: f64| {
        let details = usage.get(key)?.as_array().filter(|details| !details.is_empty())?;
        let images = details.iter().filter(|detail| {
            let modality = detail.get("modality").and_then(Json::as_str);
            modality.is_some_and(|modality| modality.to_uppercase() == "IMAGE")
        });
        let images: f64 = images
            .filter_map(|detail| detail.get("tokenCount").and_then(number))
            .sum();
        Some(images.min(most))
    };
    let input_image = images("promptTokensDetails", input).filter(|_| has_input);
    let output_image = images("candidatesTokensDetails", candidates).filter(|_| has_output);
    Some(Usage {
        input: has_input.then_some(input),
        output: has_output.then_some(output),
        total: Some(total.unwrap_or(input + output)),
        input_text: input_image.map(|image| input - image),
        input_image,
        output_text: output_image.map(|image| output - image),
        output_image,
    })
}

/// `geminiUsageFromCanonical`.
fn write_usage(usage: &Usage) -> JsonObject {
    let details = |text: Option<f64>, image: Option<f64>| {
        let counts = [("TEXT", text), ("IMAGE", image)];
        let counts = counts.into_iter().filter_map(|(modality, count)| {
            let count = count.filter(|count| *count > 0.0)?;
            Some(json!({ "modality": modality, "tokenCount": count }))
        });
        Some(counts.collect::<Vec<_>>()).filter(|counts| !counts.is_empty())
    };
    json_object! {
        "promptTokenCount"?: usage.input,
        "candidatesTokenCount"?: usage.output,
        "totalTokenCount"?: usage.total,
        "promptTokensDetails"?: details(usage.input_text, usage.input_image),
        "candidatesTokensDetails"?: details(usage.output_text, usage.output_image),
    }
}

pub(super) fn error_event(error: JsonObject) -> Json {
    json!({ "error": error })
}

/// `writeGeminiGenerateContentImageEvents`: one event with an image in each
/// candidate.
pub(super) fn write(images: Vec<(ImageFormat, Json)>, usage: Option<Usage>, model_version: &str) -> Json {
    let candidates = images.into_iter().enumerate().map(|(index, (format, data))| {
        let part = json!({ "inlineData": json!({ "mimeType": format.mime_type(), "data": data }) });
        json!({
            "index": index as u64,
            "content": json!({ "role": "model", "parts": json!([part]) }),
            "finishReason": "STOP",
        })
    });
    let mut event = json_object! {
        "modelVersion": model_version,
        "candidates": candidates.collect::<Vec<_>>(),
    };
    let usage = usage.as_ref().map(write_usage).filter(|usage| !usage.is_empty());
    if let Some(usage) = usage {
        event.set("usageMetadata", usage);
    }
    event.into()
}
