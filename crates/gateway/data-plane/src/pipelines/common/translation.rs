//! Port of `pipelines/common/lib/translate-error.ts`.

use floway_gateway_contracts::dump::DumpTargetApi;
use floway_json::{Json, string};
use floway_protocols::common::BufferedHttpBody;
use floway_upstream_runtime::body::body_snippet;
use floway_upstream_runtime::{OperationError, ResponseHead};

use super::errors::body_text;
use super::failover::{Attempted, TranslationRecord};
use super::response::body_bytes;

/// What a client is told of an error that has no translation.
#[derive(Clone, Copy)]
pub struct FallbackError {
    pub body: fn(status: u16, message: &str) -> Json,
    /// The message for an upstream that gave none.
    pub empty_message: &'static str,
}

/// `translateUpstreamError`: an attempt that failed upstream, whose error is in
/// another protocol than the client's.
pub fn translate_upstream_error<T>(
    error: OperationError,
    target_api: DumpTargetApi,
    translate: impl FnOnce(u16, &Json) -> Option<(u16, Json)>,
    fallback: Option<FallbackError>,
) -> Attempted<T> {
    let (head, body, is_stated) = match error {
        OperationError::Protocol { head, error } => (head, BufferedHttpBody::Json(error), true),
        OperationError::Raw { head, body } => (head, body, false),
        error @ (OperationError::Transport { .. } | OperationError::Internal(_)) => {
            return Attempted {
                outcome: Err(error),
                translation: Some(TranslationRecord {
                    target_api,
                    error: None,
                }),
            };
        }
    };
    let sent = !matches!(body, BufferedHttpBody::None);
    let translation = Some(TranslationRecord {
        target_api,
        error: Some((
            head.status,
            head.headers.to_wire(),
            sent.then(|| body_bytes(body.clone())),
        )),
    });
    let translated = match &body {
        BufferedHttpBody::Json(body) => translate(head.status, body),
        _ => None,
    };
    let restated = translated.or_else(|| {
        let fallback = fallback?;
        let message = match &body {
            BufferedHttpBody::Text(text) => string::trim(text).to_owned(),
            body if is_stated => body_text(body),
            body => body_snippet(body),
        };
        let message = match message.as_str() {
            "" => fallback.empty_message,
            message => message,
        };
        Some((head.status, (fallback.body)(head.status, message)))
    });
    let outcome = Err(match restated {
        Some((status, error)) => OperationError::Protocol {
            head: ResponseHead {
                status,
                headers: head.headers,
            },
            error,
        },
        None => OperationError::Raw { head, body },
    });
    Attempted { outcome, translation }
}
