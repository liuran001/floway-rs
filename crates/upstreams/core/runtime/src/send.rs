//! Port of `upstreams/core/runtime/src/http/send.ts` and the `send-http` and
//! `read-http-response` stages.
//!
//! The TS capture shares one read of a streamed request body with the wire.
//! Here it opens the body again, which costs another read of local files.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use async_stream::try_stream;
use bytes::Bytes;
use floway_http::{
    BodyStream, FetchRequest, HttpError, HttpHeaders, ResponseBody, find_body_source_error, is_failover_transport_error,
};
use floway_protocols::common::media_type::MediaType;
use floway_protocols::common::{BufferedHttpBody, SseParser, SseReadable};
use floway_upstream_shared::record::UpstreamSnapshot;
use futures_util::{FutureExt, Stream, StreamExt};
use tokio_util::task::TaskTracker;

use crate::body::{parse_buffered_body, serialize_request_body};
use crate::error::{OperationError, StreamFailure};
use crate::http::{CapturedRequest, HttpCaptureRecorder, OutboundHttpRequest, ResponseHead};
use crate::services::UpstreamServices;

/// How an upstream answered a request.
#[derive(Debug)]
pub struct Exchange<T = RawResponse> {
    pub outcome: Result<T, OperationError>,
    /// When the upstream was dialed, however that ended.
    pub dial_started_at: Option<Instant>,
}

impl<T> Exchange<T> {
    /// A failure before anything was dialed.
    pub fn undialed(error: OperationError) -> Self {
        Self {
            outcome: Err(error),
            dial_started_at: None,
        }
    }
}

#[derive(Debug)]
pub struct RawResponse {
    pub head: ResponseHead,
    pub body: ResponseBody,
    background: TaskTracker,
}

/// `sendHttp`. Dropping the future or the response's body cancels the
/// exchange.
pub async fn send_http(
    services: &UpstreamServices,
    upstream: &UpstreamSnapshot,
    request: OutboundHttpRequest,
) -> Exchange {
    let OutboundHttpRequest {
        url,
        method,
        mut headers,
        body,
    } = request;
    let body = match serialize_request_body(body, &mut headers, &services.files) {
        Ok(body) => body,
        Err(error) => return Exchange::undialed(OperationError::Internal(error)),
    };
    let mut recorder = services.capture.as_ref().map(|capture| {
        capture.begin(CapturedRequest {
            upstream_id: &upstream.id,
            url: &url,
            method,
            headers: &headers,
            body: body.clone(),
        })
    });
    let fetcher = services.http.fetcher(upstream);
    let request = FetchRequest {
        url,
        method: method.to_owned(),
        headers: headers.to_request(),
        body,
    };
    let dial_started_at = Some(Instant::now());
    let outcome = match fetcher.fetch(request).await {
        Ok(response) => {
            let head = ResponseHead {
                status: response.status,
                headers: HttpHeaders::from_response(&response.headers),
            };
            if let Some(recorder) = &mut recorder {
                recorder.response(&head);
            }
            let body = match recorder {
                Some(recorder) if response.body.is_empty_body() => {
                    recorder.finish();
                    response.body
                }
                Some(recorder) => ResponseBody::from_stream(Box::pin(Recorded {
                    body: response.body.into_stream(),
                    recorder: Some(recorder),
                })),
                None => response.body,
            };
            Ok(RawResponse {
                head,
                body,
                background: services.background.clone(),
            })
        }
        Err(error) => {
            if let Some(recorder) = recorder {
                recorder.fail(find_body_source_error(&error).unwrap_or(&error));
            }
            Err(if is_failover_transport_error(&error) {
                OperationError::transport(error)
            } else {
                OperationError::Internal(error.into())
            })
        }
    };
    Exchange {
        outcome,
        dial_started_at,
    }
}

/// A response body whose bytes the capture gets to see.
struct Recorded {
    body: BodyStream,
    recorder: Option<Box<dyn HttpCaptureRecorder>>,
}

