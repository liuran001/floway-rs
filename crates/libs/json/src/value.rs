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

    /// `readSafeJsonInteger`: an integer an f64 holds exactly. A token that
    /// only rounds to one, like `1e-400`, is none.
    pub fn as_safe_integer(&self) -> Option<f64> {
        const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
        let number = self.as_f64();
        let is_integer = number.fract() == 0.0 && number.abs() <= MAX_SAFE_INTEGER;
        let is_exact = match self {
            Self::Float(_) => true,
            Self::Raw(token) => is_integer_token(token),
        };
        // Adding zero takes the sign off a negative one.
        (is_integer && is_exact).then_some(number + 0.0)
    }

    /// `readFiniteJsonNumber`.
    pub fn as_finite(&self) -> Option<f64> {
        Some(self.as_f64()).filter(|value| value.is_finite())
    }
}

/// `isExactIntegerJsonToken`, for a token whose f64 is a safe integer.
fn is_integer_token(token: &str) -> bool {
    let (digits, exponent) = token.split_once(['e', 'E']).unwrap_or((token, "0"));
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    let fraction = fraction.trim_end_matches('0');
    let whole = whole.trim_start_matches('-');
    let trailing_zeros = match fraction {
        "" => whole.len() - whole.trim_end_matches('0').len(),
        _ => 0,
    };
    if fraction.is_empty() && trailing_zeros == whole.len() {
        return true;
    }
    let exponent: f64 = exponent
        .parse()
        .expect("the exponent of a JSON number is one of an f64");
    exponent - fraction.len() as f64 + trailing_zeros as f64 >= 0.0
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

    pub fn object<K: Into<String>>(entries: impl IntoIterator<Item = (K, Json)>) -> Self {
        Self::Object(Arc::new(
            entries.into_iter().map(|(key, value)| (key.into(), value)).collect(),
        ))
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

    pub fn as_f64(&self) -> Option<f64> {
        self.as_number().map(JsonNumber::as_f64)
    }

    /// [`JsonNumber::as_safe_integer`].
    pub fn as_safe_integer(&self) -> Option<f64> {
        self.as_number()?.as_safe_integer()
    }

    /// `readSafeJsonInteger`, and at least zero.
    pub fn as_index(&self) -> Option<u64> {
        let number = self.as_safe_integer()?;
        (number >= 0.0).then_some(number as u64)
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

    /// Whether JavaScript takes the value for true.
    pub fn is_truthy(&self) -> bool {
        match self {
            Self::Null => false,
            Self::Bool(value) => *value,
            Self::Number(number) => {
                let number = number.as_f64();
                number != 0.0 && !number.is_nan()
            }
            Self::Text(text) => !text.is_empty(),
            Self::Array(_) | Self::Object(_) => true,
        }
    }

    /// The member `key` of an object.
    pub fn get(&self, key: &str) -> Option<&Json> {
        self.as_object()?.get(key)
    }
}

/// `{ "key": value, ... }` with values of any type `Json` converts from.
/// `"key"?: option` leaves the key out when the option is `None`, and
/// `..object` adds the entries of a [`JsonObject`] as an object spread does.
#[macro_export]
macro_rules! json_object {
    (@entries $out:ident) => {};
    (@entries $out:ident $key:literal : $value:expr $(, $($rest:tt)*)?) => {
        $out.insert(::std::string::String::from($key), $crate::Json::from($value));
        $($crate::json_object!(@entries $out $($rest)*);)?
    };
    (@entries $out:ident $key:literal ?: $value:expr $(, $($rest:tt)*)?) => {
        if let ::std::option::Option::Some(value) = $value {
            $out.insert(::std::string::String::from($key), $crate::Json::from(value));
        }
        $($crate::json_object!(@entries $out $($rest)*);)?
    };
    (@entries $out:ident .. $spread:expr $(, $($rest:tt)*)?) => {
        $crate::ObjectExt::spread(&mut $out, $spread);
        $($crate::json_object!(@entries $out $($rest)*);)?
    };
    ($($entries:tt)*) => {{
        #[allow(unused_mut)]
        let mut out = $crate::JsonObject::new();
        $crate::json_object!(@entries out $($entries)*);
        out
    }};
}

/// [`json_object!`] as a [`Json`].
#[macro_export]
macro_rules! json {
    ({ $($entries:tt)* }) => { $crate::Json::from($crate::json_object!($($entries)*)) };
    ([ $($item:expr),* $(,)? ]) => { $crate::Json::array(::std::vec![$($crate::Json::from($item)),*]) };
}

pub trait ObjectExt {
    fn set(&mut self, key: &str, value: impl Into<Json>);
    /// `Object.assign(self, entries)`.
    fn spread(&mut self, entries: &JsonObject);
}

impl ObjectExt for JsonObject {
    fn set(&mut self, key: &str, value: impl Into<Json>) {
        match self.get_mut(key) {
            Some(slot) => *slot = value.into(),
            None => {
                self.insert(key.to_owned(), value.into());
            }
        }
    }

    fn spread(&mut self, entries: &JsonObject) {
        for (key, value) in entries {
            self.set(key, value.clone());
        }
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

/// Token counts and positions, which an f64 holds.
impl From<u64> for Json {
    fn from(value: u64) -> Self {
        i64::try_from(value).map_or_else(|_| Self::from(value as f64), Self::from)
    }
}

impl From<JsonNumber> for Json {
    fn from(value: JsonNumber) -> Self {
        Self::Number(value)
    }
}

impl From<Arc<str>> for Json {
    fn from(value: Arc<str>) -> Self {
        Self::text(value)
    }
}

impl From<&Json> for Json {
    fn from(value: &Json) -> Self {
        value.clone()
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

#[cfg(test)]
mod tests {
    use super::JsonNumber;

    #[test]
    fn an_integer_counts_however_it_is_spelled_but_not_when_it_only_rounds_to_one() {
        let read = |token| JsonNumber::from_token(token).as_safe_integer();
        for (token, integer) in [
            ("7", 7.0),
            ("7.0", 7.0),
            ("-7.00", -7.0),
            ("1.5e1", 15.0),
            ("150e-1", 15.0),
            ("1e3", 1000.0),
            ("0.0", 0.0),
            ("0e-400", 0.0),
            ("9007199254740991.0", 9_007_199_254_740_991.0),
        ] {
            assert_eq!(read(token), Some(integer), "{token}");
        }
        assert!(read("-0").is_some_and(f64::is_sign_positive));
        for token in [
            "7.5",
            "1e-1",
            "150e-2",
            "1e-400",
            "9007199254740991.4",
            "9007199254740993",
            "1e400",
        ] {
            assert_eq!(read(token), None, "{token}");
        }
    }
}
