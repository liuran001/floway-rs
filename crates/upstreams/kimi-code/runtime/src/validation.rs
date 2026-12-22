//! Port of `upstreams/kimi-code/shared/src/validation.ts`. `None` stands for a
//! field that is absent.

use floway_json::{date, read_finite};
use floway_upstream_shared::ValidationError;
use serde_json::{Map, Value};

pub type Checked<T> = Result<T, ValidationError>;

pub fn refuse<T>(path: &str, reason: &str) -> Checked<T> {
    Err(ValidationError(format!("{path} {reason}")))
}

pub fn object<'v>(value: Option<&'v Value>, path: &str) -> Checked<&'v Map<String, Value>> {
    let object = value.and_then(Value::as_object);
    object.map_or_else(|| refuse(path, "must be an object"), Ok)
}

pub fn string<'v>(value: Option<&'v Value>, path: &str) -> Checked<&'v str> {
    let text = value.and_then(Value::as_str).filter(|text| !text.is_empty());
    text.map_or_else(|| refuse(path, "must be a nonempty string"), Ok)
}

pub fn string_or_empty<'v>(value: Option<&'v Value>, path: &str) -> Checked<&'v str> {
    let text = value.and_then(Value::as_str);
    text.map_or_else(|| refuse(path, "must be a string"), Ok)
}

pub fn number(value: Option<&Value>, path: &str) -> Checked<f64> {
    let number = value.and_then(read_finite);
    number.map_or_else(|| refuse(path, "must be a finite number"), Ok)
}

pub fn timestamp<'v>(value: Option<&'v Value>, path: &str) -> Checked<&'v str> {
    let text = string(value, path)?;
    match date::parse(text) {
        Some(_) => Ok(text),
        None => refuse(path, "must be an ISO timestamp"),
    }
}
