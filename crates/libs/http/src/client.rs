//! `fetchOnStream`: one HTTP/1.1 request over an established stream.

use bytes::Bytes;
use futures_util::TryStreamExt;
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use http_body_util::BodyStream as HttpBodyStream;
use hyper::ext::ReasonPhrase;
use hyper_util::rt::TokioIo;

use crate::body::{FailureSlot, OutboundBody, ResponseBody};
use crate::decode::decode_content_encoding;
use crate::error::{HttpError, ProtocolErrorCode, from_hyper};
use crate::io::{BoxedIo, PrefixedIo};
use crate::request::{HttpRequest, normalize_request_head};

/// A final (non-1xx) upstream response.
#[derive(Debug)]
pub struct HttpResponse {
    pub status: u16,
    /// The reason phrase exactly as received.
    pub status_text: String,
    pub headers: HeaderMap,
    pub body: ResponseBody,
}

/// Run `request` over `stream` and parse the response. `prefix` is written
/// ahead of the request head in the same write. The connection is
/// single-use (`Connection: close`) and closes once the body is read to its
/// end or dropped.
pub async fn fetch_on_stream(
    stream: BoxedIo,
    request: &HttpRequest,
    prefix: Option<Bytes>,
) -> Result<HttpResponse, HttpError> {
    let headers = normalize_request_head(request)?;

    let method = Method::from_bytes(request.method.as_bytes()).map_err(|error| HttpError::Local(error.to_string()))?;
    let mut builder = http::Request::builder().method(method).uri(request.path.as_str());
    let header_map = builder.headers_mut().expect("a fresh builder holds no error");
    for (name, value) in &headers {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|error| HttpError::Local(error.to_string()))?;
        let value = HeaderValue::from_bytes(value.as_bytes()).map_err(|error| HttpError::Local(error.to_string()))?;
        header_map.append(name, value);
    }
    let failure = FailureSlot::default();
    let outbound = builder
        .body(OutboundBody::new(request.body.as_ref(), failure.clone()))
        .map_err(|error| HttpError::Local(error.to_string()))?;

    let io = TokioIo::new(PrefixedIo::new(stream, prefix));
    let (mut sender, connection) = hyper::client::conn::http1::Builder::new()
        .handshake::<_, OutboundBody>(io)
        .await
        .map_err(from_hyper)?;
    tokio::spawn(async move {
        // Errors surface through the response or its body.
        let _ = connection.await;
    });

    let response = sender.send_request(outbound).await.map_err(|error| {
        // A body failure is the cause, whatever hyper reports around it.
        failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .unwrap_or_else(|| from_hyper(error))
    })?;
    to_response(response)
}

fn to_response(response: http::Response<hyper::body::Incoming>) -> Result<HttpResponse, HttpError> {
    let (parts, incoming) = response.into_parts();
    let status = parts.status.as_u16();
    if !(200..=599).contains(&status) {
        return Err(HttpError::protocol(
            ProtocolErrorCode::BadStatusLine,
            format!("status {status} is outside the Web Response constructible range 200..599"),
            Some("WHATWG Fetch §response-class"),
        ));
    }
    let status_text = parts
        .extensions
        .get::<ReasonPhrase>()
        .map(|reason| String::from_utf8_lossy(reason.as_bytes()).into_owned())
        .unwrap_or_else(|| parts.status.canonical_reason().unwrap_or("").to_owned());
    let mut headers = parts.headers;
    // Framing is undone here, so its header goes with it, as the TS parser
    // drops it once it has decoded the chunks.
    headers.remove(http::header::TRANSFER_ENCODING);

    // RFC 9110 §15.3.5, §15.4.5: 204 and 304 carry no body.
    if parts.status == StatusCode::NO_CONTENT || parts.status == StatusCode::NOT_MODIFIED {
        drop(incoming);
        return Ok(HttpResponse {
            status,
            status_text,
            headers,
            body: ResponseBody::empty(),
        });
    }

    let raw = Box::pin(
        HttpBodyStream::new(incoming)
            .try_filter_map(|frame| async move { Ok(frame.into_data().ok()) })
            .map_err(from_hyper),
    );
    let body = decode_content_encoding(raw, &mut headers)?;
    Ok(HttpResponse {
        status,
        status_text,
        headers,
        body: ResponseBody::from_stream(body),
    })
}
