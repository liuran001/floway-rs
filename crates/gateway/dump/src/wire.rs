//! Bodies inside the JSON the dashboard reads. Port of
//! `gateway/dump/src/wire.ts`.

use std::io::{self, Read, Write};

use anyhow::{Context as _, bail};
use floway_gateway_contracts::dump::{REDACTED_HEADER_VALUE, is_sensitive_header};
use floway_json::encode_base64;
use floway_protocols::common::media_type::MediaType;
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

/// `createBodyEncodingTracker`: a body is text if its content type says so and
/// the bytes, which come in pieces, agree.
pub(crate) struct EncodingTracker {
    is_text: bool,
    /// The start of a character that the pieces so far end in.
    cut: Vec<u8>,
}

impl EncodingTracker {
    pub(crate) fn new(content_type: &str) -> Self {
        Self {
            is_text: MediaType::parse(content_type).is_some_and(|media| media.is_textual()),
            cut: Vec::new(),
        }
    }

    pub(crate) fn push(&mut self, mut piece: &[u8]) {
        while self.is_text && !self.cut.is_empty() {
            let Some((byte, rest)) = piece.split_first() else {
                return;
            };
            self.cut.push(*byte);
            piece = rest;
            match std::str::from_utf8(&self.cut) {
                Ok(_) => self.cut.clear(),
                Err(error) => self.is_text = error.error_len().is_none(),
            }
        }
        if !self.is_text {
            return;
        }
        if let Err(error) = std::str::from_utf8(piece) {
            self.is_text = error.error_len().is_none();
            self.cut.extend_from_slice(&piece[error.valid_up_to()..]);
        }
    }

    pub(crate) fn finish(&self) -> Encoding {
        if self.is_text && self.cut.is_empty() {
            Encoding::Utf8
        } else {
            Encoding::Base64
        }
    }
}

/// `detectBytesEncoding`.
pub(crate) fn encoding_of(body: &[u8], content_type: &str) -> Encoding {
    let mut tracker = EncodingTracker::new(content_type);
    tracker.push(body);
    tracker.finish()
}

/// `chooseBodyEncoding`. Bytes that are not declared to be text are not read.
pub(crate) fn choose_encoding(body: &mut dyn Read, content_type: &str) -> io::Result<Encoding> {
    let mut tracker = EncodingTracker::new(content_type);
    let mut buffer = vec![0; SLICE_BYTES];
    while tracker.is_text {
        let filled = fill(body, &mut buffer)?;
        tracker.push(&buffer[..filled]);
        if filled < buffer.len() {
            break;
        }
    }
    Ok(tracker.finish())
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

pub(crate) fn write_json(out: &mut dyn Write, value: &impl Serialize) -> anyhow::Result<()> {
    serde_json::to_writer(out, value).context("Cannot write JSON")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(content_type: &str, body: &[u8]) -> String {
        let encoding = choose_encoding(&mut &body[..], content_type).unwrap();
        assert_eq!(encoding, encoding_of(body, content_type));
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
    fn a_character_may_be_cut_between_pieces() {
        let encoding = |pieces: &[&[u8]]| {
            let mut tracker = EncodingTracker::new("text/plain");
            pieces.iter().for_each(|piece| tracker.push(piece));
            tracker.finish()
        };
        assert_eq!(
            encoding(&[b"a\xf0", b"\x9f", b"", b"\x98\x80b\xe2", b"\x82\xac"]),
            Encoding::Utf8
        );
        assert_eq!(encoding(&[b"a\xe2\x82", b"a"]), Encoding::Base64);
        assert_eq!(encoding(&[b"\xe2", b"\x82"]), Encoding::Base64);
        assert_eq!(encoding(&[b"\xff", b"a"]), Encoding::Base64);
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
