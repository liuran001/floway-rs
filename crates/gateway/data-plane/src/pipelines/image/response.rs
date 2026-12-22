//! Port of the `collect-stream` and `encode-protocol-response` stages of
//! `pipelines/image/openai-images`.

use std::sync::Arc;

use anyhow::{Error, Result};
use floway_gateway_dump::DumpAccumulator;
use floway_json::{Json, json};
use floway_protocols::common::{
    Frame, OpenAIErrorExtra, SseReadable, SseWritable, openai_error_body, openai_error_payload_message,
};
use floway_protocols::openai_images::{ImagesAccumulator, is_error_event};
use floway_upstream_runtime::ops::{EventStream, FramedEvent, OperationOk, OperationResult, Reply};
use floway_upstream_runtime::{OperationError, ResponseHead};
use futures_util::StreamExt;

use super::ImagesReply;
use crate::pipelines::common::errors::protocol_error;
use crate::pipelines::common::openai_errors::{
    openai_error_status, openai_internal_error, openai_sse_failure, wrap_api_error,
};
use crate::pipelines::common::sse::default_keep_alive;
use crate::pipelines::common::{
    ClientReply, Collector, Committed, InboundResponse, Services, SseEncoder, collect, encode_reply, wrapping,
};

/// `createOpenAIImagesStreamCollector`.
#[derive(Default)]
struct Body {
    accumulator: ImagesAccumulator,
    error: Option<Json>,
}

impl Collector for Body {
    fn push(&mut self, event: &Json) -> Result<()> {
        if self.error.is_some() {
            return Ok(());
        }
        if is_error_event(event) {
            self.error = Some(event.clone());
        } else {
            self.accumulator.accept(event);
        }
        Ok(())
    }

    fn records_frames(&self) -> bool {
        false
    }

    fn finish(self, services: &Services, head: &ResponseHead) -> Result<Json, OperationError> {
        let failed = |message: &str, status, error| {
            if let Some(dump) = &services.dump {
                dump.failed(message);
            }
            let headers = head.headers.clone();
            Err(OperationError::Protocol {
                head: ResponseHead { status, headers },
                error,
            })
        };
        if let Some(event) = &self.error {
            let message = openai_error_payload_message(event)
                .unwrap_or_else(|| "Image upstream stream reported an error.".to_owned());
            if let Some(error) = event.get("error").filter(|error| error.as_object().is_some()) {
                return failed(&message, openai_error_status(error), json!({ "error": error }));
            }
            let extra = OpenAIErrorExtra {
                code: Some(Some("bad_gateway".to_owned())),
                ..OpenAIErrorExtra::default()
            };
            return failed(&message, 502, openai_error_body(&message, "server_error", extra));
        }
        match self.accumulator.result() {
            Some(result) => Ok(result),
            None => {
                let message = "Image upstream stream ended without a completed image.";
                let error = openai_error_body(message, "server_error", OpenAIErrorExtra::default());
                failed(message, 502, error)
            }
        }
    }
}

/// `createCollectOpenAIImagesStreamStage`: one body for a client that wants
/// no stream.
pub async fn collected(
    services: &Services,
    response: OperationResult<ImagesReply>,
    wants_stream: bool,
) -> ClientReply<FramedEvent> {
    let OperationOk { head, body } = response?;
    let events = match body {
        Reply::Stream(events) if !wants_stream => events,
        body => return Ok(OperationOk { head, body }),
    };
    let events: EventStream = Box::pin(events.map(|event| event.map(|event| event.event)));
    let render = |error: &Error| protocol_error(502, openai_internal_error(error));
    let response = Ok(OperationOk { head, body: events });
    let collected = collect(services, response, Body::default(), render).await?;
    Ok(OperationOk {
        head: collected.head,
        body: Reply::Body(collected.body),
    })
}

struct Encoder(Option<Arc<DumpAccumulator>>);

impl SseEncoder<FramedEvent> for Encoder {
    fn event(&mut self, event: FramedEvent, out: &mut Vec<SseWritable>) -> Result<()> {
        let FramedEvent { frame, event } = event;
        out.push(match frame {
            SseReadable::Event(frame) => SseWritable::Event(frame),
            SseReadable::Raw(text) => SseWritable::Raw(text),
        });
        if let Some(dump) = &self.0 {
            let is_error = is_error_event(&event);
            dump.frame(&Frame::Event(event));
            if is_error {
                dump.failed("Upstream SSE reported an error");
            }
        }
        Ok(())
    }

    fn error(&mut self, error: &Error, out: &mut Vec<SseWritable>) {
        out.push(openai_sse_failure(error, self.0.as_deref()));
    }
}

pub fn encode(services: &Services, response: ClientReply<FramedEvent>) -> Result<InboundResponse> {
    encode_reply(
        Committed { response, early: false },
        services.dump.as_ref(),
        default_keep_alive(),
        || Encoder(services.dump.clone()),
        wrapping(wrap_api_error),
    )
}
