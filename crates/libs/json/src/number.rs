//! JSON numbers with the semantics Floway's TypeScript code gets from V8.
//!
//! With serde_json's `arbitrary_precision`, a parsed number keeps its source
//! token and serializes it verbatim. That is exactly what
//! `parseJSONWithRawNumbers` + `JSON.stringify` produce: a token either
//! re-serializes identically as a JS number or is kept as `JSON.rawJSON`.
//! Numbers computed in Rust must instead print the way a JS number does
//! (`Number.prototype.toString`), which [`js_number`] provides.

use serde_json::{Number, Value};

/// How `JSON.stringify` writes a JS number: `None` for NaN and ±Infinity
/// (written as `null`), `"0"` for -0, otherwise `Number.prototype.toString`.
pub fn js_number_string(value: f64) -> Option<String> {
    if !value.is_finite() {
        return None;
    }
    if value == 0.0 {
        return Some("0".to_owned());
    }
    Some(ryu_js::Buffer::new().format_finite(value).to_owned())
}

/// A JSON value holding `value` as JS would serialize it (`null` when not finite).
pub fn js_number(value: f64) -> Value {
    match js_number_string(value) {
        Some(text) => Value::Number(text.parse::<Number>().expect("a JS number string is a JSON number")),
        None => Value::Null,
    }
}

/// `Number(token)`: the IEEE-754 value of a JSON number token.
pub fn token_value(number: &Number) -> f64 {
    number
        .to_string()
        .parse::<f64>()
        .expect("a JSON number token parses as f64")
}

/// Whether `parseJSONWithRawNumbers` keeps this token as `JSON.rawJSON`
/// (`isRawNumber`): it does when a JS number would not print it back identically.
pub fn is_raw_token(number: &Number) -> bool {
    let token = number.to_string();
    let value = token_value(number);
    if value == 0.0 {
        return token != "0";
    }
    js_number_string(value).is_none_or(|printed| printed != token)
}

/// `readFiniteJsonNumber`: the value of a finite number, else `None`.
pub fn read_finite(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => Some(token_value(number)).filter(|v| v.is_finite()),
        _ => None,
    }
}

/// Rewrites every number the way a plain `JSON.parse` followed by
/// `JSON.stringify` would (`1.0` → `1`, `1e400` → `null`), for values the
/// TypeScript code parses without raw-number preservation.
pub fn normalize_as_js_numbers(value: &mut Value) {
    match value {
        Value::Number(number) => *value = js_number(token_value(number)),
        Value::Array(items) => items.iter_mut().for_each(normalize_as_js_numbers),
        Value::Object(map) => map.values_mut().for_each(normalize_as_js_numbers),
        _ => {}
    }
}
