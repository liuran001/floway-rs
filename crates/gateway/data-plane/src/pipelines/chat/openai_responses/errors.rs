//! Port of `openai-responses/lib/errors.ts`.

use floway_json::{Json, json, json_object};
use floway_protocols::common::{OpenAIErrorExtra, openai_error_body};
use floway_protocols::openai_responses::InvalidPayload;
use floway_translate::{InputError, TranslateError};
use floway_upstream_runtime::{OperationError, StreamFailure};

use crate::pipelines::common::errors::{protocol_error, render_operation_error};
use crate::pipelines::common::openai_errors::{invalid_request, local_api_error};

/// `openaiResponsesInputErrorBody`: an error without a parameter of its own is
/// about the input.
pub fn input_error_body(message: &str, param: Option<String>, code: Option<&str>) -> Json {
    let extra = OpenAIErrorExtra {
        param: Some(param.unwrap_or_else(|| "input".to_owned())),
        code: Some(code.map(str::to_owned)),
    };
    invalid_request(message, extra)
}

pub fn invalid_payload(error: InvalidPayload) -> Json {
    input_error_body(error.message, error.param, error.code)
}

/// A body that is no JSON object.
pub fn invalid_json(message: &str) -> Json {
    json!({
        "error": json!({
            "message": message,
            "type": "invalid_request_error",
            "param": Json::Null,
            "code": "invalid_json",
        }),
    })
}

/// `openaiResponsesInputError`.
pub fn input_error(error: InputError) -> OperationError {
    let body = input_error_body(&error.message, error.param, error.code.as_deref());
    protocol_error(400, body)
}

/// What keeps a request from being lowered for an upstream.
pub fn lowering_error(error: TranslateError) -> OperationError {
    match error {
        TranslateError::Input(error) => input_error(error),
        error => OperationError::Internal(error.into()),
    }
}

pub fn unsupported_model(model: &str) -> OperationError {
    let message = format!("Model {model} does not support the /responses endpoint.");
    local_api_error(400, &message, OpenAIErrorExtra::default())
}

pub fn routing_unavailable(message: &str) -> OperationError {
    protocol_error(
        400,
        input_error_body(message, None, Some("responses_item_routing_unavailable")),
    )
}

/// `wrapNonJsonOpenAIResponsesError`.
pub fn wrap_error(text: &str, status: u16) -> Json {
    let kind = if status >= 500 {
        "server_error"
    } else {
        "invalid_request_error"
    };
    let message = match text {
        "" => format!("OpenAI Responses request failed with status {status}."),
        text => text.to_owned(),
    };
    json!({ "error": json!({ "type": kind, "code": kind, "message": message, "param": Json::Null }) })
}

/// `operationErrorToOpenAIResponsesErrorEvent`: an error that came after the
/// client was promised a stream.
pub fn error_event(error: OperationError) -> Result<Json, StreamFailure> {
    if let OperationError::Transport { error, .. } = error {
        return Err(StreamFailure::Transport(error));
    }
    let (head, body) = render_operation_error(error, wrap_error).map_err(StreamFailure::Internal)?;
    let text = |value: &Json, name: &str| value.get(name).and_then(Json::as_str).map(str::to_owned);
    let nested = body.get("error").filter(|error| error.as_object().is_some());
    let (code, message) = match nested {
        Some(error) => (
            text(error, "code").or_else(|| text(error, "type")),
            text(error, "message"),
        ),
        None => match text(&body, "message") {
            Some(message) => (text(&body, "code"), Some(message)),
            None => (None, None),
        },
    };
    let code = code.unwrap_or_else(|| format!("http_{}", head.status));
    let message = message.filter(|message| !message.is_empty()).unwrap_or_else(|| {
        let text = body.as_str().map(str::to_owned);
        text.unwrap_or_else(|| body.stringify().expect("an error holds no spilled text"))
    });
    let message = match message.as_str() {
        "" => format!("HTTP {}", head.status),
        _ => message,
    };
    let nested = nested.and_then(Json::as_object).cloned().unwrap_or_default();
    let failure = json_object!(..&nested, "code": code.as_str(), "message": message.as_str());
    Ok(json!({
        "type": "error",
        "sequence_number": 0_u64,
        "code": code,
        "message": message,
        "param": Json::Null,
        "error": failure,
    }))
}

/// `describeOpenAIResponsesSessionError`: how a request fails that refers to
/// state Floway does not have, over HTTP and over a WebSocket. Clients compare
/// the first error verbatim.
///
/// - <https://github.com/cline/cline/issues/9399>
/// - <https://github.com/microsoft/semantic-kernel/issues/13128>
/// - <https://github.com/router-for-me/CLIProxyAPI/issues/999>
/// - <https://github.com/openai/openai-agents-python/issues/2020>
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionError {
    PreviousResponseNotFound(String),
    ItemNotFound(String),
}

impl SessionError {
    pub fn describe(&self) -> (u16, Json) {
        let (status, message, param, code) = match self {
            Self::PreviousResponseNotFound(id) => (
                400,
                format!("Previous response with id '{id}' not found."),
                "previous_response_id",
                Some("previous_response_not_found"),
            ),
            Self::ItemNotFound(id) => (404, format!("Item with id '{id}' not found."), "input", None),
        };
        let extra = OpenAIErrorExtra {
            param: Some(param.to_owned()),
            code: Some(code.map(str::to_owned)),
        };
        (status, openai_error_body(&message, "invalid_request_error", extra))
    }
}

impl From<SessionError> for OperationError {
    fn from(error: SessionError) -> Self {
        let (status, body) = error.describe();
        protocol_error(status, body)
    }
}
