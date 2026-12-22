//! JSON in a text that a client carries but does not read. Port of
//! `pipelines/chat/common/lib/base64url-json.ts`.
//!
//! It has no envelope: what an upstream put there does not decode or has
//! another shape.

use floway_json::base_encoding::decode_forgiving_base64url;
use floway_json::{Json, encode_base64url};

pub fn encode(value: &Json) -> anyhow::Result<String> {
    Ok(encode_base64url(value.stringify()?.as_bytes()))
}

pub fn decode(text: &str) -> Option<Json> {
    let bytes = decode_forgiving_base64url(text).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    floway_json::parse(text.strip_prefix('\u{feff}').unwrap_or(&text)).ok()
}
