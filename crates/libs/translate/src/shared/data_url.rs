//! Port of `shared/data-url.ts`.

use floway_json::{ExternalBlobEncoding, LazyTextChunk, Text, encode_base64, string};

use super::utf16_prefix;
use crate::error::TranslateError;

const BASE64_MARKER: &str = ";base64";

pub(crate) struct DataUrl {
    pub media_type: Option<String>,
    pub data: Text,
}

fn leading_text(value: &Text) -> &str {
    match value {
        Text::Inline(text) => text,
        Text::Lazy(lazy) => match lazy.chunks().first() {
            Some(LazyTextChunk::Inline(text)) => text,
            _ => "",
        },
    }
}

/// What follows `data:`.
fn after_scheme(text: &str) -> Option<&str> {
    let scheme = text.get(..5)?;
    scheme.eq_ignore_ascii_case("data:").then(|| &text[5..])
}

pub(crate) fn is_data_url(value: &Text) -> bool {
    after_scheme(leading_text(value)).is_some()
}

/// The part before the first colon, in lower case.
pub(crate) fn url_scheme(value: &Text) -> String {
    leading_text(value)
        .split_once(':')
        .map_or_else(String::new, |(scheme, _)| scheme.to_lowercase())
}

/// `toBase64DataURL`.
pub(crate) fn to_base64_data_url(media_type: &str, data: &Text) -> Text {
    Text::concat([&format!("data:{media_type}{BASE64_MARKER},").into(), data])
}

/// The media type before `;base64`, or all of a header without it.
fn media_type(header: &str) -> Option<String> {
    match header {
        "" => None,
        header if header.starts_with(';') => Some(format!("text/plain{header}")),
        header => Some(header.to_owned()),
    }
}

fn base64_header(header: &str) -> Option<&str> {
    let split = header.len().checked_sub(BASE64_MARKER.len())?;
    let marker = header.get(split..)?;
    marker.eq_ignore_ascii_case(BASE64_MARKER).then(|| &header[..split])
}

/// Reads a data URL whose bytes are spilled as they are in the URL.
fn parse_lazy(chunks: &[LazyTextChunk]) -> Option<DataUrl> {
    let [LazyTextChunk::Inline(first), rest @ ..] = chunks else {
        return None;
    };
    let (header, tail) = after_scheme(first)?.split_once(',')?;
    let header = base64_header(header)?;
    let is_plain = |chunk: &LazyTextChunk| match chunk {
        LazyTextChunk::Inline(text) => !text.contains('%'),
        LazyTextChunk::Blob(blob) => blob.encoding == ExternalBlobEncoding::Base64Binary,
    };
    if tail.contains('%') || !rest.iter().all(is_plain) {
        return None;
    }
    let tail = (!tail.is_empty()).then(|| LazyTextChunk::Inline(tail.into()));
    Some(DataUrl {
        media_type: media_type(header),
        data: Text::from_chunks(tail.into_iter().chain(rest.iter().cloned())),
    })
}

/// `dataUrlNeedsUnspill`.
pub(crate) fn needs_unspill(value: &Text) -> bool {
    match value {
        Text::Inline(_) => false,
        Text::Lazy(lazy) => is_data_url(value) && parse_lazy(lazy.chunks()).is_none(),
    }
}

/// `parseDataURL`.
pub(crate) fn parse(url: &Text) -> Result<DataUrl, TranslateError> {
    let url = match url {
        Text::Lazy(lazy) => {
            return parse_lazy(lazy.chunks())
                .ok_or_else(|| TranslateError::input("Lazy data URL requires unspilling before parsing."));
        }
        Text::Inline(url) => url,
    };
    let Some((header, body)) = after_scheme(url).and_then(|url| url.split_once(',')) else {
        return Err(TranslateError::input(format!(
            "Expected a data URL, got '{}'.",
            utf16_prefix(url, 32)
        )));
    };
    Ok(match base64_header(header) {
        Some(header) => DataUrl {
            media_type: media_type(header),
            data: if body.contains('%') {
                // Base64 is ASCII, and what is not reads as Latin-1.
                percent_decode(body)
                    .into_iter()
                    .map(char::from)
                    .collect::<String>()
                    .into()
            } else {
                body.into()
            },
        },
        None => DataUrl {
            media_type: media_type(header),
            data: encode_base64(&percent_decode(body)).into(),
        },
    })
}

fn percent_decode(text: &str) -> Vec<u8> {
    let bytes = string::to_well_formed(text);
    let mut out = Vec::with_capacity(bytes.len());
    let mut rest = bytes.as_bytes();
    while let [first, tail @ ..] = rest {
        let digit = |byte: u8| char::from(byte).to_digit(16);
        if let (b'%', [high, low, after @ ..]) = (first, tail)
            && let (Some(high), Some(low)) = (digit(*high), digit(*low))
        {
            out.push((high * 16 + low) as u8);
            rest = after;
        } else {
            out.push(*first);
            rest = tail;
        }
    }
    out
}
