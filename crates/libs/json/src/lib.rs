//! Port of Floway's `libs/json/shared`: JSON number semantics and the base64 /
//! hex encodings. Spilled-text (`LazyText`) handling lives with the stores that
//! spill it.

pub mod base_encoding;
pub mod number;

pub use base_encoding::{
    DecodeError, decode_canonical_base64, decode_canonical_base64url, decode_forgiving_base64,
    decode_forgiving_base64url, decode_hex, encode_base64, encode_base64url, encode_hex,
};
pub use number::{is_raw_token, js_number, js_number_string, normalize_as_js_numbers, read_finite};

/// `parseJSONWithRawNumbers`: every number keeps its source token.
pub fn parse_with_raw_numbers(text: &str) -> serde_json::Result<serde_json::Value> {
    serde_json::from_str(text)
}

/// `isJsonObject`.
pub fn is_json_object(value: &serde_json::Value) -> bool {
    value.is_object()
}
