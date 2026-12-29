//! Port of `openai-images/edits-request.ts`.
//!
//! `POST /v1/images/edits` accepts a multipart form, or JSON with references
//! that point at a URL, a data URL or an uploaded file.
//! <https://github.com/openai/openai-openapi/blob/a3276900e58b8b2a92e0cb087cd2e6e005f58458/openapi.yaml#L12558-L12620>
//! <https://github.com/openai/openai-openapi/blob/a3276900e58b8b2a92e0cb087cd2e6e005f58458/openapi.yaml#L47542-L47673>

use bytes::Bytes;
use floway_json::{Json, JsonObject, Text, decode_forgiving_base64, encode_base64, json, json_object};

use crate::common::media_type::MediaType;
use crate::common::{
    FileContent, HttpMultipartPart, HttpRequestBody, PartValue, UploadedFile, parse_base64_image_data_url,
};

#[derive(Debug, Clone, PartialEq)]
pub enum ImagesEditsSource {
    Upload(UploadedFile),
    /// A reference whose `image_url` is a data URL.
    Inline(JsonObject),
    /// Any other reference.
    Reference(JsonObject),
}

/// An edit in one authoritative representation. Multipart needs upload-like
/// sources without extra reference fields and scalar parameters; every other
/// request goes out as JSON, with uploaded files as data URLs.
#[derive(Debug, Clone, PartialEq)]
pub struct ImagesEditsRequest {
    pub images: Vec<ImagesEditsSource>,
    pub mask: Option<ImagesEditsSource>,
    pub parameters: JsonObject,
}

impl ImagesEditsSource {
    /// The image as a file, unless it is only pointed at or states more.
    pub fn to_uploaded_file(&self, index: usize) -> Option<UploadedFile> {
        let reference = match self {
            Self::Upload(file) => return Some(file.clone()),
            Self::Reference(_) => return None,
            // A multipart field has no room for more than the image.
            Self::Inline(reference) if reference.keys().any(|key| key != "image_url") => return None,
            Self::Inline(reference) => reference,
        };
        let (media_type, content) = match reference.get("image_url")?.as_text()? {
            Text::Inline(url) => {
                let url = parse_base64_image_data_url(url)?;
                let bytes = decode_forgiving_base64(url.base64).ok()?;
                (url.mime_type, FileContent::Bytes(Bytes::from(bytes)))
            }
            url @ Text::Lazy(_) => {
                let matched = url.match_inline_data_url_prefix()?;
                let mime_type = MediaType::parse(&matched.mime_type).filter(MediaType::is_image)?;
                let Text::Lazy(lazy) = &matched.rest else { return None };
                let byte_length = lazy.strict_binary_base64_decoded_byte_length()?;
                let content = FileContent::LazyBase64 {
                    text: matched.rest,
                    byte_length,
                };
                (mime_type.essence().to_owned(), content)
            }
        };
        Some(UploadedFile {
            name: format!("image-{index}"),
            media_type,
            content,
        })
    }

    fn to_json_reference(&self) -> Json {
        let file = match self {
            Self::Upload(file) => file,
            Self::Inline(reference) | Self::Reference(reference) => return reference.clone().into(),
        };
        let header = Text::from(format!("data:{};base64,", file.media_type));
        let url = match &file.content {
            FileContent::Bytes(bytes) => Text::concat([&header, &encode_base64(bytes).into()]),
            FileContent::LazyBase64 { text, .. } => Text::concat([&header, text]),
        };
        json!({ "image_url": url })
    }
}

/// The form field of a scalar parameter.
fn form_value(value: &Json) -> Option<String> {
    match value {
        Json::Text(_) => value.as_str().map(str::to_owned),
        Json::Bool(value) => Some(value.to_string()),
        Json::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

impl ImagesEditsRequest {
    pub fn serialize_json(&self, model: &str) -> Json {
        let images = self.images.iter().map(ImagesEditsSource::to_json_reference);
        json_object! {
            ..&self.parameters,
            "images": images.collect::<Vec<_>>(),
            "mask"?: self.mask.as_ref().map(ImagesEditsSource::to_json_reference),
            "model": model,
        }
        .into()
    }

    fn multipart(&self, model: &str) -> Option<Vec<HttpMultipartPart>> {
        let part = |name: &str, value| HttpMultipartPart {
            name: name.to_owned(),
            value,
            content_type: None,
        };
        let mut parts = Vec::new();
        for (name, value) in &self.parameters {
            parts.push(part(name, PartValue::Text(form_value(value)?)));
        }
        let field = if self.images.len() == 1 { "image" } else { "image[]" };
        for (index, image) in self.images.iter().enumerate() {
            parts.push(part(field, PartValue::File(image.to_uploaded_file(index)?)));
        }
        if let Some(mask) = &self.mask {
            parts.push(part("mask", PartValue::File(mask.to_uploaded_file(self.images.len())?)));
        }
        parts.push(part("model", PartValue::Text(model.to_owned())));
        Some(parts)
    }

    pub fn serialize(&self, model: &str) -> HttpRequestBody {
        match self.multipart(model) {
            Some(parts) => HttpRequestBody::Multipart(parts),
            None => HttpRequestBody::Json(self.serialize_json(model)),
        }
    }
}
