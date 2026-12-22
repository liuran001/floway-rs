//! Event streams as clients get them. Port of
//! `pipelines/common/lib/{sse-stream,keepalive}.ts` and the
//! `encode-protocol-response` stage.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Error;
use async_stream::try_stream;
use floway_gateway_dump::DumpAccumulator;
use floway_json::Json;
use floway_protocols::common::{BufferedHttpBody, SseWritable};
use floway_upstream_runtime::ops::{EventStream, OperationOk, Reply};
use floway_upstream_runtime::{OperationError, ResponseHead, StreamFailure};
use futures_util::StreamExt;
use tokio::time::{Instant, sleep_until};

use super::early_stream::Committed;
use super::errors::{render_operation_error, stream_error};
use super::response::{ByteStream, InboundResponse};

/// `DOWNSTREAM_KEEP_ALIVE_INTERVAL_MS`.
pub const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(15);

pub fn default_keep_alive() -> SseWritable {
    SseWritable::Comment("keepalive".to_owned())
}

/// `SseStreamHandlers`: how a protocol puts events on the wire. Encoders
/// record in the dump what they send.
pub trait SseEncoder<E = Json>: Send + 'static {
    fn event(&mut self, event: E, out: &mut Vec<SseWritable>) -> Result<(), Error>;

    /// After the last event of a stream that did not break off.
    fn end(&mut self, _out: &mut Vec<SseWritable>) -> Result<(), Error> {
        Ok(())
    }

    /// The stream broke off.
    fn error(&mut self, error: &Error, out: &mut Vec<SseWritable>);
}

enum Step<E> {
    Event(E),
    Failed(StreamFailure),
    End,
    Idle,
}

/// `frameSseStream` within `withSseKeepAlive`.
pub fn encode_events<E: Send + 'static>(
    mut events: EventStream<E>,
    mut encoder: impl SseEncoder<E>,
    dump: Option<Arc<DumpAccumulator>>,
    keep_alive: SseWritable,
    flush_first: bool,
) -> ByteStream {
    Box::pin(try_stream! {
        let mut keep_alive_bytes = Vec::new();
        keep_alive.write(&mut keep_alive_bytes)?;
        let keep_alive = bytes::Bytes::from(keep_alive_bytes);
        if flush_first {
            yield keep_alive.clone();
        }

        let mut frames = Vec::new();
        let idle = sleep_until(Instant::now() + KEEP_ALIVE_INTERVAL);
        tokio::pin!(idle);
        let mut quiet_since = Instant::now();
        loop {
            // One timer serves the whole stream: it is only set again when it
            // runs out, not on every event.
            let step = tokio::select! {
                biased;
                event = events.next() => match event {
                    Some(Ok(event)) => Step::Event(event),
                    Some(Err(failure)) => Step::Failed(failure),
                    None => Step::End,
                },
                () = &mut idle => Step::Idle,
            };
            let (outcome, last) = match step {
                Step::Idle => {
                    let now = Instant::now();
                    let is_due = now >= quiet_since + KEEP_ALIVE_INTERVAL;
                    if is_due {
                        quiet_since = now;
                    }
                    idle.as_mut().reset(quiet_since + KEEP_ALIVE_INTERVAL);
                    if is_due {
                        yield keep_alive.clone();
                    }
                    continue;
                }
                Step::Event(event) => (encoder.event(event, &mut frames), false),
                Step::End => (encoder.end(&mut frames), true),
                Step::Failed(failure) => (Err(stream_error(failure)), true),
            };
            let last = match outcome {
                Ok(()) => last,
                Err(error) => {
                    if !last {
                        tracing::error!("encoding an event stream failed: {error:#}");
                    }
                    if let Some(dump) = &dump {
                        dump.failed_with(&error);
                    }
                    encoder.error(&error, &mut frames);
                    true
                }
            };
            let mut chunk = Vec::new();
            for frame in frames.drain(..) {
                frame.write(&mut chunk)?;
            }
            if !chunk.is_empty() {
                yield bytes::Bytes::from(chunk);
            }
            if last {
                return;
            }
            quiet_since = Instant::now();
        }
    })
}

/// What `createEncodeProtocolResponseStage` and `encode-http` make of a
/// response: `error` renders one that failed, `encoder` one of events.
pub fn encode_reply<T, E, X>(
    reply: Committed<T, E>,
    dump: Option<&Arc<DumpAccumulator>>,
    keep_alive: SseWritable,
    encoder: impl FnOnce() -> X,
    error: impl FnOnce(OperationError) -> Result<(ResponseHead, Json), Error>,
) -> Result<InboundResponse, Error>
where
    T: Into<BufferedHttpBody>,
    E: Send + 'static,
    X: SseEncoder<E>,
{
    let Committed { response, early } = reply;
    match response {
        Err(failure) => {
            let (head, body) = error(failure)?;
            Ok(InboundResponse::json(head, body))
        }
        Ok(OperationOk {
            head,
            body: Reply::Body(body),
        }) => Ok(InboundResponse::buffered(head, body.into())),
        Ok(OperationOk {
            head,
            body: Reply::Stream(events),
        }) => {
            let events = encode_events(events, encoder(), dump.cloned(), keep_alive, early);
            Ok(InboundResponse::events(head, early, events))
        }
    }
}

/// `renderOperationErrorResponse` for protocols that only wrap plain text.
pub fn wrapping(
    wrap: impl FnOnce(&str, u16) -> Json,
) -> impl FnOnce(OperationError) -> Result<(ResponseHead, Json), Error> {
    |error| render_operation_error(error, wrap)
}
