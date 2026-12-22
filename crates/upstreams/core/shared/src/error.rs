/// A value one of this crate's validators rejects. The text is the message of
/// the `Error` the TypeScript validator throws.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ValidationError(pub String);

impl ValidationError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

/// `typeof value` for a JSON value.
pub(crate) fn js_typeof(value: &serde_json::Value) -> &'static str {
    match value {
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Null | serde_json::Value::Array(_) | serde_json::Value::Object(_) => "object",
    }
}
