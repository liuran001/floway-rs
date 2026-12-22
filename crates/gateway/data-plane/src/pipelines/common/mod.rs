//! What the routes share. Port of `pipelines/common`.

pub mod collect;
pub mod dialects;
pub mod early_stream;
pub mod errors;
pub mod external_image;
pub mod failover;
pub mod gemini_errors;
pub mod image_bytes;
pub mod metering;
pub mod openai_errors;
pub mod response;
pub mod services;
pub mod sse;
pub mod stamp;
pub mod transform;
pub mod translation;

pub use collect::{Collector, collect};
pub use early_stream::{Committed, early_stream};
pub use failover::{Attempted, CandidateErrors, TranslationRecord, dispatch, resolve_candidates, run_failover};
pub use metering::{Ending, Measured, Metered, StreamMeter, UsageEntry};
pub use response::{HostError, InboundRequest, InboundResponse, json_response};
pub use services::{Environment, Services};
pub use sse::{SseEncoder, encode_reply, wrapping};
pub use transform::{Transform, transform};

use floway_json::Json;
use floway_upstream_runtime::ops::{EventStream, OperationResult, Reply};

/// What a client is answered with: events, or a JSON body.
pub type ClientReply<S = Json> = OperationResult<Reply<Json, S>>;

/// A response of events only as a [`ClientReply`].
pub fn streamed<S>(response: OperationResult<EventStream<S>>) -> ClientReply<S> {
    response.map(|ok| floway_upstream_runtime::ops::OperationOk {
        head: ok.head,
        body: Reply::Stream(ok.body),
    })
}

/// `modelId` and the payload without it, of a body that must be an object
/// naming a model.
pub fn take_model(payload: &mut floway_json::JsonObject) -> Option<String> {
    let model = payload
        .get("model")?
        .as_str()
        .filter(|model| !model.is_empty())?
        .to_owned();
    payload.shift_remove("model");
    Some(model)
}
