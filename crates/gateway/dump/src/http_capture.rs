//! Records the exchanges with upstreams that one request makes. Port of
//! `gateway/dump/src/http-capture.ts`.
//!
//! Large bodies go into files while the request is served. The others are kept:
//! request bodies as they are, for they are immutable.

use std::error::Error;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bytes::Bytes;
use floway_gateway_contracts::dump::REDACTED_HEADER_VALUE;
use floway_http::{HttpHeaders, RequestBody};
use floway_upstream_runtime::http::{CapturedRequest, HttpCapture, HttpCaptureRecorder, ResponseHead};
use futures_util::future::join_all;

use crate::record::{HeaderLines, WriteExchange, WriteResponse};
use crate::spill::{BodyWriter, CapturedBody, DumpSession, PendingBody};
use crate::wire::content_type_of;

struct Response {
    status: u16,
    headers: HeaderLines,
    body: BodyWriter,
    complete: bool,
    error: Option<String>,
}

impl Response {
    async fn finish(self) -> WriteResponse {
        let mut error = self.error;
        WriteResponse {
            status: self.status,
            headers: self.headers,
            body: body_or_error(self.body.finish().await, &mut error),
            complete: self.complete,
            error,
        }
    }
}

struct Exchange {
    upstream_id: String,
    url: String,
    method: String,
    headers: HeaderLines,
    body: PendingBody,
    response: Option<Response>,
    error: Option<String>,
}

/// A body that could not be kept costs only itself.
fn body_or_error(body: anyhow::Result<CapturedBody>, error: &mut Option<String>) -> CapturedBody {
    body.unwrap_or_else(|failure| {
        error.get_or_insert_with(|| format!("{failure:#}"));
        CapturedBody::default()
    })
}

impl Exchange {
    /// All of it but the id of the upstream moves out.
    fn take(&mut self) -> Self {
        Self {
            upstream_id: self.upstream_id.clone(),
            url: std::mem::take(&mut self.url),
            method: std::mem::take(&mut self.method),
            headers: std::mem::take(&mut self.headers),
            body: std::mem::take(&mut self.body),
            response: self.response.take(),
            error: self.error.take(),
        }
    }

    async fn finish(self) -> WriteExchange {
        let mut error = self.error;
        WriteExchange {
            upstream_id: self.upstream_id,
            url: self.url,
            method: self.method,
            headers: self.headers,
            body: body_or_error(self.body.finish().await, &mut error),
            response: match self.response {
                Some(response) => Some(response.finish().await),
                None => None,
            },
            error,
        }
    }
}

#[derive(Clone)]
pub(crate) struct Exchanges {
    session: DumpSession,
    list: Arc<Mutex<Vec<Exchange>>>,
}

impl Exchanges {
    pub(crate) fn new(session: DumpSession) -> Self {
        Self {
            session,
            list: Arc::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Exchange>> {
        self.list.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn last_upstream_id(&self) -> Option<String> {
        self.lock().last().map(|exchange| exchange.upstream_id.clone())
    }

    /// Takes the exchanges as they stand, once their bodies are written. What
    /// an upstream still answers to one that was left is not kept.
    pub(crate) async fn take(&self) -> Vec<WriteExchange> {
        let taken: Vec<_> = self.lock().iter_mut().map(Exchange::take).collect();
        join_all(taken.into_iter().map(Exchange::finish)).await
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
        let headers = redact_credentials(request.headers);
        let body = request.body.unwrap_or(RequestBody::Bytes(Bytes::new()));
        let exchange = Exchange {
            upstream_id: request.upstream_id.to_owned(),
            url: request.url.to_owned(),
            method: request.method.to_owned(),
            body: self.session.capture_blob(body, content_type_of(&headers)),
            headers,
            response: None,
            error: None,
        };
        let mut exchanges = self.lock();
        exchanges.push(exchange);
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
            None => exchange.error = Some(error),
        });
    }
}

impl HttpCaptureRecorder for Recorder {
    fn response(&mut self, head: &ResponseHead) {
        let headers = redact_credentials(&head.headers);
        let response = Response {
            status: head.status,
            body: self.exchanges.session.writer(content_type_of(&headers)),
            headers,
            complete: false,
            error: None,
        };
        self.with(|exchange| exchange.response = Some(response));
    }

    fn chunk(&mut self, chunk: &Bytes) {
        self.with(|exchange| {
            if let Some(response) = &mut exchange.response {
                response.body.write(chunk);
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
