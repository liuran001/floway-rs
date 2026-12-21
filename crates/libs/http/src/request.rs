//! `HttpRequest` and the request-head validation of `fetchOnStream`.

use crate::body::RequestBody;
use crate::error::{HttpError, ProtocolErrorCode};
use crate::grammar::{forbidden_value_unit, is_token, json_string};

/// One request on a dialed stream.
#[derive(Clone, Debug)]
pub struct HttpRequest {
    pub method: String,
    /// Path and query string, e.g. `/v1/messages?stream=true`.
    pub path: String,
    /// Header lines in wire order; repeated names stay separate lines.
    pub headers: Vec<(String, String)>,
    pub body: Option<RequestBody>,
}

const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

fn bad_headers(message: String, rfc: &'static str) -> HttpError {
    HttpError::protocol(ProtocolErrorCode::BadHeaders, message, Some(rfc))
}

/// Validate the request head and normalize its header block, exactly as
/// `fetchOnStream` does before writing: the caller's Content-Length,
/// Transfer-Encoding and Connection lines are dropped, `Connection: close`
/// is appended, and `Content-Length` follows when there is a body.
pub(crate) fn normalize_request_head(request: &HttpRequest) -> Result<Vec<(String, String)>, HttpError> {
    if request.method.eq_ignore_ascii_case("HEAD") {
        return Err(HttpError::protocol(
            ProtocolErrorCode::HeadRequestRejected,
            "HEAD requests are not supported by this layer",
            Some("RFC 9110 §6.4.1"),
        ));
    }
    if !is_token(&request.method) {
        return Err(bad_headers(
            format!(
                "caller-supplied method is not a valid token: {}",
                json_string(&request.method)
            ),
            "RFC 9110 §9.1",
        ));
    }
    if request.path.is_empty() {
        return Err(bad_headers("caller-supplied path is empty".into(), "RFC 9112 §3.2"));
    }
    if let Some(c) = request.path.chars().map(|c| c as u32).find(|&c| c < 0x21 || c == 0x7f) {
        return Err(bad_headers(
            format!("caller-supplied path contains a forbidden byte 0x{c:02x}"),
            "RFC 9112 §3.2",
        ));
    }

    let mut headers = Vec::with_capacity(request.headers.len() + 2);
    for (name, value) in &request.headers {
        if !is_token(name) {
            return Err(bad_headers(
                format!(
                    "caller-supplied header name is not a valid token: {}",
                    json_string(name)
                ),
                "RFC 9110 §5.6.2",
            ));
        }
        if let Some(c) = forbidden_value_unit(value) {
            return Err(bad_headers(
                format!(
                    "caller-supplied header value for {} contains a forbidden control byte 0x{c:02x}",
                    json_string(name)
                ),
                "RFC 9110 §5.5",
            ));
        }
        if name.eq_ignore_ascii_case("content-length")
            || name.eq_ignore_ascii_case("transfer-encoding")
            || name.eq_ignore_ascii_case("connection")
        {
            continue;
        }
        headers.push((name.clone(), value.clone()));
    }
    headers.push(("Connection".into(), "close".into()));
    // `Number.isSafeInteger`: the TS layer refuses a length a double cannot
    // hold exactly.
    let length = request.body.as_ref().map_or(0, RequestBody::content_length);
    if length > MAX_SAFE_INTEGER {
        return Err(HttpError::Local(
            "HTTP request body content length must be a non-negative safe integer".into(),
        ));
    }
    if request.body.is_some() {
        headers.push(("Content-Length".into(), length.to_string()));
    }
    Ok(headers)
}
