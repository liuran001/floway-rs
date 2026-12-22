//! The byte encoding Responses content hashes are taken over. Port of
//! `libs/protocols/src/openai-responses/hash-framing.ts`.
//!
//! The encoding is deterministic, prefix-free and injective over JSON values,
//! so consecutive values can share one hash stream without delimiters.

use floway_json::{ExternalBlobRef, Json, JsonObject, LazyTextChunk, Text, string::compare_code_units};

const TAG_NULL: u8 = 0x00;
const TAG_FALSE: u8 = 0x01;
const TAG_TRUE: u8 = 0x02;
const TAG_NUMBER: u8 = 0x03;
const TAG_STRING: u8 = 0x04;
const TAG_ARRAY_START: u8 = 0x05;
const TAG_OBJECT_START: u8 = 0x06;
const TAG_END: u8 = 0x07;

pub trait HashByteSink {
    type Error;

    fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), Self::Error>;
    /// Appends the text of a spilled blob, whose digest is already known.
    fn write_blob(&mut self, blob: &ExternalBlobRef) -> Result<(), Self::Error>;
}

fn write_tagged_length<S: HashByteSink>(tag: u8, byte_length: u64, sink: &mut S) -> Result<(), S::Error> {
    let mut header = [tag; 9];
    header[1..].copy_from_slice(&byte_length.to_be_bytes());
    sink.write_bytes(&header)
}

/// `writeArrayStartToHashStream`.
pub fn write_array_start<S: HashByteSink>(sink: &mut S) -> Result<(), S::Error> {
    sink.write_bytes(&[TAG_ARRAY_START])
}

/// `writeObjectStartToHashStream`.
pub fn write_object_start<S: HashByteSink>(sink: &mut S) -> Result<(), S::Error> {
    sink.write_bytes(&[TAG_OBJECT_START])
}

/// `writeContainerEndToHashStream`.
pub fn write_container_end<S: HashByteSink>(sink: &mut S) -> Result<(), S::Error> {
    sink.write_bytes(&[TAG_END])
}

/// `writeStringToHashStream` on inline text.
pub fn write_str<S: HashByteSink>(text: &str, sink: &mut S) -> Result<(), S::Error> {
    write_tagged_length(TAG_STRING, text.len() as u64, sink)?;
    sink.write_bytes(text.as_bytes())
}

/// `writeStringToHashStream`: length-prefixed UTF-8, so spilled text
/// contributes its precomputed digest and hashes like the same text inline.
pub fn write_text<S: HashByteSink>(text: &Text, sink: &mut S) -> Result<(), S::Error> {
    let lazy = match text {
        Text::Inline(text) => return write_str(text, sink),
        Text::Lazy(lazy) => lazy,
    };
    let byte_length = lazy
        .chunks()
        .iter()
        .map(|chunk| match chunk {
            LazyTextChunk::Inline(text) => text.len() as u64,
            LazyTextChunk::Blob(blob) => blob.text_byte_length,
        })
        .sum();
    write_tagged_length(TAG_STRING, byte_length, sink)?;
    for chunk in lazy.chunks() {
        match chunk {
            LazyTextChunk::Inline(text) => sink.write_bytes(text.as_bytes())?,
            LazyTextChunk::Blob(blob) => sink.write_blob(blob)?,
        }
    }
    Ok(())
}

/// `writeObjectToHashStream`, members in the order of their keys' UTF-16 code
/// units.
pub fn write_object<S: HashByteSink>(entries: &JsonObject, sink: &mut S) -> Result<(), S::Error> {
    let mut entries: Vec<(&String, &Json)> = entries.iter().collect();
    entries.sort_by(|(left, _), (right, _)| compare_code_units(left, right));
    write_object_start(sink)?;
    for (key, entry) in entries {
        write_str(key, sink)?;
        write_value(entry, sink)?;
    }
    write_container_end(sink)
}

/// `writeValueToHashStream`.
pub fn write_value<S: HashByteSink>(value: &Json, sink: &mut S) -> Result<(), S::Error> {
    match value {
        Json::Null => sink.write_bytes(&[TAG_NULL]),
        Json::Bool(value) => sink.write_bytes(&[if *value { TAG_TRUE } else { TAG_FALSE }]),
        Json::Number(floway_json::JsonNumber::Float(number)) if !number.is_finite() => sink.write_bytes(&[TAG_NULL]),
        Json::Number(number) => {
            let text = number.to_string();
            write_tagged_length(TAG_NUMBER, text.len() as u64, sink)?;
            sink.write_bytes(text.as_bytes())
        }
        Json::Text(text) => write_text(text, sink),
        Json::Array(items) => {
            write_array_start(sink)?;
            for item in items.iter() {
                write_value(item, sink)?;
            }
            write_container_end(sink)
        }
        Json::Object(entries) => write_object(entries, sink),
    }
}
