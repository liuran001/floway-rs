//! Request and response bodies.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use bytes::Bytes;
use futures_util::{Stream, StreamExt};

use crate::error::HttpError;

pub type BodyStream = Pin<Box<dyn Stream<Item = Result<Bytes, HttpError>> + Send>>;

/// `ReplayableBody`: a body that can be streamed again for every dial
/// attempt, with an exact length known up front.
pub trait ReplayableBody: Send + Sync {
    fn content_length(&self) -> u64;
    fn open(&self) -> BodyStream;
}

#[derive(Clone)]
pub enum RequestBody {
    Bytes(Bytes),
    Replayable(Arc<dyn ReplayableBody>),
}

impl RequestBody {
    pub fn content_length(&self) -> u64 {
        match self {
            Self::Bytes(bytes) => bytes.len() as u64,
            Self::Replayable(body) => body.content_length(),
        }
    }
}

impl std::fmt::Debug for RequestBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bytes(bytes) => f.debug_tuple("Bytes").field(&bytes.len()).finish(),
            Self::Replayable(body) => f.debug_tuple("Replayable").field(&body.content_length()).finish(),
        }
    }
}

/// `readReplayableBody`: collect a replayable body, holding it to its
/// declared length.
pub async fn read_replayable_body(body: &dyn ReplayableBody) -> Result<Bytes, HttpError> {
    let declared = body.content_length();
    let mut out = Vec::with_capacity(usize::try_from(declared).unwrap_or(0));
    let mut stream = body.open();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if out.len() as u64 + chunk.len() as u64 > declared {
            return Err(HttpError::Local(
                "Replayable body stream exceeded its declared content length".into(),
            ));
        }
        out.extend_from_slice(&chunk);
    }
    if out.len() as u64 != declared {
        return Err(HttpError::Local(
            "Replayable body stream ended before its declared content length".into(),
        ));
    }
    Ok(Bytes::from(out))
}

/// An upstream response body: decoded bytes, or the failure that ended it.
pub struct ResponseBody {
    inner: Option<BodyStream>,
}

impl ResponseBody {
    pub fn empty() -> Self {
        Self { inner: None }
    }

    pub fn from_stream(stream: BodyStream) -> Self {
        Self { inner: Some(stream) }
    }

    pub fn is_empty_body(&self) -> bool {
        self.inner.is_none()
    }

    pub fn into_stream(self) -> BodyStream {
        self.inner.unwrap_or_else(|| Box::pin(futures_util::stream::empty()))
    }

    pub async fn collect(self) -> Result<Bytes, HttpError> {
        let Some(mut stream) = self.inner else {
            return Ok(Bytes::new());
        };
        let mut out = Vec::new();
        while let Some(chunk) = stream.next().await {
            out.extend_from_slice(&chunk?);
        }
        Ok(Bytes::from(out))
    }

    /// `Response.text()`: whatever is not UTF-8 is replaced.
    pub async fn text(self) -> Result<String, HttpError> {
        let bytes = self.collect().await?;
        let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
        Ok(String::from_utf8_lossy(bytes).into_owned())
    }
}

impl Stream for ResponseBody {
    type Item = Result<Bytes, HttpError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.inner.as_mut() {
            None => Poll::Ready(None),
            Some(stream) => stream.as_mut().poll_next(cx),
        }
    }
}

impl std::fmt::Debug for ResponseBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.inner.is_some() {
            "ResponseBody(stream)"
        } else {
            "ResponseBody(empty)"
        })
    }
}
