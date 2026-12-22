//! `JSON.stringify` for [`Json`].

use std::fmt::Write as _;
use std::sync::Arc;

use crate::lazy_text::{ExternalBlobRef, LazyText, LazyTextChunk, Text};
use crate::parse::plain_run;
use crate::string::as_lone_surrogate;
use crate::value::Json;

/// A spilled text reached a place that needs its content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("Cannot serialize LazyText before it is unspilled")]
pub struct SpilledTextError;

/// A piece of JSON text whose spilled strings stay in their files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsonPart {
    Text(String),
    /// The content of the blob, escaped as inside a JSON string.
    Blob(Arc<ExternalBlobRef>),
}

type WriteSpilled<'w> = &'w mut dyn FnMut(&LazyText, &mut String) -> Result<(), SpilledTextError>;

impl Json {
    /// The value as compact JSON text. Fails on spilled text.
    pub fn stringify(&self) -> Result<String, SpilledTextError> {
        let mut out = String::new();
        self.write(&mut out, &mut |_, _| Err(SpilledTextError))?;
        Ok(out)
    }

    /// `compileLazyJsonPlan`: the value as compact JSON text around the blobs
    /// that hold its spilled strings.
    pub fn json_parts(&self) -> Vec<JsonPart> {
        let mut parts = Vec::new();
        let mut last = String::new();
        let mut spilled = |text: &LazyText, out: &mut String| {
            out.push('"');
            for chunk in text.chunks() {
                match chunk {
                    LazyTextChunk::Inline(text) => write_string_content(text, out),
                    LazyTextChunk::Blob(blob) => {
                        parts.push(JsonPart::Text(std::mem::take(out)));
                        parts.push(JsonPart::Blob(blob.clone()));
                    }
                }
            }
            out.push('"');
            Ok(())
        };
        self.write(&mut last, &mut spilled).expect("spilled text is written");
        parts.push(JsonPart::Text(last));
        parts
    }

    fn write(&self, out: &mut String, spilled: WriteSpilled<'_>) -> Result<(), SpilledTextError> {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
            Self::Number(number) => write!(out, "{number}").expect("writing to a String cannot fail"),
            Self::Text(Text::Inline(text)) => write_string(text, out),
            Self::Text(Text::Lazy(text)) => spilled(text, out)?,
            Self::Array(items) => {
                out.push('[');
                for (at, item) in items.iter().enumerate() {
                    if at > 0 {
                        out.push(',');
                    }
                    item.write(out, spilled)?;
                }
                out.push(']');
            }
            Self::Object(entries) => {
                out.push('{');
                for (at, (key, value)) in entries.iter().enumerate() {
                    if at > 0 {
                        out.push(',');
                    }
                    write_string(key, out);
                    out.push(':');
                    value.write(out, spilled)?;
                }
                out.push('}');
            }
        }
        Ok(())
    }
}

/// `QuoteJSONString`: <https://tc39.es/ecma262/#sec-quotejsonstring>.
pub fn write_string(text: &str, out: &mut String) {
    out.push('"');
    write_string_content(text, out);
    out.push('"');
}

/// [`write_string`] without the quotes.
pub fn write_string_content(text: &str, out: &mut String) {
    let mut rest = text;
    loop {
        let (plain, special) = rest.split_at(plain_run(rest.as_bytes()));
        out.push_str(plain);
        let Some(&byte) = special.as_bytes().first() else { break };
        let mut length = 1;
        match byte {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            0x08 => out.push_str("\\b"),
            0x09 => out.push_str("\\t"),
            0x0a => out.push_str("\\n"),
            0x0c => out.push_str("\\f"),
            0x0d => out.push_str("\\r"),
            0..0x20 => write!(out, "\\u{byte:04x}").expect("writing to a String cannot fail"),
            _ => {
                let character = special.chars().next().expect("a byte is left");
                length = character.len_utf8();
                match as_lone_surrogate(character) {
                    Some(unit) => write!(out, "\\u{unit:04x}").expect("writing to a String cannot fail"),
                    None => out.push(character),
                }
            }
        }
        rest = &special[length..];
    }
}

/// `jsonEscapedStringUtf8ByteLength`: the bytes `text` takes between its
/// quotes.
pub fn escaped_byte_length(text: &str) -> usize {
    text.len()
        + text
            .bytes()
            .map(|byte| match byte {
                0x08 | 0x09 | 0x0a | 0x0c | 0x0d | b'"' | b'\\' => 1,
                0..0x20 => 5,
                _ => 0,
            })
            .sum::<usize>()
        + 2 * text.chars().filter(|c| as_lone_surrogate(*c).is_some()).count()
}
