//! Port of `upstreams/core/runtime/src/http/types.ts`: the parts of an
//! exchange with an upstream, and its capture.

use bytes::Bytes;
use floway_http::{BoxError, HttpHeaders, RequestBody};
use floway_protocols::common::HttpRequestBody;

#[derive(Debug, Clone)]
pub struct OutboundHttpRequest {
    pub url: String,
    pub method: &'static str,
    pub headers: HttpHeaders,
    pub body: HttpRequestBody,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ResponseHead {
    pub status: u16,
    pub headers: HttpHeaders,
}

impl ResponseHead {
    pub fn content_type(&self) -> Option<&str> {
        self.headers.get("content-type")
    }

    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

pub struct CapturedRequest<'r> {
    pub upstream_id: &'r str,
    pub url: &'r str,
    pub method: &'static str,
    pub headers: &'r HttpHeaders,
    /// Opening it again reads what the upstream is sent.
    pub body: Option<RequestBody>,
}

/// Records exchanges with upstreams.
pub trait HttpCapture: Send + Sync {
    fn begin(&self, request: CapturedRequest<'_>) -> Box<dyn HttpCaptureRecorder>;
}

/// The rest of one exchange. Dropping it before `finish` or `fail` means the
/// exchange was cancelled.
pub trait HttpCaptureRecorder: Send {
    fn response(&mut self, head: &ResponseHead);
    fn chunk(&mut self, chunk: &Bytes);
    fn finish(self: Box<Self>);
    fn fail(self: Box<Self>, error: &(dyn std::error::Error + 'static));
}

/// The upstream answered, but not as its protocol says.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct UpstreamContractError {
    pub message: String,
    pub head: ResponseHead,
    pub body_snippet: String,
    #[source]
    pub source: Option<BoxError>,
}

impl UpstreamContractError {
    pub fn new(message: impl Into<String>, head: &ResponseHead, body_snippet: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            head: head.clone(),
            body_snippet: body_snippet.into(),
            source: None,
        }
    }
}

/// `attachAnthropicBetaHeaderStage`.
pub fn set_anthropic_beta(headers: &mut HttpHeaders, flags: &[String]) {
    if flags.is_empty() {
        headers.remove("anthropic-beta");
    } else {
        headers.set("anthropic-beta", flags.join(","));
    }
}