impl Stream for Recorded {
    type Item = Result<Bytes, HttpError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let Poll::Ready(step) = self.body.poll_next_unpin(cx) else {
            return Poll::Pending;
        };
        match &step {
            Some(Ok(chunk)) => {
                if let Some(recorder) = &mut self.recorder {
                    recorder.chunk(chunk);
                }
            }
            Some(Err(error)) => {
                if let Some(recorder) = self.recorder.take() {
                    recorder.fail(error);
                }
            }
            None => {
                if let Some(recorder) = self.recorder.take() {
                    recorder.finish();
                }
            }
        }
        Poll::Ready(step)
    }
}

type Frames = Pin<Box<dyn Stream<Item = Result<SseReadable, StreamFailure>> + Send>>;

/// The frames of an event stream.
pub struct SseStream {
    frames: Frames,
    background: TaskTracker,
}

/// How long to wait for the end of a body whose protocol has already ended.
const MAX_REST: Duration = Duration::from_secs(5);

impl SseStream {
    /// Reads the rest of the body, of which the protocol has no use. The
    /// connection serves other requests only once a body is read to its end,
    /// and the capture says whether it was. Nobody waits for that.
    pub fn finish(self) {
        let Self { mut frames, background } = self;
        // The end mostly came with the last event.
        while let Some(next) = frames.next().now_or_never() {
            if !matches!(next, Some(Ok(_))) {
                return;
            }
        }
        background.spawn(tokio::time::timeout(MAX_REST, async move {
            while let Some(Ok(_)) = frames.next().await {}
        }));
    }
}

impl Stream for SseStream {
    type Item = Result<SseReadable, StreamFailure>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.frames.poll_next_unpin(cx)
    }
}

pub enum FramedBody {
    Sse(SseStream),
    Buffered(BufferedHttpBody),
}

impl std::fmt::Debug for FramedBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sse(_) => f.write_str("Sse"),
            Self::Buffered(body) => body.fmt(f),
        }
    }
}

/// A response whose body is read by its status and content type. Only
/// successful ones have event streams.
#[derive(Debug)]
pub struct FramedResponse {
    pub head: ResponseHead,
    pub body: FramedBody,
}

/// `readHttpResponseStage`.
pub async fn read_response(response: RawResponse) -> Result<FramedResponse, OperationError> {
    let RawResponse { head, body, background } = response;
    let is_event_stream = head
        .content_type()
        .and_then(MediaType::parse)
        .is_some_and(|media| media.is_event_stream());
    let body = if body.is_empty_body() {
        FramedBody::Buffered(BufferedHttpBody::None)
    } else if head.is_success() && is_event_stream {
        FramedBody::Sse(SseStream {
            frames: read_sse(body.into_stream()),
            background,
        })
    } else {
        match body.collect().await {
            Ok(bytes) => FramedBody::Buffered(parse_buffered_body(bytes, head.content_type())),
            Err(error) => return Err(OperationError::after_head(&head, error)),
        }
    };
    Ok(FramedResponse { head, body })
}

/// `decodeSSEFrames`.
fn read_sse(mut body: BodyStream) -> Frames {
    Box::pin(try_stream! {
        let mut parser = SseParser::new();
        let mut frames = Vec::new();
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(|error| StreamFailure::Transport(error.into()))?;
            parser.feed(&chunk, &mut frames);
            for frame in frames.drain(..) {
                yield frame;
            }
        }
        parser.finish(&mut frames);
        for frame in frames {
            yield frame;
        }
    })
}

/// Sends `request` and reads the response up to where its operation decodes
/// it.
pub async fn exchange(
    services: &UpstreamServices,
    upstream: &UpstreamSnapshot,
    request: OutboundHttpRequest,
) -> Exchange<FramedResponse> {
    let sent = send_http(services, upstream, request).await;
    Exchange {
        outcome: match sent.outcome {
            Ok(response) => read_response(response).await,
            Err(error) => Err(error),
        },
        dial_started_at: sent.dial_started_at,
    }
}

/// Used by [`UpstreamServices`] implementations in tests and probes.
pub type SharedFetcher = Arc<dyn floway_http::Fetcher>;
