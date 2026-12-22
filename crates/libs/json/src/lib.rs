//! Port of Floway's `libs/json/shared`: the JSON value request and response
//! bodies carry, text spilled to files, JSON number semantics, and the base64 /
//! hex encodings.

pub mod base_encoding;
pub mod date;
pub mod lazy_text;
pub mod number;
pub mod object;
mod parse;
mod partial;
pub mod string;
mod unspill;
mod value;
mod write;

pub use base_encoding::{
    DecodeError, decode_canonical_base64, decode_canonical_base64url, decode_forgiving_base64,
    decode_forgiving_base64url, decode_hex, encode_base64, encode_base64url, encode_hex,
};
pub use lazy_text::{
    ExternalBlobEncoding, ExternalBlobRef, InlineDataUrlMatch, LazyText, LazyTextChunk, Text,
    match_inline_data_url_prefix,
};
pub use number::{is_raw_token, js_number, js_number_string, normalize_as_js_numbers, read_finite, to_number};
pub use object::{is_array_index, normalize_js_key_order};
pub use parse::{ParseError, parse};
pub use partial::parse_partial;
pub use unspill::{UnspillError, Unspiller};
pub use value::{Json, JsonNumber, JsonObject, ObjectExt};
pub use write::{JsonPart, SpilledTextError, escaped_byte_length, write_string, write_string_content};

/// Reads JSON written by JavaScript, whose texts may hold half a surrogate
/// pair, escaped. serde_json refuses one; here it becomes U+FFFD.
pub fn from_js_text<T: serde::de::DeserializeOwned>(text: &str) -> serde_json::Result<T> {
    serde_json::from_str(text).or_else(|error| match string::without_lone_escapes(text) {
        Some(text) => serde_json::from_str(&text),
        None => Err(error),
    })
}

/// `parseJSONWithRawNumbers`: every number keeps its source token.
pub fn parse_with_raw_numbers(text: &str) -> serde_json::Result<serde_json::Value> {
    from_js_text(text)
}

/// A plain `JSON.parse`: numbers become JS numbers and object keys take JS
/// enumeration order, so `serde_json::to_string` of the result is what
/// `JSON.stringify` of the parsed value writes.
pub fn parse_as_js(text: &str) -> serde_json::Result<serde_json::Value> {
    let mut value = from_js_text(text)?;
    normalize_as_js_numbers(&mut value);
    normalize_js_key_order(&mut value);
    Ok(value)
}

/// `isJsonObject`.
pub fn is_json_object(value: &serde_json::Value) -> bool {
    value.is_object()
}
