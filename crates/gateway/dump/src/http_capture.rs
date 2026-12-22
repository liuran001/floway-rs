//! Records the exchanges with upstreams that one request makes. Port of
//! `gateway/dump/src/http-capture.ts`.
//!
//! Request bodies are not copied: they are immutable, and those in files are
//! read again when the dump is written.

use std::error::Error;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bytes::{Bytes, BytesMut};
use floway_gateway_contracts::dump::REDACTED_HEADER_VALUE;
use floway_http::{HttpHeaders, RequestBody};
use floway_upstream_runtime::http::{CapturedRequest, HttpCapture, HttpCaptureRecorder, ResponseHead};

use crate::record::{HeaderLines, WriteExchange, WriteResponse};

struct Response {
    status: u16,
    headers: HeaderLines,
    body: BytesMut,
    complete: bool,
    error: Option<String>,
}

struct Exchange {
    /// What was sent; its response is filled in from `response`.
    sent: WriteExchange,
    response: Option<Response>,
}

#[derive(Clone, Default)]
pub(crate) struct Exchanges(Arc<Mutex<Vec<Exchange>>>);

impl Exchanges {
    fn lock(&self) -> MutexGuard<'_, Vec<Exchange>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn last_upstream_id(&self) -> Option<String> {
        self.lock().last().map(|exchange| exchange.sent.upstream_id.clone())
    }

    /// Takes the exchanges as they stand. What an upstream still answers to
    /// one that was left is not kept.
    pub(crate) fn take(&self) -> Vec<WriteExchange> {
        self.lock()
            .iter_mut()
            .map(|exchange| WriteExchange {
                response: exchange.response.take().map(|response| WriteResponse {
                    status: response.status,
                    headers: response.headers,
                    body: response.body.freeze(),
                    complete: response.complete,
                    error: response.error,
                }),
                ..exchange.sent.clone()
            })
            .collect()
    }
}

/// The error with its causes.
fn error_text(error: &dyn Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        // Transparent errors repeat what they wrap.
        if !text.ends_with(&cause_text) {
            text.push_str(": ");
            text.push_str(&cause_text);
        }
        source = cause.source();
    }
    text
}

fn redact_credentials(headers: &HttpHeaders) -> HeaderLines {
    headers
        .iter()
        .map(|entry| {
            let value = entry.plain_value().unwrap_or(REDACTED_HEADER_VALUE);
            (entry.name.clone(), value.to_owned())
        })
        .collect()
}

impl HttpCapture for Exchanges {
    fn begin(&self, request: CapturedRequest<'_>) -> Box<dyn HttpCaptureRecorder> {
        let sent = WriteExchange {
            upstream_id: request.upstream_id.to_owned(),
            url: request.url.to_owned(),
            method: request.method.to_owned(),
            headers: redact_credentials(request.headers),
            body: request.body.unwrap_or(RequestBody::Bytes(Bytes::new())),
            response: None,
            error: None,
        };
        let mut exchanges = self.lock();
        exchanges.push(Exchange { sent, response: None });
        Box::new(Recorder {
            exchanges: self.clone(),
            index: exchanges.len() - 1,
            is_over: false,
        })
    }
}

struct Recorder {
    exchanges: Exchanges,
    index: usize,
    is_over: bool,
}

impl Recorder {
    fn with(&self, edit: impl FnOnce(&mut Exchange)) {
        edit(&mut self.exchanges.lock()[self.index]);
    }

    fn failed(&mut self, error: String) {
        self.is_over = true;
        self.with(|exchange| match &mut exchange.response {
            Some(response) => response.error = Some(error),
            None => exchange.sent.error = Some(error),
        });
    }
}

impl HttpCaptureRecorder for Recorder {
    fn response(&mut self, head: &ResponseHead) {
        self.with(|exchange| {
            exchange.response = Some(Response {
                status: head.status,
                headers: redact_credentials(&head.headers),
                body: BytesMut::new(),
                complete: false,
                error: None,
            });
        });
    }

    fn chunk(&mut self, chunk: &Bytes) {
        self.with(|exchange| {
            if let Some(response) = &mut exchange.response {
                response.body.extend_from_slice(chunk);
            }
        });
    }

    fn finish(mut self: Box<Self>) {
        self.is_over = true;
        self.with(|exchange| {
            if let Some(response) = &mut exchange.response {
                response.complete = true;
            }
        });
    }

    fn fail(mut self: Box<Self>, error: &(dyn Error + 'static)) {
        self.failed(error_text(error));
    }
}

/// What `AbortSignal.reason` says by default.
const ABORTED: &str = "This operation was aborted";

impl Drop for Recorder {
    fn drop(&mut self) {
        if !self.is_over {
            self.failed(ABORTED.to_owned());
        }
    }
}
