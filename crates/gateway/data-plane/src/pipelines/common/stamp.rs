//! Port of `pipelines/common/stages/stamp-response-id.ts`.

use floway_json::{Json, ObjectExt, encode_hex};
use floway_upstream_runtime::ops::{OperationOk, Reply};
use futures_util::StreamExt;

/// `prefix` and 32 random hexadecimal digits.
pub fn hex_id(prefix: &str) -> String {
    format!("{prefix}{}", encode_hex(&rand::random::<[u8; 16]>()))
}

/// `{ ...value, id }`.
pub fn with_id(mut value: Json, id: &str) -> Json {
    if let Some(object) = value.as_object_mut() {
        object.set("id", id);
    }
    value
}

/// Gives a response an ID of Floway's own. One response may be put together
/// from several of upstreams, after failover, translation or hosted tools.
/// Errors have none.
pub fn stamp_response_id(
    response: OperationOk<Reply<Json>>,
    id: &str,
    is_error: fn(&Json) -> bool,
) -> OperationOk<Reply<Json>> {
    let body = match response.body {
        Reply::Body(body) => Reply::Body(with_id(body, id)),
        Reply::Stream(events) => {
            let id = id.to_owned();
            Reply::Stream(Box::pin(events.map(move |event| {
                event.map(|event| if is_error(&event) { event } else { with_id(event, &id) })
            })))
        }
    };
    OperationOk {
        head: response.head,
        body,
    }
}
