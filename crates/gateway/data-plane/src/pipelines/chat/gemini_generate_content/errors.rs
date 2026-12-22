//! Port of `gemini-generate-content/lib/errors.ts`.

use anyhow::Error;
use floway_json::{Json, json, string};
use floway_protocols::common::{BufferedHttpBody, google_rpc_http_status_code};
use floway_translate::InputError;
use floway_upstream_runtime::{OperationError, ResponseHead, StreamFailure};

use crate::pipelines::common::errors::{body_text, protocol_error};
use crate::pipelines::common::gemini_errors::{gemini_rpc_error, render_gemini_host_error};
use crate::pipelines::common::{HostError, InboundResponse};

/// `geminiGenerateContentGatewayError`.
pub fn gateway_error(status: u16, message: &str, extension: Option<Json>) -> OperationError {
    let (code, body) = gemini_rpc_error(status, message, extension);
    protocol_error(code, body)
}

/// `geminiGenerateContentInputError`.
pub fn input_error(error: InputError) -> OperationError {
    let fields = json!({ "param"?: error.param, "code"?: error.code });
    let extension = fields.as_object().is_some_and(|fields| !fields.is_empty());
    gateway_error(400, &error.message, extension.then_some(fields))
}

pub fn missing_model(model: &str) -> OperationError {
    let message = format!("Model {model} is not available on any configured upstream.");
    gateway_error(404, &message, None)
}

pub fn unsupported_model(model: &str, what: &str) -> OperationError {
    gateway_error(400, &format!("Model {model} does not support {what}."), None)
}

pub fn routing_unavailable(message: &str) -> OperationError {
    gateway_error(400, message, None)
}

pub fn unsupported_upstream(operation: &str, kind: &str) -> OperationError {
    let message = format!("Upstream kind '{kind}' does not support operation '{operation}'.");
    gateway_error(400, &message, None)
}

/// The Gemini routes answer 500 whatever failed.
pub fn render_host_error(error: HostError<'_>) -> InboundResponse {
    render_gemini_host_error(error, |_| 500)
}

/// `renderGeminiGenerateContentHttpErrorBody`.
fn restated(head: &ResponseHead, body: &BufferedHttpBody) -> (u16, Json) {
    let status = google_rpc_http_status_code(f64::from(head.status));
    let text = body_text(body);
    let message = match string::trim(&text) {
        "" => "Upstream Gemini generateContent request failed.",
        text => text,
    };
    (status, gemini_rpc_error(status, message, None).1)
}

/// `renderGeminiGenerateContentError`.
pub fn render_error(error: OperationError) -> Result<(ResponseHead, Json), Error> {
    match error {
        OperationError::Transport { error, .. } | OperationError::Internal(error) => Err(error),
        OperationError::Protocol { mut head, error } => {
            head.headers.remove("content-type");
            Ok((head, error))
        }
        OperationError::Raw {
            head,
            body: BufferedHttpBody::Json(body),
        } => Ok((head, body)),
        OperationError::Raw { mut head, body } => {
            let (status, body) = restated(&head, &body);
            head.status = status;
            head.headers.remove("content-type");
            Ok((head, body))
        }
    }
}

/// `operationErrorToGeminiGenerateContentErrorEvent`: an error that came after
/// the client was promised a stream.
pub fn error_event(error: OperationError) -> Result<Json, StreamFailure> {
    match error {
        OperationError::Transport { error, .. } => Err(StreamFailure::Transport(error)),
        OperationError::Internal(error) => Err(StreamFailure::Internal(error)),
        OperationError::Protocol { error, .. } => Ok(error),
        OperationError::Raw { head, body } => Ok(restated(&head, &body).1),
    }
}
