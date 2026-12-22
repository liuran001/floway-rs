//! Port of `as-source/{round-trip,error}.ts` and `service-tier.ts`: a sidecar is
//! the thought signature of a part, and authenticates all contents of a turn.

use floway_json::{Json, JsonObject, Text, json, json_object};
use floway_protocols::common::{FAST_SERVICE_TIER, google_rpc_status_for_http_status, is_fast_service_tier};

use crate::error::TranslateError;
use crate::round_trip::{SidecarOccurrence, TextPlacements, at, group_texts};
use crate::shared::{api_error, array, is_context_exceeded, require_object};

pub(super) fn is_thought(part: &Json) -> bool {
    part.get("thought") == Some(&Json::Bool(true))
}

/// The calls of a turn.
pub(super) fn calls_of(turn: &Json) -> impl Iterator<Item = &Json> {
    let contents = turn.as_array().unwrap_or_default().iter();
    let parts = contents.flat_map(|content| array(content, "parts"));
    parts.filter_map(|part| part.get("functionCall"))
}

/// The text a client shows, which it may join or split.
fn visible_text(part: &Json) -> Option<&Text> {
    part.get("text").and_then(Json::as_text).filter(|_| !is_thought(part))
}

fn joined_text(content: &Json) -> Option<Text> {
    let mut texts = array(content, "parts").iter().filter_map(visible_text).peekable();
    texts.peek()?;
    Some(Text::concat(texts))
}

/// `value.<outer>.<inner>`.
fn nested<'j>(value: &'j Json, outer: &str, inner: &str) -> Option<&'j Json> {
    value.get(outer)?.get(inner)
}

pub(super) fn sidecars(turn: &Json) -> Vec<SidecarOccurrence<'_>> {
    let contents = turn.as_array().unwrap_or_default();
    let mut out = Vec::new();
    for (content_index, content) in contents.iter().enumerate() {
        for (part_index, part) in array(content, "parts").iter().enumerate() {
            let Some(text) = part.get("thoughtSignature").and_then(Json::as_str) else {
                continue;
            };
            // The part goes if there is nothing else to it, and so does its
            // content.
            let without = move || {
                let mut contents = contents.to_vec();
                let parts = contents[content_index]
                    .as_object_mut()
                    .and_then(|content| content.get_mut("parts"))
                    .and_then(Json::as_array_mut);
                if let Some(parts) = parts {
                    let is_empty = parts[part_index].as_object_mut().is_none_or(|part| {
                        part.shift_remove("thoughtSignature");
                        part.is_empty()
                    });
                    if is_empty {
                        parts.remove(part_index);
                    }
                    if parts.is_empty() {
                        contents.remove(content_index);
                    }
                }
                contents.into()
            };
            out.push(SidecarOccurrence {
                text,
                without: Box::new(without),
            });
        }
    }
    out
}

pub(super) fn digest_material(turn: &Json) -> Result<Json, TranslateError> {
    let content = |content: &Json| {
        let mut inline_data = Vec::new();
        let mut calls = Vec::new();
        for part in array(content, "parts") {
            if let Some(data) = part.get("inlineData") {
                inline_data.push(json!({
                    "mimeType"?: data.get("mimeType"),
                    "data"?: data.get("data"),
                    "audioTranscription"?: nested(part, "audioTranscription", "text"),
                }));
            }
            if let Some(call) = part.get("functionCall") {
                calls.push(json!({
                    "id"?: call.get("id"),
                    "name"?: call.get("name"),
                    "args"?: call.get("args").map(require_object).transpose()?,
                }));
            }
        }
        Ok(json!({ "text"?: joined_text(content), "inlineData": inline_data, "functionCall": calls }))
    };
    let contents = turn.as_array().unwrap_or_default().iter().map(content);
    let contents = contents.collect::<Result<Vec<_>, TranslateError>>()?;
    Ok(json!({ "contents": contents }))
}

pub(super) fn replay_contents(turn: &Json) -> Vec<Json> {
    let mut out: Vec<Json> = Vec::new();
    for content in turn.as_array().unwrap_or_default() {
        out.extend(joined_text(content).map(Json::from));
        for part in array(content, "parts") {
            let texts = [
                nested(part, "inlineData", "data"),
                nested(part, "audioTranscription", "text"),
            ];
            out.extend(
                texts
                    .into_iter()
                    .flatten()
                    .filter(|text| text.as_text().is_some())
                    .cloned(),
            );
            let args = nested(part, "functionCall", "args");
            out.extend(args.filter(|args| args.as_object().is_some()).cloned());
        }
    }
    out
}

/// Where the texts of a turn are in the texts a client sees.
pub(super) fn text_placements(turn: &Json) -> TextPlacements {
    let contents = turn.as_array().unwrap_or_default().iter().enumerate();
    group_texts(contents.flat_map(|(content_index, content)| {
        let parts = array(content, "parts").iter().enumerate();
        parts.filter_map(move |(index, part)| match visible_text(part)? {
            Text::Inline(text) => Some((content_index, at![content_index, "parts", index, "text"], &**text)),
            Text::Lazy(_) => None,
        })
    }))
}

/// `generateContentServiceTierToIR`. The protocol calls the accelerated lane
/// `priority` and the usual one `standard`.
/// <https://ai.google.dev/api/generate-content#ServiceTier>
pub(super) fn read_service_tier(tier: &Json) -> Json {
    match tier.as_str() {
        Some("standard") => "default".into(),
        _ => tier.clone(),
    }
}

