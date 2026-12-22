//! JSON numbers with the semantics Floway's TypeScript code gets from V8.
//!
//! With serde_json's `arbitrary_precision`, a parsed number keeps its source
//! token and serializes it verbatim. That is exactly what
//! `parseJSONWithRawNumbers` + `JSON.stringify` produce: a token either
//! re-serializes identically as a JS number or is kept as `JSON.rawJSON`.
//! Numbers computed in Rust must instead print the way a JS number does
//! (`Number.prototype.toString`), which [`js_number`] provides.

use serde_json::{Number, Value};

use crate::string::trim;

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

/// `Number(text)`.
pub fn to_number(text: &str) -> f64 {
    let text = trim(text);
    let radix = |digits: &str, radix: u32| match digits.chars().all(|digit| digit.is_digit(radix)) && !digits.is_empty()
    {
        // Digits beyond the precision of a double do not matter for its value
        // but in rare ties.
        true => digits.chars().fold(0.0, |value, digit| {
            value * f64::from(radix) + f64::from(digit.to_digit(radix).unwrap_or(0))
        }),
        false => f64::NAN,
    };
    match text.get(..2).unwrap_or_default() {
        "0x" | "0X" => return radix(&text[2..], 16),
        "0o" | "0O" => return radix(&text[2..], 8),
        "0b" | "0B" => return radix(&text[2..], 2),
        _ => {}
    }
    match text {
        "" => 0.0,
        "Infinity" | "+Infinity" => f64::INFINITY,
        "-Infinity" => f64::NEG_INFINITY,
        _ if text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || b"+-.eE".contains(&byte)) =>
        {
            text.parse().unwrap_or(f64::NAN)
        }
        _ => f64::NAN,
    }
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

#[cfg(test)]
mod tests {
    use super::to_number;

    #[test]
    fn texts_are_numbers_as_in_javascript() {
        let known = [
            ("", 0.0),
            (" 0.5\n", 0.5),
            ("+.5e1", 5.0),
            ("5.", 5.0),
            ("-0x10", f64::NAN),
            ("0x1F", 31.0),
        ];
        for (text, number) in known {
            assert_eq!(to_number(text).to_bits(), f64::to_bits(number), "{text}");
        }
        assert_eq!(to_number("-Infinity"), f64::NEG_INFINITY);
        assert!(
            ["inf", "nan", "1_0", "1 0", ".", "0x", "1e"]
                .iter()
                .all(|text| to_number(text).is_nan())
        );
    }
}
