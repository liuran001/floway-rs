//! Port of `pipelines/common/lib/{translate-error,translate-stream}.ts`.

use floway_gateway_contracts::dump::DumpTargetApi;
use floway_json::{Json, string};
use floway_protocols::common::{BufferedHttpBody, Frame};
use floway_translate::images::ImageEvents;
use floway_translate::{EventTranslator, TranslateError};
use floway_upstream_runtime::body::body_snippet;
use floway_upstream_runtime::{OperationError, ResponseHead, StreamFailure};

use super::errors::body_text;
use super::failover::{Attempted, TranslationRecord};
use super::response::body_bytes;
use super::services::Services;
use super::transform::Transform;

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

/// Makes the events of the client's protocol out of the upstream's.
pub trait Translator: Send + 'static {
    fn accept(&mut self, frame: &Frame, out: &mut Vec<Frame>) -> Result<(), TranslateError>;
    fn finish(&mut self, out: &mut Vec<Frame>) -> Result<(), TranslateError>;
    fn is_finished(&self) -> bool;
}

macro_rules! translator {
    ($($translator:ty),*) => {$(
        impl Translator for $translator {
            fn accept(&mut self, frame: &Frame, out: &mut Vec<Frame>) -> Result<(), TranslateError> {
                self.accept(frame, out)
            }

            fn finish(&mut self, out: &mut Vec<Frame>) -> Result<(), TranslateError> {
                self.finish(out)
            }

            fn is_finished(&self) -> bool {
                self.is_finished()
            }
        }
    )*};
}

translator!(EventTranslator, ImageEvents);

/// `bridgeTranslatedStream`.
pub struct Bridge<T> {
    services: Services,
    events: T,
    frames: Vec<Frame>,
}

impl<T: Translator> Bridge<T> {
    pub fn new(services: &Services, events: T) -> Self {
        Self {
            services: services.clone(),
            events,
            frames: Vec::new(),
        }
    }

    /// Passes the events on that were made, whether or not making more failed.
    fn pass(&mut self, made: Result<(), TranslateError>, out: &mut Vec<Json>) -> Result<(), StreamFailure> {
        out.extend(self.frames.drain(..).filter_map(|frame| match frame {
            Frame::Event(event) => Some(event),
            Frame::Done => None,
        }));
        made.map_err(|error| StreamFailure::Internal(error.into()))
    }

    fn accept(&mut self, frame: &Frame, out: &mut Vec<Json>) -> Result<(), StreamFailure> {
        if let Some(dump) = &self.services.dump {
            dump.upstream_frame(frame);
        }
        let made = self.events.accept(frame, &mut self.frames);
        self.pass(made, out)
    }
}

impl<T: Translator> Transform for Bridge<T> {
    fn event(&mut self, event: Json, out: &mut Vec<Json>) -> Result<(), StreamFailure> {
        self.accept(&Frame::Event(event), out)
    }

    fn end(&mut self, out: &mut Vec<Json>) -> Result<(), StreamFailure> {
        self.accept(&Frame::Done, out)?;
        let made = self.events.finish(&mut self.frames);
        self.pass(made, out)
    }

    fn is_finished(&self) -> bool {
        self.events.is_finished()
    }
}
