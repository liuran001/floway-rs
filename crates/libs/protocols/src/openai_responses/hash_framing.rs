//! The byte encoding Responses content hashes are taken over. Port of
//! `libs/protocols/src/openai-responses/hash-framing.ts`.
//!
//! The encoding is deterministic, prefix-free and injective over JSON values,
//! so consecutive values can share one hash stream without delimiters.

use std::borrow::Cow;

use floway_json::string::{compare_code_units, wtf8};
use floway_json::{ExternalBlobRef, Json, JsonObject, LazyTextChunk, Text};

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

/// `IncrementalHashStream`: a sink whose state can be taken out and spliced
/// into another stream.
pub trait HashStream: HashByteSink {
    type Checkpoint: Clone + PartialEq;

    fn write_checkpoint(&mut self, checkpoint: &Self::Checkpoint) -> Result<(), Self::Error>;
    fn checkpoint(&mut self) -> Self::Checkpoint;
}

/// `IncrementalByteHasher`, which keeps protocol and upstream code independent
/// of the hash.
pub trait StreamHasher {
    type Checkpoint: Clone + PartialEq;
    type Error;
    type Stream<'h>: HashStream<Checkpoint = Self::Checkpoint, Error = Self::Error>
    where
        Self: 'h;

    fn stream(&self) -> Self::Stream<'_>;
    /// A stream that continues where `checkpoint` was taken.
    fn resume(&self, checkpoint: &Self::Checkpoint) -> Result<Self::Stream<'_>, Self::Error>;
    /// The hash of everything `checkpoint` was taken over.
    fn finalize(&self, checkpoint: &Self::Checkpoint) -> Result<String, Self::Error>;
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

/// `writeStringToHashStream` on inline text: length-prefixed UTF-8, and
/// WTF-8 where the text holds half a surrogate pair.
pub fn write_str<S: HashByteSink>(text: &str, sink: &mut S) -> Result<(), S::Error> {
    let bytes = wtf8(text);
    write_tagged_length(TAG_STRING, bytes.len() as u64, sink)?;
    sink.write_bytes(&bytes)
}

/// `writeStringToHashStream`. Spilled text contributes its precomputed digest
/// and hashes like the same text inline.
pub fn write_text<S: HashByteSink>(text: &Text, sink: &mut S) -> Result<(), S::Error> {
    write_joined_text(std::slice::from_ref(text), sink)
}

/// [`write_text`] on the concatenation of `texts`.
pub fn write_joined_text<S: HashByteSink>(texts: &[Text], sink: &mut S) -> Result<(), S::Error> {
    let halves = |text: &Text| match text {
        Text::Inline(text) => matches!(wtf8(text), Cow::Owned(_)),
        Text::Lazy(_) => false,
    };
    // Two texts may each hold half of one character.
    if let [_, _, ..] = texts
        && texts.iter().any(halves)
    {
        return write_text(&Text::concat(texts), sink);
    }
    let chunk_length = |chunk: &LazyTextChunk| match chunk {
        LazyTextChunk::Inline(text) => wtf8(text).len() as u64,
        LazyTextChunk::Blob(blob) => blob.text_byte_length,
    };
    let byte_length = texts.iter().map(|text| match text {
        Text::Inline(text) => wtf8(text).len() as u64,
        Text::Lazy(lazy) => lazy.chunks().iter().map(chunk_length).sum(),
    });
    write_tagged_length(TAG_STRING, byte_length.sum(), sink)?;
    for text in texts {
        let lazy = match text {
            Text::Inline(text) => {
                sink.write_bytes(&wtf8(text))?;
                continue;
            }
            Text::Lazy(lazy) => lazy,
        };
        for chunk in lazy.chunks() {
            match chunk {
                LazyTextChunk::Inline(text) => sink.write_bytes(&wtf8(text))?,
                LazyTextChunk::Blob(blob) => sink.write_blob(blob)?,
            }
        }
    }
    Ok(())
}

/// `writeObjectToHashStream`, members in the order of their keys' UTF-16 code
/// units.
pub fn write_object<S: HashByteSink>(entries: &JsonObject, sink: &mut S) -> Result<(), S::Error> {
    write_object_with(entries, sink, |_, _| true, |_, value, sink| write_value(value, sink))
}

/// [`write_object`] of the members `keep` holds for, their values written by
/// `write`.
pub fn write_object_with<S: HashByteSink>(
    entries: &JsonObject,
    sink: &mut S,
    keep: impl Fn(&str, &Json) -> bool,
    write: impl Fn(&str, &Json, &mut S) -> Result<(), S::Error>,
) -> Result<(), S::Error> {
    let mut entries: Vec<(&String, &Json)> = entries.iter().filter(|(key, value)| keep(key, value)).collect();
    entries.sort_by(|(left, _), (right, _)| compare_code_units(left, right));
    write_object_start(sink)?;
    for (key, value) in entries {
        write_str(key, sink)?;
        write(key, value, sink)?;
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
