//! Port of `anthropic-messages/lib/errors.ts`.

use anyhow::Error;
use floway_gateway_dump::DumpAccumulator;
use floway_gateway_runtime::DebugError;
use floway_json::{Json, json, string};
use floway_protocols::anthropic_messages::AnthropicId;
use floway_protocols::common::{Frame, SseFrame, SseWritable};
use floway_translate::InputError;
use floway_upstream_runtime::{OperationError, StreamFailure};

use crate::pipelines::common::errors::{panic_status, protocol_error, render_operation_error};
use crate::pipelines::common::{HostError, InboundResponse, json_response};

/// Anthropic documents the status of each type of error, and
/// `@anthropic-ai/sdk` tells errors apart by it.
///
/// - <https://platform.claude.com/docs/en/api/errors#http-errors>
/// - <https://github.com/anthropics/anthropic-sdk-typescript/blob/e63850c48d2718df49897f5767f754b91d3d45c2/src/core/error.ts#L344-L362>
pub fn error_status(event: &Json) -> u16 {
    let kind = event.get("error").and_then(|error| error.get("type"));
    match kind.and_then(Json::as_str) {
        Some("invalid_request_error") => 400,
        Some("authentication_error") => 401,
        Some("billing_error") => 402,
        Some("permission_error") => 403,
        Some("not_found_error") => 404,
        Some("conflict_error") => 409,
        Some("request_too_large") => 413,
        Some("rate_limit_error") => 429,
        Some("api_error") => 500,
        Some("timeout_error") => 504,
        Some("overloaded_error") => 529,
        _ => 502,
    }
}

/// `anthropicMessagesErrorBody`.
pub fn error_body(kind: &str, message: &str, extension: Option<Json>) -> Json {
    json!({
        "type": "error",
        "error": json!({
            "type": kind,
            "message": message,
            "provider_specific_fields"?: extension,
        }),
        "request_id": AnthropicId::Request.id(rand::random()),
    })
}

fn invalid_request(status: u16, kind: &str, message: &str) -> OperationError {
    protocol_error(status, error_body(kind, message, None))
}

/// `anthropicMessagesInputError`.
pub fn input_error(error: InputError) -> OperationError {
    let fields = json!({ "param"?: error.param, "code"?: error.code });
    let extension = fields.as_object().is_some_and(|fields| !fields.is_empty());
    let body = error_body("invalid_request_error", &error.message, extension.then_some(fields));
    protocol_error(400, body)
}

pub fn missing_model(model: &str) -> OperationError {
    let message = format!("Model {model} is not available on any configured upstream.");
    invalid_request(404, "not_found_error", &message)
}

pub fn unsupported_model(model: &str, path: &str) -> OperationError {
    let message = format!("Model {model} does not support the {path} endpoint.");
    invalid_request(400, "invalid_request_error", &message)
}

pub fn routing_unavailable(message: &str) -> OperationError {
    invalid_request(400, "invalid_request_error", message)
}

pub fn unsupported_upstream(operation: &str, kind: &str) -> OperationError {
    let message = format!("Upstream kind '{kind}' does not support operation '{operation}'.");
    invalid_request(400, "invalid_request_error", &message)
}

fn internal_error_of_type(kind: &str, error: &Error) -> Json {
    let debug = DebugError::new(error);
    json!({
        "type": "error",
        "error": json!({
            "type": kind,
            "message": debug.message,
            "provider_specific_fields": json!({
                "name": debug.name,
                "stack": debug.stack,
                "cause"?: debug.cause,
            }),
        }),
    })
}

/// `internalAnthropicMessagesErrorPayload`.
pub fn internal_error(error: &Error) -> Json {
    internal_error_of_type("internal_error", error)
}

/// `renderAnthropicMessagesHostError`.
pub fn render_host_error(error: HostError<'_>) -> InboundResponse {
    match error {
        HostError::Panic(error) => json_response(panic_status(error), internal_error(error)),
        HostError::Unauthorized(failure) => {
            json_response(401, error_body("authentication_error", failure.message, None))
        }
    }
}

/// `wrapNonJsonAnthropicMessagesError`.
pub fn wrap_error(text: &str, status: u16) -> Json {
    let message = match string::trim(text) {
        "" => format!("Upstream returned HTTP {status}."),
        text => text.to_owned(),
    };
    error_body("api_error", &message, None)
}

/// `encodeAnthropicSseFailure`. Events have the types of errors that
/// Anthropic's bodies have.
/// <https://github.com/anthropics/anthropic-sdk-typescript/blob/3f13f60335f8bcf91a782785f4f16e4267c999ad/src/resources/shared.ts#L247-L255>
pub fn sse_failure(error: &Error, dump: Option<&DumpAccumulator>) -> SseWritable {
    let event = internal_error_of_type("api_error", error);
    let data = event.stringify().expect("an error holds no spilled text");
    if let Some(dump) = dump {
        dump.frame(&Frame::Event(event));
    }
    SseWritable::Event(SseFrame {
        event: Some("error".to_owned()),
        data,
    })
}

/// `operationErrorToAnthropicMessagesErrorEvent`: an error that came after the
/// client was promised a stream.
pub fn error_event(error: OperationError) -> Result<Json, StreamFailure> {
    let (head, body) = match error {
        OperationError::Transport { error, .. } => return Err(StreamFailure::Transport(error)),
        error => render_operation_error(error, wrap_error).map_err(StreamFailure::Internal)?,
    };
    let error = body.get("error").filter(|error| error.as_object().is_some());
    if error.is_some() && body.get("type").and_then(Json::as_str) == Some("error") {
        return Ok(body);
    }
    let text = body.stringify().expect("an error holds no spilled text");
    let message = error.and_then(|error| error.get("message")?.as_str());
    Ok(wrap_error(message.or(body.as_str()).unwrap_or(&text), head.status))
}
