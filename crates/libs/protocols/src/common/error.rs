//! Port of `common/error.ts`.

use floway_json::{Json, json};

use super::request_body::BufferedHttpBody;

pub fn is_openai_error_body(value: &Json) -> bool {
    value
        .get("error")
        .and_then(|error| error.get("message"))
        .is_some_and(|message| message.as_str().is_some())
}

pub fn decode_openai_error(body: &BufferedHttpBody) -> Option<&Json> {
    match body {
        BufferedHttpBody::Json(value) if is_openai_error_body(value) => Some(value),
        _ => None,
    }
}

#[derive(Debug, Clone, Default)]
pub struct OpenAIErrorExtra {
    pub param: Option<String>,
    /// `Some(None)` writes `null`.
    pub code: Option<Option<String>>,
}

/// `openaiErrorBody`; the usual `kind` is `invalid_request_error`.
pub fn openai_error_body(message: &str, kind: &str, extra: OpenAIErrorExtra) -> Json {
    json!({
        "error": json!({
            "message": message,
            "type": kind,
            "param"?: extra.param,
            "code"?: extra.code.map(|code| code.map_or(Json::Null, Json::from)),
        }),
    })
}

/// Google RPC status names for the HTTP error codes used by Gemini's JSON APIs.
/// <https://ai.google.dev/api/rest/v1beta/Status>
pub fn google_rpc_status_for_http_status(status: u16) -> Option<&'static str> {
    Some(match status {
        400 => "INVALID_ARGUMENT",
        401 => "UNAUTHENTICATED",
        403 => "PERMISSION_DENIED",
        404 => "NOT_FOUND",
        408 | 504 => "DEADLINE_EXCEEDED",
        409 => "ABORTED",
        429 => "RESOURCE_EXHAUSTED",
        500 => "INTERNAL",
        501 => "UNIMPLEMENTED",
        502 | 503 => "UNAVAILABLE",
        _ => return None,
    })
}

/// `status` when it is an HTTP error, else 500.
pub fn google_rpc_http_status_code(status: f64) -> u16 {
    if status.fract() == 0.0 && (400.0..=599.0).contains(&status) {
        status as u16
    } else {
        500
    }
}
