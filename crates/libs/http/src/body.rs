//! Request and response bodies.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use http_body::{Body, Frame, SizeHint};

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

/// The outbound body handed to hyper. A replayable stream is held to its
/// declared length with the messages `fetchOnStream` throws.
///
/// hyper keeps a body error only as a borrowed cause, so the typed error is
/// parked in `failure` and hyper sees the [`BodyFailed`] marker.
pub(crate) struct OutboundBody {
    state: OutboundState,
    declared: u64,
    written: u64,
    failure: FailureSlot,
}

pub(crate) type FailureSlot = Arc<std::sync::Mutex<Option<HttpError>>>;

#[derive(Debug, thiserror::Error)]
#[error("the request body failed")]
pub(crate) struct BodyFailed;

enum OutboundState {
    Empty,
    Bytes(Option<Bytes>),
    Stream(BodyStream),
    Done,
}

impl OutboundBody {
    pub(crate) fn new(body: Option<&RequestBody>, failure: FailureSlot) -> Self {
        let (state, declared) = match body {
            None => (OutboundState::Empty, 0),
            Some(RequestBody::Bytes(bytes)) => (OutboundState::Bytes(Some(bytes.clone())), bytes.len() as u64),
            Some(RequestBody::Replayable(body)) => (OutboundState::Stream(body.open()), body.content_length()),
        };
        Self {
            state,
            declared,
            written: 0,
            failure,
        }
    }

    fn fail(&mut self, error: HttpError) -> Poll<Option<Result<Frame<Bytes>, BodyFailed>>> {
        self.state = OutboundState::Done;
        *self.failure.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(error);
        Poll::Ready(Some(Err(BodyFailed)))
    }
}

impl Body for OutboundBody {
    type Data = Bytes;
    type Error = BodyFailed;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BodyFailed>>> {
        let this = self.get_mut();
        match &mut this.state {
            OutboundState::Empty | OutboundState::Done => Poll::Ready(None),
            OutboundState::Bytes(bytes) => {
                Poll::Ready(bytes.take().filter(|b| !b.is_empty()).map(|b| Ok(Frame::data(b))))
            }
            OutboundState::Stream(stream) => match stream.as_mut().poll_next(cx) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(Some(Ok(chunk))) => {
                    this.written += chunk.len() as u64;
                    if this.written > this.declared {
                        return this.fail(HttpError::Local(
                            "HTTP request body stream exceeded its declared content length".into(),
                        ));
                    }
                    Poll::Ready(Some(Ok(Frame::data(chunk))))
                }
                Poll::Ready(Some(Err(error))) => this.fail(error),
                Poll::Ready(None) => {
                    if this.written != this.declared {
                        return this.fail(HttpError::Local(
                            "HTTP request body stream ended before its declared content length".into(),
                        ));
                    }
                    this.state = OutboundState::Done;
                    Poll::Ready(None)
                }
            },
        }
    }

    fn is_end_stream(&self) -> bool {
        match &self.state {
            OutboundState::Empty | OutboundState::Done => true,
            OutboundState::Bytes(bytes) => bytes.as_ref().is_none_or(Bytes::is_empty),
            OutboundState::Stream(_) => false,
        }
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.declared)
    }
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
