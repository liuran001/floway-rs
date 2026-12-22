//! Bodies inside the JSON the dashboard reads. Port of
//! `gateway/dump/src/wire.ts`.

use std::io::{self, Read, Write};

use anyhow::{Context as _, bail};
use bytes::{Buf as _, Bytes};
use floway_gateway_contracts::dump::{REDACTED_HEADER_VALUE, is_sensitive_header};
use floway_http::{BodyStream, RequestBody};
use floway_json::encode_base64;
use floway_protocols::common::media_type::MediaType;
use futures_util::StreamExt as _;
use serde::{Deserialize, Serialize};

use crate::record::HeaderLines;

/// A multiple of 3, so that every slice but the last encodes to unpadded
/// Base64 that joins into the Base64 of the whole.
const SLICE_BYTES: usize = 48 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Encoding {
    Utf8,
    Base64,
}

pub(crate) fn content_type_of(headers: &HeaderLines) -> &str {
    headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .map_or("", |(_, value)| value)
}

/// The owner of a key may read its dumps, but the upstream credentials in
/// them belong to the operator who granted the use of a model.
pub(crate) fn redact_sensitive_headers(headers: &mut HeaderLines) {
    for (name, value) in headers {
        if is_sensitive_header(name) {
            REDACTED_HEADER_VALUE.clone_into(value);
        }
    }
}

/// Reads until `buffer` is full or the body ends.
fn fill(body: &mut dyn Read, buffer: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match body.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

/// Hands `visit` the body as text. `false` when it is not UTF-8.
fn visit_utf8(body: &mut dyn Read, mut visit: impl FnMut(&str) -> io::Result<()>) -> io::Result<bool> {
    let mut buffer = vec![0; SLICE_BYTES];
    let mut kept = 0;
    loop {
        let read = fill(body, &mut buffer[kept..])?;
        let filled = kept + read;
        let valid = match std::str::from_utf8(&buffer[..filled]) {
            Ok(text) => {
                visit(text)?;
                filled
            }
            // A character may be cut by the end of the slice, not of the body.
            Err(error) if error.error_len().is_none() && read > 0 => {
                let valid = error.valid_up_to();
                visit(std::str::from_utf8(&buffer[..valid]).expect("checked"))?;
                valid
            }
            Err(_) => return Ok(false),
        };
        if read == 0 {
            return Ok(true);
        }
        buffer.copy_within(valid..filled, 0);
        kept = filled - valid;
    }
}

/// `chooseBodyEncoding`: text if the content type says so and the bytes agree.
/// Bytes that are not declared to be text are not read.
pub(crate) fn choose_encoding(body: &mut dyn Read, content_type: &str) -> io::Result<Encoding> {
    let is_textual = MediaType::parse(content_type).is_some_and(|media| media.is_textual());
    Ok(if is_textual && visit_utf8(body, |_| Ok(()))? {
        Encoding::Utf8
    } else {
        Encoding::Base64
    })
}

/// `renderBody`: the JSON of a `DumpBody`.
pub(crate) fn render_body(out: &mut dyn Write, encoding: Encoding, body: &mut dyn Read) -> anyhow::Result<()> {
    match encoding {
        Encoding::Utf8 => {
            out.write_all(br#"{"encoding":"utf8","data":""#)?;
            let mut escaped = String::new();
            let is_text = visit_utf8(body, |text| {
                escaped.clear();
                floway_json::write_string_content(text, &mut escaped);
                out.write_all(escaped.as_bytes())
            })?;
            if !is_text {
                bail!("The encoded data was not valid for encoding utf-8");
            }
        }
        Encoding::Base64 => {
            out.write_all(br#"{"encoding":"base64","data":""#)?;
            let mut buffer = vec![0; SLICE_BYTES];
            loop {
                let filled = fill(body, &mut buffer)?;
                out.write_all(encode_base64(&buffer[..filled]).as_bytes())?;
                if filled < buffer.len() {
                    break;
                }
            }
        }
    }
    out.write_all(br#""}"#)?;
    Ok(())
}

struct StreamReader {
    stream: BodyStream,
    chunk: Bytes,
    runtime: tokio::runtime::Handle,
}

impl Read for StreamReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        while self.chunk.is_empty() {
            match self.runtime.block_on(self.stream.next()) {
                Some(chunk) => self.chunk = chunk.map_err(io::Error::other)?,
                None => return Ok(0),
            }
        }
        let read = buffer.len().min(self.chunk.len());
        self.chunk.copy_to_slice(&mut buffer[..read]);
        Ok(read)
    }
}

/// Reads a request body on a thread of the blocking pool.
pub(crate) fn read_request_body(body: &RequestBody) -> Box<dyn Read + Send> {
    match body {
        RequestBody::Bytes(bytes) => Box::new(io::Cursor::new(bytes.clone())),
        RequestBody::Replayable(body) => Box::new(StreamReader {
            stream: body.open(),
            chunk: Bytes::new(),
            runtime: tokio::runtime::Handle::current(),
        }),
    }
}

pub(crate) fn write_json(out: &mut dyn Write, value: &impl Serialize) -> anyhow::Result<()> {
    serde_json::to_writer(out, value).context("Cannot write JSON")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(content_type: &str, body: &[u8]) -> String {
        let encoding = choose_encoding(&mut &body[..], content_type).unwrap();
        let mut out = Vec::new();
        render_body(&mut out, encoding, &mut &body[..]).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn text_is_written_as_text_when_it_is() {
        assert_eq!(
            render("application/json", "\u{feff}{\"é\":1}\n".as_bytes()),
            "{\"encoding\":\"utf8\",\"data\":\"\u{feff}{\\\"é\\\":1}\\n\"}"
        );
        assert_eq!(render("text/plain", b"\xff"), r#"{"encoding":"base64","data":"/w=="}"#);
        assert_eq!(render("image/png", b"abc"), r#"{"encoding":"base64","data":"YWJj"}"#);
        assert_eq!(render("", b""), r#"{"encoding":"base64","data":""}"#);
        // Cut within a character.
        assert_eq!(
            render("text/plain", b"a\xe2\x82"),
            r#"{"encoding":"base64","data":"YeKC"}"#
        );
    }

    #[test]
    fn slices_join() {
        for length in [SLICE_BYTES - 1, SLICE_BYTES, SLICE_BYTES + 1, 2 * SLICE_BYTES + 2] {
            let text = "€".repeat(length / 3 + 1);
            let body = &text.as_bytes()[..length.min(text.len())];
            let expected = match std::str::from_utf8(body) {
                Ok(text) => format!(r#"{{"encoding":"utf8","data":"{text}"}}"#),
                Err(_) => format!(r#"{{"encoding":"base64","data":"{}"}}"#, encode_base64(body)),
            };
            assert_eq!(render("text/plain", body), expected);
            assert_eq!(
                render("audio/wav", body),
                format!(r#"{{"encoding":"base64","data":"{}"}}"#, encode_base64(body))
            );
        }
    }
}
