//! Port of `pipelines/common/lib/errors.ts`.

use anyhow::Error;
use floway_http::{HttpError, HttpHeaders, is_failover_transport_error};
use floway_json::Json;
use floway_protocols::common::BufferedHttpBody;
use floway_upstream_runtime::oauth::unshared;
use floway_upstream_runtime::ops::OperationResult;
use floway_upstream_runtime::{OperationError, ResponseHead, StreamFailure, UpstreamContractError};

/// `protocolError`: an error of Floway's own in the client's protocol.
pub fn protocol_error(status: u16, error: Json) -> OperationError {
    OperationError::Protocol {
        head: ResponseHead {
            status,
            headers: HttpHeaders::new(),
        },
        error,
    }
}

/// The contract violation that caused `error`, if one did.
pub fn contract_violation(error: &Error) -> Option<&UpstreamContractError> {
    error.downcast_ref()
}

/// `panicHttpStatus`: 502 when the upstream could not be reached or broke its
/// contract, 500 when Floway itself failed (RFC 9110 §15.6.3, §15.6.1).
pub fn panic_status(error: &Error) -> u16 {
    let error = unshared(error);
    let unreachable = error
        .downcast_ref::<HttpError>()
        .is_some_and(is_failover_transport_error);
    if unreachable || contract_violation(error).is_some() {
        502
    } else {
        500
    }
}

/// `bufferedBodyText`.
pub fn body_text(body: &BufferedHttpBody) -> String {
    match body {
        BufferedHttpBody::Json(value) => match value.as_str() {
            Some(text) => text.to_owned(),
            None => value.stringify().expect("a response body holds no spilled text"),
        },
        BufferedHttpBody::Text(text) => text.clone(),
        BufferedHttpBody::Bytes(bytes) => {
            String::from_utf8_lossy(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)).into_owned()
        }
        BufferedHttpBody::None => String::new(),
    }
}

/// Headers that intermediaries must strip, that describe transport framing
/// Floway encodes anew, or that would bind an upstream session cookie to a
/// client.
const BLOCKED_RESPONSE_HEADERS: [&str; 12] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "content-length",
    "content-encoding",
    "set-cookie",
    "set-cookie2",
];

/// `filterResponseHeaders`.
pub fn filter_response_headers(headers: &mut HttpHeaders) {
    headers.retain(|name| {
        !BLOCKED_RESPONSE_HEADERS
            .iter()
            .any(|blocked| name.eq_ignore_ascii_case(blocked))
    });
}

/// `renderOperationErrorResponse`: an upstream's error as the client gets it.
/// `wrap` puts text that is not JSON into the client's protocol. What is no
/// response at all is returned as the reason for Floway to fail.
pub fn render_operation_error(
    error: OperationError,
    wrap: impl FnOnce(&str, u16) -> Json,
) -> Result<(ResponseHead, Json), Error> {
    match error {
        OperationError::Transport { error, .. } | OperationError::Internal(error) => Err(error),
        OperationError::Protocol { mut head, error } => {
            head.headers.remove("content-type");
            Ok((head, error))
        }
        OperationError::Raw {
            head,
            body: BufferedHttpBody::Json(value),
        } => Ok((head, value)),
        OperationError::Raw { mut head, body } => {
            head.headers.remove("content-type");
            let error = wrap(&body_text(&body), head.status);
            Ok((head, error))
        }
    }
}

/// `operationStreamErrorToError`.
pub fn stream_error(failure: StreamFailure) -> Error {
    match failure {
        StreamFailure::Transport(error) | StreamFailure::Internal(error) => error,
        StreamFailure::Protocol(error) => error.into(),
    }
}

/// Passes a result on whose failure is not the upstream's.
pub fn internal<T>(result: Result<T, Error>) -> Result<T, OperationError> {
    result.map_err(OperationError::Internal)
}

/// The head of a response, however it ended.
pub fn response_head<T>(response: &OperationResult<T>) -> Option<&ResponseHead> {
    match response {
        Ok(ok) => Some(&ok.head),
        Err(OperationError::Protocol { head, .. } | OperationError::Raw { head, .. }) => Some(head),
        Err(OperationError::Transport { head, .. }) => head.as_ref(),
        Err(OperationError::Internal(_)) => None,
    }
}
