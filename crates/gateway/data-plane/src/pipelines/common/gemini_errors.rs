//! Port of `pipelines/common/lib/gemini-errors.ts`.

use anyhow::Error;
use floway_gateway_runtime::DebugError;
use floway_json::{Json, json};
use floway_protocols::common::{google_rpc_http_status_code, google_rpc_status_for_http_status};

use super::response::{HostError, InboundResponse, json_response};

const STRUCT: &str = "type.googleapis.com/google.protobuf.Struct";

fn envelope(status: u16, message: &str, details: Option<Vec<Json>>) -> (u16, Json) {
    let code = google_rpc_http_status_code(f64::from(status));
    let error = json!({
        "code": u64::from(code),
        "message": message,
        "status": google_rpc_status_for_http_status(code).unwrap_or("INTERNAL"),
        "details"?: details,
    });
    (code, json!({ "error": error }))
}

/// `geminiRpcErrorPayload`: the Google RPC status envelope every Gemini
/// surface answers with, and its status.
/// <https://ai.google.dev/api/rest/v1beta/Status>
pub fn gemini_rpc_error(status: u16, message: &str, extension: Option<Json>) -> (u16, Json) {
    let details = extension.map(|value| vec![json!({ "@type": STRUCT, "value": value })]);
    envelope(status, message, details)
}

/// `internalGeminiRpcErrorPayload`. ProtoJSON's `Any` has the arbitrary JSON
/// of the well-known `Struct` under `value`.
/// <https://protobuf.dev/programming-guides/json/#any>
/// <https://github.com/googleapis/googleapis/blob/e09e85d32ca349e1b205514a412817a7692595c6/google/rpc/error_details.proto#L97-L104>
pub fn gemini_internal_error(status: u16, error: &Error) -> (u16, Json) {
    let debug = DebugError::new(error);
    let stack: Vec<Json> = debug.stack.split('\n').map(Json::from).collect();
    let details = vec![
        json!({ "@type": "type.googleapis.com/google.rpc.DebugInfo", "stackEntries": stack }),
        json!({
            "@type": STRUCT,
            "value": json!({ "type": "internal_error", "name": debug.name, "cause"?: debug.cause }),
        }),
    ];
    envelope(status, &debug.message, Some(details))
}

/// `renderGeminiHostError`, with the status of a failure of Floway itself.
pub fn render_gemini_host_error(error: HostError<'_>, panic_status: impl FnOnce(&Error) -> u16) -> InboundResponse {
    let (status, body) = match error {
        HostError::Panic(error) => gemini_internal_error(panic_status(error), error),
        HostError::Unauthorized(failure) => gemini_rpc_error(401, failure.message, None),
    };
    json_response(status, body)
}