/// `generateContentServiceTierFromIR`.
pub(super) fn write_service_tier(tier: &str) -> &str {
    match tier {
        tier if is_fast_service_tier(Some(tier)) => FAST_SERVICE_TIER,
        "default" => "standard",
        tier => tier,
    }
}

/// `geminiGenerateContentErrorFromIR`: the error object and its status, which is
/// the upstream's if that failed as a whole. A request that is too long is the
/// client's to fix, whatever the upstream says.
pub(super) fn write_error(error: &JsonObject, http_status: Option<u16>) -> (u16, JsonObject) {
    let field = |key: &str| error.get(key).and_then(Json::as_str).unwrap_or_default();
    let is_too_long = is_context_exceeded(error);
    let code = match http_status.filter(|_| !is_too_long) {
        Some(status) => status,
        None => match (field("code"), field("type")) {
            ("rate_limit_exceeded", _) | (_, "rate_limit_error") => 429,
            ("invalid_prompt" | "content_policy_violation" | "moderation_blocked", _)
            | (_, "invalid_request_error") => 400,
            _ if is_too_long => 400,
            (_, "authentication_error") => 401,
            (_, "permission_error") => 403,
            (_, "not_found_error") => 404,
            (_, "overloaded_error") => 503,
            _ => 500,
        },
    };
    // `details` is a list of messages of a stated type.
    // https://protobuf.dev/reference/protobuf/google.protobuf/#struct
    let details = api_error::merge_extensions(error, &["message"], &[]).map(|details| {
        let details = json!({ "@type": "type.googleapis.com/google.protobuf.Struct", "value": details });
        json!([details])
    });
    let error = json_object! {
        "code": u64::from(code),
        "status": google_rpc_status_for_http_status(code).unwrap_or("UNKNOWN"),
        "message"?: error.get("message"),
        "details"?: details,
    };
    (code, error)
}

/// The type of an error by Google's status.
/// <https://github.com/googleapis/googleapis/blob/bc7e3baa28fbb223fa93782e130260fab8205bfc/google/rpc/code.proto>
fn error_type(status: &str) -> Option<&'static str> {
    Some(match status {
        "INVALID_ARGUMENT" | "FAILED_PRECONDITION" | "OUT_OF_RANGE" => "invalid_request_error",
        "UNAUTHENTICATED" => "authentication_error",
        "PERMISSION_DENIED" => "permission_error",
        "NOT_FOUND" => "not_found_error",
        "ALREADY_EXISTS" | "ABORTED" => "conflict_error",
        "RESOURCE_EXHAUSTED" => "rate_limit_error",
        "UNAVAILABLE" => "overloaded_error",
        "INTERNAL" | "DEADLINE_EXCEEDED" | "UNKNOWN" | "DATA_LOSS" | "UNIMPLEMENTED" | "CANCELLED" => "api_error",
        _ => return None,
    })
}

fn is_text(object: &JsonObject, key: &str) -> bool {
    object.get(key).is_some_and(|value| value.as_str().is_some())
}

/// `googleRpcErrorToIR`: the error an event or a body states. Google names its
/// kind by a number and a status, which stay among the provider's own fields.
/// <https://cloud.google.com/apis/design/errors#http11json-representation>
pub(super) fn read_error(envelope: &Json) -> JsonObject {
    let empty = JsonObject::new();
    let (source, details) = api_error::unwrap_envelope(envelope.as_object().unwrap_or(&empty), &[]);
    let text = |key| source.get(key).filter(|value| value.as_str().is_some());
    let code = source.get("code").filter(|code| code.as_number().is_some());
    let status = code.and_then(Json::as_index).and_then(|code| u16::try_from(code).ok());
    let inferred = text("status")
        .and_then(Json::as_str)
        .and_then(error_type)
        .or_else(|| status.and_then(google_rpc_status_for_http_status).and_then(error_type));
    if code.is_none() && inferred.is_none() {
        return api_error::extract(&source, &details);
    }
    let message_key = if is_text(&source, "message") { "message" } else { "msg" };
    let param = source
        .get("param")
        .filter(|param| param.is_null() || param.as_str().is_some());
    let kind = text("type");
    let mut represented = Vec::new();
    represented.extend(text(message_key).map(|_| message_key));
    represented.extend(kind.map(|_| "type"));
    represented.extend(param.map(|_| "param"));
    json_object! {
        "message": text(message_key).cloned().unwrap_or_else(|| "".into()),
        "type"?: kind.cloned().or_else(|| inferred.map(Json::from)),
        "param"?: param,
        "provider_specific_fields"?: api_error::merge_extensions(&source, &represented, &details),
    }
}

/// `readGeminiGenerateContentErrorBody`: only a body with a message states an
/// error. `:streamGenerateContent` without SSE answers with a list of one.
/// <https://ai.google.dev/api/generate-content#method:-models.streamgeneratecontent>
pub(super) fn read_error_body(body: &Json) -> Option<JsonObject> {
    let body = match body.as_array() {
        Some([body]) => body,
        _ => body,
    };
    let (source, _) = api_error::unwrap_envelope(body.as_object()?, &[]);
    (is_text(&source, "message") || is_text(&source, "msg")).then(|| read_error(body))
}
