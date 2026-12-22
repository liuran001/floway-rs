//! Text whose large parts live in files. Port of
//! `libs/json/shared/src/lazy-text.ts`.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ExternalBlobEncoding {
    #[serde(rename = "utf8")]
    Utf8,
    /// The file holds the bytes, the text is their canonical Base64.
    #[serde(rename = "base64-binary")]
    Base64Binary,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalBlobRef {
    pub file_key: String,
    pub encoding: ExternalBlobEncoding,
    pub raw_byte_length: u64,
    pub text_byte_length: u64,
    /// The text's UTF-8 length once JSON-escaped, so an HTTP body can state
    /// its `Content-Length` without reading the file.
    pub json_escaped_byte_length: u64,
    pub sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_hash: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LazyTextChunk {
    Inline(Arc<str>),
    Blob(Arc<ExternalBlobRef>),
}

impl LazyTextChunk {
    fn is_empty(&self) -> bool {
        match self {
            Self::Inline(text) => text.is_empty(),
            Self::Blob(blob) => blob.text_byte_length == 0,
        }
    }
}

/// At least one blob, no empty or adjacent inline chunks. Built by
/// [`Text::from_chunks`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LazyText(Arc<[LazyTextChunk]>);

impl LazyText {
    pub fn chunks(&self) -> &[LazyTextChunk] {
        &self.0
    }

    /// `strictBinaryLazyBase64DecodedByteLength`: the decoded length of
    /// canonical Base64, from the chunks' metadata alone. `None` unless every
    /// blob is binary, every inline chunk is Base64, blobs join on 3-byte
    /// boundaries and the final padding is right.
    pub fn strict_binary_base64_decoded_byte_length(&self) -> Option<u64> {
        let mut total = 0u64;
        for chunk in self.chunks() {
            total = total.checked_add(match chunk {
                LazyTextChunk::Inline(text) => {
                    text.bytes().all(is_base64_byte).then_some(())?;
                    text.len() as u64
                }
                LazyTextChunk::Blob(blob) => {
                    let expected = blob.raw_byte_length.div_ceil(3) * 4;
                    let consistent =
                        blob.encoding == ExternalBlobEncoding::Base64Binary && blob.text_byte_length == expected;
                    consistent.then_some(())?;
                    blob.text_byte_length
                }
            })?;
        }
        let chunks: Vec<&LazyTextChunk> = self.chunks().iter().filter(|chunk| !chunk.is_empty()).collect();
        let Some((last, before)) = chunks.split_last() else {
            return Some(0);
        };
        if !total.is_multiple_of(4) {
            return None;
        }
        // Padding may only end the text, so what precedes the last chunk ends
        // on a 3-byte boundary.
        let unpadded = before.iter().all(|chunk| match chunk {
            LazyTextChunk::Inline(text) => !text.contains('='),
            LazyTextChunk::Blob(blob) => blob.raw_byte_length % 3 == 0,
        });
        unpadded.then_some(())?;
        let padding = match last {
            LazyTextChunk::Blob(blob) => blob.raw_byte_length.next_multiple_of(3) - blob.raw_byte_length,
            LazyTextChunk::Inline(text) => {
                let data = text.trim_end_matches('=');
                let padding = text.len() - data.len();
                // The bits the padding leaves unused must be zero.
                let canonical = !data.contains('=')
                    && match (padding, data.bytes().last()) {
                        (0, _) => true,
                        (1, Some(last)) => b"AEIMQUYcgkosw048".contains(&last),
                        (2, Some(last)) => b"AQgw".contains(&last),
                        _ => false,
                    };
                canonical.then_some(())?;
                padding as u64
            }
        };
        Some(total / 4 * 3 - padding)
    }
}

fn is_base64_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=')
}

/// `TextValue`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Text {
    Inline(Arc<str>),
    Lazy(LazyText),
}

impl From<&str> for Text {
    fn from(text: &str) -> Self {
        Self::Inline(text.into())
    }
}

impl From<String> for Text {
    fn from(text: String) -> Self {
        Self::Inline(text.into())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineDataUrlMatch<T> {
    /// Up to and including the comma.
    pub header: String,
    pub mime_type: String,
    pub rest: T,
}

impl Text {
    /// `createLazyText`: inline text when no chunk is a blob.
    pub fn from_chunks(chunks: impl IntoIterator<Item = LazyTextChunk>) -> Self {
        let mut normalized: Vec<LazyTextChunk> = Vec::new();
        for chunk in chunks {
            match (normalized.last_mut(), &chunk) {
                (_, LazyTextChunk::Inline(text)) if text.is_empty() => {}
                (Some(LazyTextChunk::Inline(previous)), LazyTextChunk::Inline(text)) => {
                    *previous = [&**previous, text].concat().into();
                }
                _ => normalized.push(chunk),
            }
        }
        match normalized.as_slice() {
            [] => Self::from(""),
            [LazyTextChunk::Inline(text)] => Self::Inline(text.clone()),
            _ => Self::Lazy(LazyText(normalized.into())),
        }
    }

    /// `concatTextValues`, and the `lazy` template tag.
    pub fn concat<'t>(parts: impl IntoIterator<Item = &'t Text>) -> Self {
        Self::from_chunks(parts.into_iter().flat_map(|part| match part {
            Self::Inline(text) => vec![LazyTextChunk::Inline(text.clone())],
            Self::Lazy(lazy) => lazy.0.to_vec(),
        }))
    }

    /// `isTextValueNonEmpty`, negated.
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Inline(text) => text.is_empty(),
            Self::Lazy(lazy) => lazy.0.iter().all(LazyTextChunk::is_empty),
        }
    }

    /// `matchInlineDataUrlPrefix`: splits a `data:<type>/<subtype>…;base64,`
    /// header off, when all of it is inline.
    pub fn match_inline_data_url_prefix(&self) -> Option<InlineDataUrlMatch<Text>> {
        let (first, others) = match self {
            Self::Inline(text) => (text, &[][..]),
            Self::Lazy(lazy) => match lazy.chunks() {
                [LazyTextChunk::Inline(first), others @ ..] => (first, others),
                _ => return None,
            },
        };
        let found = match_inline_data_url_prefix(first)?;
        Some(InlineDataUrlMatch {
            rest: Self::from_chunks(
                std::iter::once(LazyTextChunk::Inline(found.rest.into())).chain(others.iter().cloned()),
            ),
            header: found.header,
            mime_type: found.mime_type,
        })
    }
}

/// `matchInlineDataUrlPrefix` on plain text.
pub fn match_inline_data_url_prefix(text: &str) -> Option<InlineDataUrlMatch<&str>> {
    let (head, rest) = text.split_once(',')?;
    let (scheme, media) = head.split_at_checked(5)?;
    if !scheme.eq_ignore_ascii_case("data:") {
        return None;
    }
    let (mime_type, parameters) = media.split_once(';')?;
    let encoding = parameters.rsplit(';').next()?;
    let (kind, subtype) = mime_type.split_once('/')?;
    if !encoding.eq_ignore_ascii_case("base64") || !is_token(kind) || !is_token(subtype) {
        return None;
    }
    Some(InlineDataUrlMatch {
        header: format!("{head},"),
        mime_type: mime_type.to_owned(),
        rest,
    })
}

/// An RFC 9110 token.
fn is_token(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}
