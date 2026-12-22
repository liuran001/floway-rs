//! JSON as request and response bodies carry it through the gateway.
//!
//! [`Json`] differs from `serde_json::Value` in the two ways Floway's
//! TypeScript values differ from plain JSON: a string may be a [`LazyText`]
//! whose chunks live in files, and a number remembers its source token when a
//! JavaScript number would print it differently (`JSON.rawJSON`). Clones share
//! structure, so copying a conversation costs one reference count, and a
//! mutable borrow copies only the level it changes.

use std::fmt;
use std::sync::Arc;

use indexmap::IndexMap;

use crate::lazy_text::Text;
use crate::number::js_number_string;

pub type JsonObject = IndexMap<String, Json>;

#[derive(Debug, Clone, PartialEq, Default)]
pub enum Json {
    #[default]
    Null,
    Bool(bool),
    Number(JsonNumber),
    Text(Text),
    Array(Arc<Vec<Json>>),
    Object(Arc<JsonObject>),
}

/// `JsonNumber`: a JavaScript number, or the source token of one that would
/// not print back identically.
#[derive(Debug, Clone, PartialEq)]
pub enum JsonNumber {
    Float(f64),
    Raw(Arc<str>),
}

impl JsonNumber {
    /// A number from a token the parser has checked against the JSON grammar.
    pub(crate) fn from_token(token: &str) -> Self {
        let value: f64 = token.parse().expect("a JSON number token parses as f64");
        // Every decimal of at most 15 digits prints back as itself unless it
        // has an exponent, a trailing fractional zero, a negative zero or six
        // leading fractional zeros; only the others need checking.
        let bytes = token.as_bytes();
        let plain = bytes.len() <= 15
            && !bytes.iter().any(|b| matches!(b, b'e' | b'E'))
            && !(bytes.contains(&b'.') && bytes.ends_with(b"0"))
            && value.abs() >= 1e-6;
        if plain || js_number_string(value).is_some_and(|text| text == token) {
            Self::Float(value)
        } else {
            Self::Raw(token.into())
        }
    }

    /// `Number(token)`; infinite for a token beyond the f64 range.
    pub fn as_f64(&self) -> f64 {
        match self {
            Self::Float(value) => *value,
            Self::Raw(token) => token.parse().expect("a JSON number token parses as f64"),
        }
    }

    /// `readFiniteJsonNumber`.
    pub fn as_finite(&self) -> Option<f64> {
        Some(self.as_f64()).filter(|value| value.is_finite())
    }
}

/// As `JSON.stringify` writes it: `null` for NaN and the infinities.
impl fmt::Display for JsonNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Float(value) => f.write_str(js_number_string(*value).as_deref().unwrap_or("null")),
            Self::Raw(token) => f.write_str(token),
        }
    }
}

impl Json {
    pub fn text(text: impl Into<Arc<str>>) -> Self {
        Self::Text(Text::Inline(text.into()))
    }

    pub fn array(items: Vec<Json>) -> Self {
        Self::Array(Arc::new(items))
    }

    pub fn object(entries: impl IntoIterator<Item = (String, Json)>) -> Self {
        Self::Object(Arc::new(entries.into_iter().collect()))
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            _ => None,
        }
    }

    pub fn as_number(&self) -> Option<&JsonNumber> {
        match self {
            Self::Number(number) => Some(number),
            _ => None,
        }
    }

    /// The text when none of it is spilled.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Text(Text::Inline(text)) => Some(text),
            _ => None,
        }
    }

    pub fn as_text(&self) -> Option<&Text> {
        match self {
            Self::Text(text) => Some(text),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Json]> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }

    pub fn as_array_mut(&mut self) -> Option<&mut Vec<Json>> {
        match self {
            Self::Array(items) => Some(Arc::make_mut(items)),
            _ => None,
        }
    }

    pub fn as_object(&self) -> Option<&JsonObject> {
        match self {
            Self::Object(entries) => Some(entries),
            _ => None,
        }
    }

    pub fn as_object_mut(&mut self) -> Option<&mut JsonObject> {
        match self {
            Self::Object(entries) => Some(Arc::make_mut(entries)),
            _ => None,
        }
    }

    /// `containsLazyText`.
    pub fn contains_lazy_text(&self) -> bool {
        match self {
            Self::Text(text) => matches!(text, Text::Lazy(_)),
            Self::Array(items) => items.iter().any(Self::contains_lazy_text),
            Self::Object(entries) => entries.values().any(Self::contains_lazy_text),
            _ => false,
        }
    }

    /// The member `key` of an object.
    pub fn get(&self, key: &str) -> Option<&Json> {
        self.as_object()?.get(key)
    }
}

impl From<bool> for Json {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<f64> for Json {
    fn from(value: f64) -> Self {
        Self::Number(JsonNumber::Float(value))
    }
}

/// `jsonInteger`: exact beyond the integers an f64 holds.
impl From<i64> for Json {
    fn from(value: i64) -> Self {
        const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;
        Self::Number(if value.unsigned_abs() <= MAX_SAFE_INTEGER {
            JsonNumber::Float(value as f64)
        } else {
            JsonNumber::Raw(value.to_string().into())
        })
    }
}

impl From<&str> for Json {
    fn from(value: &str) -> Self {
        Self::text(value)
    }
}

impl From<String> for Json {
    fn from(value: String) -> Self {
        Self::text(value)
    }
}

impl From<Text> for Json {
    fn from(value: Text) -> Self {
        Self::Text(value)
    }
}

impl From<Vec<Json>> for Json {
    fn from(value: Vec<Json>) -> Self {
        Self::array(value)
    }
}

impl From<JsonObject> for Json {
    fn from(value: JsonObject) -> Self {
        Self::Object(Arc::new(value))
    }
}

impl From<serde_json::Value> for Json {
    fn from(value: serde_json::Value) -> Self {
        use serde_json::Value;
        match value {
            Value::Null => Self::Null,
            Value::Bool(value) => Self::Bool(value),
            Value::Number(number) => Self::Number(JsonNumber::from_token(&number.to_string())),
            Value::String(text) => Self::text(text),
            Value::Array(items) => Self::array(items.into_iter().map(Self::from).collect()),
            Value::Object(entries) => Self::object(entries.into_iter().map(|(key, value)| (key, value.into()))),
        }
    }
}
