//! Port of `as-source/schema.ts`: schemas in Google's dialect as JSON Schema.

use floway_json::{Json, JsonNumber, JsonObject, ObjectExt, json, json_object};
use floway_protocols::common::interpolate;

use crate::error::TranslateError;
use crate::shared::present;

/// `2^53 - 1`.
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

const INTEGER_CONSTRAINTS: [&str; 6] = [
    "minItems",
    "maxItems",
    "minLength",
    "maxLength",
    "minProperties",
    "maxProperties",
];

/// An `int64`, which the protocol spells as text.
fn integer(key: &str, value: &Json) -> Result<Json, TranslateError> {
    let digits = interpolate(Some(value));
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(TranslateError::input(format!(
            "Gemini Schema {key} must be a non-negative integer."
        )));
    }
    let digits = match digits.trim_start_matches('0') {
        "" => "0",
        digits => digits,
    };
    Ok(match digits.parse::<u64>() {
        Ok(number) if number <= MAX_SAFE_INTEGER => number.into(),
        _ => JsonNumber::Raw(digits.into()).into(),
    })
}

/// `geminiSchemaToJsonSchema`. Google's dialect has types in upper case, a flag
/// for null, and an order for the properties, which some targets go by.
/// <https://github.com/googleapis/googleapis/blob/e09e85d32ca349e1b205514a412817a7692595c6/google/ai/generativelanguage/v1beta/content.proto#L665-L763>
fn to_json_schema(schema: &Json) -> Result<Json, TranslateError> {
    let Some(fields) = schema.as_object() else {
        return Ok(schema.clone());
    };
    const TRANSLATED: [&str; 6] = ["type", "nullable", "properties", "items", "anyOf", "propertyOrdering"];
    let mut out: JsonObject = fields
        .iter()
        .filter(|(key, _)| !TRANSLATED.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    if let Some(kind) = fields.get("type") {
        out.set(
            "type",
            match kind.as_str() {
                Some("STRING") => "string".into(),
                Some("NUMBER") => "number".into(),
                Some("INTEGER") => "integer".into(),
                Some("BOOLEAN") => "boolean".into(),
                Some("ARRAY") => "array".into(),
                Some("OBJECT") => "object".into(),
                Some("NULL") => "null".into(),
                _ => kind.clone(),
            },
        );
    }
    if let Some(properties) = fields.get("properties").and_then(Json::as_object) {
        let ordering = fields.get("propertyOrdering").and_then(Json::as_array);
        let ordered = ordering.unwrap_or_default().iter().filter_map(Json::as_str);
        let mut translated = JsonObject::new();
        for name in ordered.chain(properties.keys().map(String::as_str)) {
            if let Some(property) = properties.get(name)
                && !translated.contains_key(name)
            {
                translated.insert(name.to_owned(), to_json_schema(property)?);
            }
        }
        out.set("properties", translated);
    }
    if let Some(items) = present(fields.get("items")) {
        out.set("items", to_json_schema(items)?);
    }
    if let Some(branches) = fields.get("anyOf").and_then(Json::as_array) {
        let branches = branches.iter().map(to_json_schema).collect::<Result<Vec<_>, _>>()?;
        out.set("anyOf", branches);
    }
    for key in INTEGER_CONSTRAINTS {
        if let Some(value) = fields.get(key) {
            out.set(key, integer(key, value)?);
        }
    }
    Ok(match fields.get("nullable") {
        Some(Json::Bool(true)) => json!({ "anyOf": json!([Json::from(out), json!({ "type": "null" })]) }),
        _ => out.into(),
    })
}

/// A schema of `object`, which has one field for Google's dialect and one for
/// JSON Schema.
pub(super) fn read(object: &Json, native: &str, json_schema: &str) -> Result<Option<Json>, TranslateError> {
    match (present(object.get(native)), object.get(json_schema)) {
        (Some(_), Some(_)) => Err(TranslateError::input(format!(
            "Gemini {native} and {json_schema} are mutually exclusive."
        ))),
        (None, None) => Ok(None),
        (Some(schema), None) => to_json_schema(schema).map(Some),
        (None, Some(Json::Bool(true))) => Ok(Some(json!({}))),
        (None, Some(Json::Bool(false))) => Ok(Some(json_object! { "not": json!({}) }.into())),
        (None, Some(schema @ Json::Object(_))) => Ok(Some(schema.clone())),
        (None, Some(_)) => Err(TranslateError::input(
            "The target protocol requires an object JSON Schema.",
        )),
    }
}
