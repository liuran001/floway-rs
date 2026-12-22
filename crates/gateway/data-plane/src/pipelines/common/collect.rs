//! One body for a client that wants no stream. Port of
//! `pipelines/common/stages/collect-stream.ts`.

use anyhow::{Error, Result};
use floway_json::Json;
use floway_protocols::common::Frame;
use floway_upstream_runtime::ops::{EventStream, OperationOk, OperationResult};
use floway_upstream_runtime::{OperationError, ResponseHead, StreamFailure};
use futures_util::StreamExt;

use super::errors::stream_error;
use super::services::Services;

/// `StreamCollector`.
pub trait Collector: Send {
    fn push(&mut self, event: &Json) -> Result<()>;

    /// Whether the dump states the events rather than the body made of them.
    fn records_frames(&self) -> bool {
        true
    }

    /// The body, or the error the events stated.
    fn finish(self, services: &Services, head: &ResponseHead) -> Result<Json, OperationError>;
}

/// `collectOperationStreamResponse`: reads a response to its end. `render`
/// states the failure of a stream that broke off.
pub async fn collect(
    services: &Services,
    response: OperationResult<EventStream>,
    mut collector: impl Collector,
    render: fn(&Error) -> OperationError,
) -> OperationResult<Json> {
    let OperationOk { head, body: mut events } = response?;
    while let Some(event) = events.next().await {
        let event = match event {
            Ok(event) => event,
            Err(StreamFailure::Internal(error)) => return Err(OperationError::Internal(error)),
            Err(failure) => {
                let error = stream_error(failure);
                if let Some(dump) = &services.dump {
                    dump.failed_with(&error);
                }
                return Err(render(&error));
            }
        };
        let frame = Frame::Event(event);
        if let Some(dump) = &services.dump
            && collector.records_frames()
        {
            dump.frame(&frame);
        }
        let Frame::Event(event) = &frame else { unreachable!() };
        collector.push(event).map_err(OperationError::Internal)?;
    }
    let body = collector.finish(services, &head)?;
    Ok(OperationOk { head, body })
}
