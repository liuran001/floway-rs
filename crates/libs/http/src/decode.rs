//! Response Content-Encoding decoding: `decodeContentEncoding` in
//! `libs/http/src/parser.ts` with Node's `br` and `zstd` decoders added.

use async_compression::tokio::bufread::{BrotliDecoder, GzipDecoder, ZlibDecoder, ZstdDecoder};
use futures_util::TryStreamExt;
use http::HeaderMap;
use http::header::{CONTENT_ENCODING, CONTENT_LENGTH};
use tokio::io::{AsyncRead, BufReader};
use tokio_util::io::{ReaderStream, StreamReader};

use crate::body::BodyStream;
use crate::error::{HttpError, ProtocolErrorCode};

/// Codings in the order the error message lists them: the portable pair,
/// then the Node runtime's.
const SUPPORTED: [&str; 4] = ["gzip", "deflate", "br", "zstd"];

#[derive(Clone, Copy)]
enum Coding {
    Gzip,
    Deflate,
    Brotli,
    Zstd,
}

/// The codings to unwrap, outermost first, or `None` when the body passes
/// through untouched.
fn plan(headers: &HeaderMap) -> Result<Option<Vec<Coding>>, HttpError> {
    // `Headers.get` joins repeated lines with ", ".
    let mut joined = String::new();
    let mut present = false;
    for value in headers.get_all(CONTENT_ENCODING) {
        if present {
            joined.push_str(", ");
        }
        present = true;
        joined.push_str(&String::from_utf8_lossy(value.as_bytes()));
    }
    if !present {
        return Ok(None);
    }
    let lowered = joined.to_lowercase();
    let codings: Vec<&str> = lowered.split(',').map(str::trim).filter(|c| *c != "identity").collect();
    if codings.is_empty() {
        return Ok(None);
    }
    // RFC 9110 §8.4 lists codings in application order; unwrap in reverse.
    // https://www.rfc-editor.org/rfc/rfc9110.html#section-8.4
    codings
        .iter()
        .rev()
        .map(|coding| match *coding {
            "gzip" => Ok(Coding::Gzip),
            "deflate" => Ok(Coding::Deflate),
            "br" => Ok(Coding::Brotli),
            "zstd" => Ok(Coding::Zstd),
            other => Err(HttpError::protocol(
                ProtocolErrorCode::UnsupportedContentEncoding,
                format!(
                    "socket transport cannot decode upstream Content-Encoding {}; supported codings are {}",
                    serde_like_quote(other),
                    SUPPORTED.join(", ")
                ),
                None,
            )),
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

fn serde_like_quote(value: &str) -> String {
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

type Reader = Box<dyn AsyncRead + Send + Unpin>;

fn wrap(reader: Reader, coding: Coding) -> Reader {
    let buffered = BufReader::new(reader);
    match coding {
        Coding::Gzip => Box::new(GzipDecoder::new(buffered)),
        // `DecompressionStream('deflate')` is the zlib format (RFC 1950).
        Coding::Deflate => Box::new(ZlibDecoder::new(buffered)),
        Coding::Brotli => Box::new(BrotliDecoder::new(buffered)),
        Coding::Zstd => Box::new(ZstdDecoder::new(buffered)),
    }
}

/// Decode `body` per the Content-Encoding in `headers`, removing the
/// Content-Encoding and Content-Length headers when anything is decoded.
pub(crate) fn decode_content_encoding(body: BodyStream, headers: &mut HeaderMap) -> Result<BodyStream, HttpError> {
    let Some(codings) = plan(headers)? else { return Ok(body) };

    let mut reader: Reader = Box::new(StreamReader::new(body.map_err(std::io::Error::other)));
    for coding in codings {
        reader = wrap(reader, coding);
    }
    headers.remove(CONTENT_ENCODING);
    headers.remove(CONTENT_LENGTH);
    Ok(Box::pin(ReaderStream::new(reader).map_err(|error| {
        // A failure of the raw body comes back out unchanged; anything else
        // is the decoder rejecting the bytes, which `DecompressionStream`
        // reports as an untagged TypeError.
        match error.downcast::<HttpError>() {
            Ok(typed) => typed,
            Err(error) => HttpError::Local(error.to_string()),
        }
    })))
}
