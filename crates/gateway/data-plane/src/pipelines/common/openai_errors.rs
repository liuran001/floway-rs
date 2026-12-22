//! Port of `pipelines/common/lib/openai-errors.ts`.

use anyhow::Error;
use floway_gateway_dump::DumpAccumulator;
use floway_gateway_runtime::DebugError;
use floway_json::{Json, json, string};
use floway_protocols::common::{Frame, HttpRequestBody, OpenAIErrorExtra, SseFrame, SseWritable, openai_error_body};
use floway_upstream_runtime::{OperationError, StreamFailure};

use super::errors::{panic_status, protocol_error, render_operation_error};
use super::response::{HostError, InboundResponse, json_response};
use super::services::Services;
use super::take_model;

/// `openaiErrorBody` of an `invalid_request_error`.
pub fn invalid_request(message: &str, extra: OpenAIErrorExtra) -> Json {
    openai_error_body(message, "invalid_request_error", extra)
}

/// `internalDebugErrorFields`.
pub fn debug_fields(debug: DebugError) -> Json {
    json!({
        "name": debug.name,
        "stack": debug.stack,
        "cause"?: debug.cause,
    })
}

/// `openaiInternalErrorPayload`.
pub fn openai_internal_error(error: &Error) -> Json {
    let debug = DebugError::new(error);
    json!({
        "error": json!({
            "type": "internal_error",
            "message": debug.message.clone(),
            "provider_specific_fields": debug_fields(debug),
        }),
    })
}

/// `renderOpenAIHostError`.
pub fn render_openai_host_error(error: HostError<'_>) -> InboundResponse {
    match error {
        HostError::Panic(error) => json_response(panic_status(error), openai_internal_error(error)),
        HostError::Unauthorized(failure) => {
            let extra = OpenAIErrorExtra {
                code: Some(Some(failure.reason.as_str().to_owned())),
                ..OpenAIErrorExtra::default()
            };
            json_response(401, openai_error_body(failure.message, "authentication_error", extra))
        }
    }
}

/// `localApiError`.
pub fn local_api_error(status: u16, message: &str, extra: OpenAIErrorExtra) -> OperationError {
    protocol_error(status, invalid_request(message, extra))
}

/// A model nobody offers.
pub fn missing_model(model: &str) -> OperationError {
    let message = format!("Model {model} is not available on any configured upstream.");
    local_api_error(404, &message, OpenAIErrorExtra::default())
}

/// Answers a request that is refused before it has a model.
pub fn refuse(services: &Services, message: &str) -> InboundResponse {
    if let Some(dump) = &services.dump {
        dump.gateway_error();
    }
    json_response(400, invalid_request(message, OpenAIErrorExtra::default()))
}

/// The model a request names and the rest of its body.
pub fn read_model_request(
    services: &Services,
    protocol: &str,
    body: HttpRequestBody,
) -> Result<(String, Json), InboundResponse> {
    let invalid = |what: &str| refuse(services, &format!("{protocol} request body must {what}."));
    let HttpRequestBody::Json(mut body) = body else {
        return Err(invalid("be valid JSON"));
    };
    let Some(payload) = body.as_object_mut() else {
        return Err(invalid("be an object"));
    };
    match take_model(payload) {
        Some(model) => Ok((model, body)),
        None => Err(invalid("include a model string")),
    }
}

/// `openaiUnsupportedUpstreamError`.
pub fn openai_unsupported_upstream(operation: &str, kind: &str) -> OperationError {
    let extra = OpenAIErrorExtra {
        code: Some(Some("model_not_supported".to_owned())),
        ..OpenAIErrorExtra::default()
    };
    let message = format!("Upstream kind '{kind}' does not support operation '{operation}'.");
    local_api_error(400, &message, extra)
}

/// `wrapNonJsonApiError`.
pub fn wrap_api_error(text: &str, status: u16) -> Json {
    let message = match string::trim(text) {
        "" => format!("Upstream returned HTTP {status}"),
        text => text.to_owned(),
    };
    json!({ "error": json!({ "message": message, "type": "api_error" }) })
}

/// `encodeOpenAISseFailure`. The OpenAI SDK throws on a top-level error
/// object, including in unnamed SSE data.
/// <https://github.com/openai/openai-node/blob/d77cf24d9f3885739c6cba76bc009abf0ab97428/src/core/streaming.ts#L56-L73>
pub fn openai_sse_failure(error: &Error, dump: Option<&DumpAccumulator>) -> SseWritable {
    let payload = openai_internal_error(error);
    let data = payload.stringify().expect("an error holds no spilled text");
    if let Some(dump) = dump {
        dump.frame(&Frame::Event(payload));
    }
    SseWritable::Event(SseFrame::new(data))
}

/// `operationErrorToOpenAIErrorEvent`: an error that came after the client was
/// promised a stream.
pub fn openai_error_event(error: OperationError) -> Result<Json, StreamFailure> {
    let rendered = match error {
        OperationError::Transport { error, .. } => return Err(StreamFailure::Transport(error)),
        error => render_operation_error(error, wrap_api_error).map_err(StreamFailure::Internal)?,
    };
    let (head, body) = rendered;
    if body.get("error").is_some_and(|error| error.as_object().is_some()) {
        return Ok(body);
    }
    let text = body.stringify().expect("an error holds no spilled text");
    Ok(wrap_api_error(body.as_str().unwrap_or(&text), head.status))
}

/// OpenAI SDKs classify API failures by these HTTP categories.
/// <https://github.com/openai/openai-node/blob/b579bcb3e586d22269ffe6fe504653a0e05acbe8/src/core/error.ts#L60-L94>
fn classified_status(classification: &str) -> Option<u16> {
    Some(match classification {
        "invalid_request_error" | "invalid_prompt" | "content_policy_violation" | "moderation_blocked" => 400,
        "authentication_error" | "invalid_api_key" => 401,
        "permission_error" => 403,
        "not_found_error" => 404,
        "conflict_error" => 409,
        "unprocessable_entity_error" => 422,
        "rate_limit_error" | "rate_limit_exceeded" | "insufficient_quota" => 429,
        "server_error" | "internal_error" | "api_error" => 500,
        "bad_gateway" => 502,
        "overloaded_error" => 503,
        _ => return None,
    })
}

/// `openaiErrorHttpStatus`: the status of an error that came as an event, for
/// a client that gets one body. The upstream's own status comes before the
/// error's `code` and `type`.
pub fn openai_error_status(payload: &Json) -> u16 {
    let details = payload
        .get("provider_specific_fields")
        .filter(|details| details.as_object().is_some());
    let detail = |name| details.and_then(|details| details.get(name));
    let provider = detail("code")
        .and_then(|code| crate::shared::usage::number(Some(code)))
        .filter(|code| code.fract() == 0.0 && (400.0..=599.0).contains(code));
    if let Some(code) = provider {
        return code as u16;
    }
    [payload.get("code"), payload.get("type"), detail("code"), detail("type")]
        .into_iter()
        .find_map(|classification| classified_status(classification?.as_str()?))
        .unwrap_or(502)
}
