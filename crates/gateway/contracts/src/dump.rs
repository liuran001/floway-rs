//! Request dumps. Port of `gateway/contracts/src/dump-types.ts`,
//! `dump-schemas.ts` and `sensitive-headers.ts`. The shapes that are written
//! but never leave the process belong to `floway-gateway-dump`.

use serde::{Deserialize, Serialize, Serializer};

fn js_number_or_null<S: Serializer>(value: &Option<f64>, serializer: S) -> Result<S::Ok, S::Error> {
    value.map(floway_json::js_number).serialize(serializer)
}

/// `DumpUpstreamRef`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DumpUpstreamRef {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub hue: i64,
}

/// `DumpErrorMeta`: what went wrong with a turn. An answer that carries an
/// error says only whose it is, its status being in the metadata; any other
/// failure has its reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum DumpErrorMeta {
    Upstream,
    Gateway,
    Failed { reason: String },
}

/// `DumpTargetApi`: what a translated turn spoke to its upstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DumpTargetApi {
    AnthropicMessages,
    GeminiGenerateContent,
    #[serde(rename = "openaiResponses")]
    OpenAIResponses,
    #[serde(rename = "openaiChatCompletions")]
    OpenAIChatCompletions,
    #[serde(rename = "openaiImagesGenerations")]
    OpenAIImagesGenerations,
    #[serde(rename = "openaiImagesEdits")]
    OpenAIImagesEdits,
}

impl DumpTargetApi {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AnthropicMessages => "anthropicMessages",
            Self::GeminiGenerateContent => "geminiGenerateContent",
            Self::OpenAIResponses => "openaiResponses",
            Self::OpenAIChatCompletions => "openaiChatCompletions",
            Self::OpenAIImagesGenerations => "openaiImagesGenerations",
            Self::OpenAIImagesEdits => "openaiImagesEdits",
        }
    }
}

/// `DumpMetadata` without its upstream, which is stored as a reference: the
/// upstream may be renamed or deleted later.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PersistedDumpMetadata {
    pub id: String,
    pub started_at: i64,
    pub completed_at: i64,
    pub method: String,
    pub path: String,
    pub status: Option<i64>,
    pub model: Option<String>,
    #[serde(serialize_with = "js_number_or_null")]
    pub input_tokens: Option<f64>,
    #[serde(serialize_with = "js_number_or_null")]
    pub output_tokens: Option<f64>,
    pub request_bytes: u64,
    pub response_bytes: u64,
    pub duration_ms: i64,
    /// Absent from records older than the field.
    #[serde(default, serialize_with = "js_number_or_null")]
    pub ttft_ms: Option<f64>,
    pub error: Option<DumpErrorMeta>,
    /// `None` when the turn was not translated. Absent from records older than
    /// the field.
    #[serde(default)]
    pub target_api: Option<DumpTargetApi>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DumpMetadata {
    #[serde(flatten)]
    pub persisted: PersistedDumpMetadata,
    pub upstream: Option<DumpUpstreamRef>,
}

const SENSITIVE_HEADERS: [&str; 7] = [
    "api-key",
    "authorization",
    "cookie",
    "proxy-authorization",
    "set-cookie",
    "x-api-key",
    "x-goog-api-key",
];

pub const REDACTED_HEADER_VALUE: &str = "[redacted]";

pub fn is_sensitive_header(name: &str) -> bool {
    SENSITIVE_HEADERS
        .iter()
        .any(|sensitive| name.eq_ignore_ascii_case(sensitive))
}
