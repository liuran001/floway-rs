//! Port of `shared/api-error.ts`.
//!
//! An error on its way between protocols is an object with a `message`, and a
//! `type`, `code` and `param` if they are known. Whatever else an upstream
//! says goes to `provider_specific_fields`, or stays beside them until a
//! writer puts it there.

use floway_json::{Json, JsonObject, ObjectExt, json_object};
use indexmap::IndexMap;

/// `unwrapErrorEnvelope`: the error inside `{ "error": { … } }` and what the
/// envelope says beside it. `transport_fields` only mark the envelope.
pub(crate) fn unwrap_envelope(envelope: &JsonObject, transport_fields: &[&str]) -> (JsonObject, Vec<JsonObject>) {
    if let Some(Json::Object(nested)) = envelope.get("error") {
        let represented: Vec<&str> = [&["error"], transport_fields].concat();
        return ((**nested).clone(), namespaces(envelope, &represented));
    }
    let source = envelope
        .iter()
        .filter(|(key, _)| !transport_fields.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    (source, Vec::new())
}

fn string<'e>(error: &'e JsonObject, key: &str) -> Option<&'e Json> {
    error.get(key).filter(|value| value.as_str().is_some())
}

/// `extractStandardIRError`. The message is empty when there is none.
pub(crate) fn extract(source: &JsonObject, envelope_details: &[JsonObject]) -> JsonObject {
    let message = string(source, "message").map(|message| ("message", message));
    let message = message.or_else(|| string(source, "msg").map(|message| ("msg", message)));
    let nullable = |key: &str| {
        source
            .get(key)
            .filter(|value| value.is_null() || value.as_str().is_some())
    };
    let (kind, code, param) = (string(source, "type"), nullable("code"), nullable("param"));
    let mut represented = Vec::new();
    represented.extend(message.map(|(key, _)| key));
    represented.extend(kind.map(|_| "type"));
    represented.extend(code.map(|_| "code"));
    represented.extend(param.map(|_| "param"));
    json_object! {
        "message": message.map_or(&Json::from(""), |(_, message)| message),
        "type"?: kind,
        "code"?: code,
        "param"?: param,
        "provider_specific_fields"?: merge_extensions(source, &represented, envelope_details),
    }
}

/// `extractStandardIRError` for a body that is only an error if it has a
/// message.
pub(crate) fn extract_with_message(source: &JsonObject, envelope_details: &[JsonObject]) -> Option<JsonObject> {
    string(source, "message").or(string(source, "msg"))?;
    Some(extract(source, envelope_details))
}

/// `irErrorFromStandardWire`: an error of a protocol that names its fields like
/// this one.
pub(crate) fn from_standard(source: &JsonObject, envelope_details: &[JsonObject]) -> JsonObject {
    let mut error = source.clone();
    if string(source, "message").is_none() {
        let Some(message) = string(source, "msg").cloned() else {
            return extract(source, envelope_details);
        };
        error.shift_remove("msg");
        error.set("message", message);
    }
    if envelope_details.is_empty() {
        return error;
    }
    let extension = merge_extensions(&error, &["message", "type", "code", "param"], envelope_details);
    json_object! {
        "message"?: error.get("message"),
        "type"?: error.get("type"),
        "code"?: error.get("code"),
        "param"?: error.get("param"),
        "provider_specific_fields"?: extension,
    }
}

/// What an error says besides `represented` fields.
fn namespaces(error: &JsonObject, represented: &[&str]) -> Vec<JsonObject> {
    let own = error.get("provider_specific_fields").and_then(Json::as_object).cloned();
    let rest: JsonObject = error
        .iter()
        .filter(|(key, _)| !represented.contains(&key.as_str()) && *key != "provider_specific_fields")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    own.into_iter().chain((!rest.is_empty()).then_some(rest)).collect()
}

/// `mergeErrorExtensions`: everything the error and its envelope say besides
/// `represented` fields. A name they give different values gets a number.
pub(crate) fn merge_extensions(
    error: &JsonObject,
    represented: &[&str],
    envelope_details: &[JsonObject],
) -> Option<JsonObject> {
    let mut namespaces = namespaces(error, represented);
    namespaces.extend_from_slice(envelope_details);
    if namespaces.is_empty() {
        return None;
    }
    let mut values = IndexMap::<&String, Vec<&Json>>::new();
    for (key, value) in namespaces.iter().flatten() {
        if represented.contains(&key.as_str()) && error.get(key) == Some(value) {
            continue;
        }
        let known = values.entry(key).or_default();
        if !known.contains(&value) {
            known.push(value);
        }
    }
    let mut merged: JsonObject = values
        .iter()
        .map(|(key, values)| ((*key).clone(), values[0].clone()))
        .collect();
    for (key, values) in &values {
        for value in &values[1..] {
            let name = (1..)
                .map(|suffix| format!("{key}_{suffix}"))
                .find(|name| !merged.contains_key(name));
            merged.insert(name.unwrap_or_default(), (*value).clone());
        }
    }
    Some(merged)
}
