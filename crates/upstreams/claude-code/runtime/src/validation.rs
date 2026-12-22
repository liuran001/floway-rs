//! What the readers of the configuration and of the state have in common.

use floway_json::read_finite;
use floway_upstream_shared::ValidationError;
use serde_json::{Map, Value};

pub type Checked<T> = Result<T, ValidationError>;

pub fn refuse<T>(path: &str, reason: &str) -> Checked<T> {
    Err(ValidationError(format!("{path} {reason}")))
}

/// `None` stands for a field that is absent.
pub fn plain_object<'v>(value: Option<&'v Value>, path: &str) -> Checked<&'v Map<String, Value>> {
    let object = value.and_then(Value::as_object);
    object.map_or_else(|| refuse(path, "must be a plain object"), Ok)
}

/// `assertOnlyKeys`: whatever is kept is written back, so nothing else may be
/// there.
pub fn closed_object<'v>(value: Option<&'v Value>, path: &str, keys: &[&str]) -> Checked<&'v Map<String, Value>> {
    let object = plain_object(value, path)?;
    match object.keys().find(|key| !keys.contains(&key.as_str())) {
        Some(key) => refuse(path, &format!("has unexpected key '{key}'")),
        None => Ok(object),
    }
}

pub fn text<'v>(object: &'v Map<String, Value>, key: &str) -> Option<&'v str> {
    object.get(key).and_then(Value::as_str).filter(|text| !text.is_empty())
}

pub fn is_null(object: &Map<String, Value>, key: &str) -> bool {
    object.get(key).is_some_and(Value::is_null)
}

pub fn finite(object: &Map<String, Value>, key: &str) -> Option<f64> {
    object.get(key).and_then(read_finite)
}

/// `accounts`, of which there is exactly one.
pub fn sole_account<'v>(value: &'v Value, path: &str) -> Checked<&'v Value> {
    let pool = closed_object(Some(value), path, &["accounts"])?;
    let Some(accounts) = pool.get("accounts").and_then(Value::as_array) else {
        return refuse(&format!("{path}.accounts"), "must be an array");
    };
    match accounts.as_slice() {
        [account] => Ok(account),
        accounts => refuse(
            &format!("{path}.accounts"),
            &format!("must hold exactly one account (got {})", accounts.len()),
        ),
    }
}

/// `String(value)`, for messages.
pub fn shown(value: Option<&Value>) -> String {
    match value {
        None => "undefined".to_owned(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Object(_)) => "[object Object]".to_owned(),
        Some(Value::Array(items)) => {
            let item = |item: &Value| {
                if item.is_null() {
                    String::new()
                } else {
                    shown(Some(item))
                }
            };
            items.iter().map(item).collect::<Vec<_>>().join(",")
        }
        Some(other) => other.to_string(),
    }
}
