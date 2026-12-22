//! `JSON.stringify` for [`Json`].

use std::fmt::Write as _;

use crate::lazy_text::Text;
use crate::parse::plain_run;
use crate::string::as_lone_surrogate;
use crate::value::Json;

/// A spilled text reached a place that needs its content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("Cannot serialize LazyText before it is unspilled")]
pub struct SpilledTextError;

impl Json {
    /// The value as compact JSON text. Fails on spilled text.
    pub fn stringify(&self) -> Result<String, SpilledTextError> {
        let mut out = String::new();
        self.write(&mut out)?;
        Ok(out)
    }

    fn write(&self, out: &mut String) -> Result<(), SpilledTextError> {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
            Self::Number(number) => write!(out, "{number}").expect("writing to a String cannot fail"),
            Self::Text(Text::Inline(text)) => write_string(text, out),
            Self::Text(Text::Lazy(_)) => return Err(SpilledTextError),
            Self::Array(items) => {
                out.push('[');
                for (at, item) in items.iter().enumerate() {
                    if at > 0 {
                        out.push(',');
                    }
                    item.write(out)?;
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
                    value.write(out)?;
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
    out.push('"');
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
