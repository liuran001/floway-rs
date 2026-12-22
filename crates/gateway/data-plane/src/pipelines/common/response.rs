//! What a route takes and answers. Port of the inbound half of
//! `pipelines/common/space.ts`, `lib/http-response.ts` and the `encode-http`
//! stage.

use std::pin::Pin;
use std::sync::Arc;

use anyhow::Error;
use bytes::Bytes;
use floway_gateway_runtime::AuthFailure;
use floway_http::HttpHeaders;
use floway_json::Json;
use floway_protocols::common::media_type::MediaType;
use floway_protocols::common::{BufferedHttpBody, HttpRequestBody};
use floway_upstream_runtime::ResponseHead;
use futures_util::Stream;

use super::errors::filter_response_headers;

/// A request as the routes see it.
pub struct InboundRequest {
    pub uri: http::Uri,
    /// Without Floway's credentials.
    pub headers: Arc<HttpHeaders>,
    pub body: HttpRequestBody,
}

/// The bytes of an event stream. An error breaks the connection off.
pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, Error>> + Send>>;

pub enum InboundBody {
    Buffered(BufferedHttpBody),
    Events(ByteStream),
}

pub struct InboundResponse {
    pub head: ResponseHead,
    pub body: InboundBody,
}

/// Failures of a request outside its route: Floway failed before it had a
/// response, or the client did not say who it is.
pub enum HostError<'e> {
    Panic(&'e Error),
    Unauthorized(&'e AuthFailure),
}

/// `jsonErrorHttpResponse`.
pub fn json_response(status: u16, body: Json) -> InboundResponse {
    InboundResponse::json(
        ResponseHead {
            status,
            headers: HttpHeaders::from_iter([("content-type", "application/json")]),
        },
        body,
    )
}

impl InboundResponse {
    /// A JSON body, whose content type stays if it is one of JSON.
    pub fn json(mut head: ResponseHead, body: Json) -> Self {
        filter_response_headers(&mut head.headers);
        let announced = head.content_type().and_then(MediaType::parse);
        if !announced.is_some_and(|media| media.is_json()) {
            head.headers.set("content-type", "application/json");
        }
        Self {
            head,
            body: InboundBody::Buffered(BufferedHttpBody::Json(body)),
        }
    }

    /// A body of another kind.
    pub fn buffered(mut head: ResponseHead, body: BufferedHttpBody) -> Self {
        if let BufferedHttpBody::Json(body) = body {
            return Self::json(head, body);
        }
        filter_response_headers(&mut head.headers);
        Self {
            head,
            body: InboundBody::Buffered(body),
        }
    }

    /// `sseResponseHeaders`. `committed` streams were promised before the
    /// upstream answered, so proxies must not hold them back.
    pub fn events(mut head: ResponseHead, committed: bool, events: ByteStream) -> Self {
        filter_response_headers(&mut head.headers);
        head.headers.remove("content-type");
        head.headers.append("content-type", "text/event-stream; charset=utf-8");
        head.headers.set("cache-control", "no-cache");
        if committed {
            head.headers.set("x-accel-buffering", "no");
        }
        Self {
            head,
            body: InboundBody::Events(events),
        }
    }
}

/// `serializeBufferedHttpResponseBody`.
pub fn body_bytes(body: BufferedHttpBody) -> Bytes {
    match body {
        BufferedHttpBody::None => Bytes::new(),
        BufferedHttpBody::Json(value) => value.stringify().expect("a response body holds no spilled text").into(),
        BufferedHttpBody::Text(text) => match floway_json::string::to_well_formed(&text) {
            std::borrow::Cow::Borrowed(_) => text.into(),
            std::borrow::Cow::Owned(text) => text.into(),
        },
        BufferedHttpBody::Bytes(bytes) => bytes,
    }
}
