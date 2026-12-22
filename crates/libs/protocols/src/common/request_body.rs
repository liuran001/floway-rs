//! Port of `common/request-body.ts`.

use bytes::Bytes;
use floway_json::{Json, Text};

#[derive(Debug, Clone, PartialEq)]
pub enum FileContent {
    Bytes(Bytes),
    /// Base64 of the file, spilled at least in part.
    LazyBase64 {
        text: Text,
        byte_length: u64,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct UploadedFile {
    pub name: String,
    pub media_type: String,
    pub content: FileContent,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PartValue {
    Text(String),
    File(UploadedFile),
}

#[derive(Debug, Clone, PartialEq)]
pub struct HttpMultipartPart {
    pub name: String,
    pub value: PartValue,
    /// The part's own Content-Type header, unlike [`UploadedFile::media_type`],
    /// which falls back to `text/plain`.
    pub content_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum HttpRequestBody {
    Json(Json),
    Multipart(Vec<HttpMultipartPart>),
    Text(String),
    Bytes { bytes: Bytes, media_type: Option<String> },
    None,
}

/// A response or request body read to its end.
#[derive(Debug, Clone, PartialEq)]
pub enum BufferedHttpBody {
    Json(Json),
    Text(String),
    Bytes(Bytes),
    None,
}

impl From<Json> for BufferedHttpBody {
    fn from(value: Json) -> Self {
        Self::Json(value)
    }
}
