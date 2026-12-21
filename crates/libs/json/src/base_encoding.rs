//! Base64 and hex with the semantics of the TC39 `Uint8Array.fromBase64` /
//! `toBase64` / `fromHex` / `toHex` methods that Floway's
//! `libs/json/shared/src/base-encoding.ts` uses.
//! <https://tc39.es/proposal-arraybuffer-base64/spec/>

/// The `SyntaxError` the TC39 decoders throw.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("SyntaxError: invalid {0} input")]
pub struct DecodeError(&'static str);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Alphabet {
    Base64,
    Base64Url,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LastChunk {
    Loose,
    Strict,
}

const STANDARD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const URL_SAFE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// ASCII whitespace per the Infra standard: TAB, LF, FF, CR, SPACE.
fn is_ascii_whitespace(c: u8) -> bool {
    matches!(c, b'\t' | b'\n' | 0x0c | b'\r' | b' ')
}

fn skip_whitespace(input: &[u8], mut index: usize) -> usize {
    while index < input.len() && is_ascii_whitespace(input[index]) {
        index += 1;
    }
    index
}

fn sextet(c: u8) -> Option<u8> {
    match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// DecodeBase64Chunk: `chunk` holds 2, 3 or 4 sextets.
fn decode_chunk(chunk: &[u8], throw_on_extra_bits: bool, out: &mut Vec<u8>) -> Result<(), DecodeError> {
    let mut n: u32 = 0;
    for i in 0..4 {
        n = n << 6 | u32::from(chunk.get(i).copied().unwrap_or(0));
    }
    let bytes = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
    let keep = chunk.len() - 1;
    if throw_on_extra_bits && keep < 3 && bytes[keep] != 0 {
        return Err(DecodeError("base64"));
    }
    out.extend_from_slice(&bytes[..keep]);
    Ok(())
}

/// FromBase64 without `maxLength` and without `stop-before-partial`.
fn from_base64(input: &str, alphabet: Alphabet, last_chunk: LastChunk) -> Result<Vec<u8>, DecodeError> {
    let err = DecodeError("base64");
    let input = input.as_bytes();
    let mut out = Vec::with_capacity(input.len() / 4 * 3 + 2);
    let mut chunk = [0u8; 4];
    let mut chunk_len = 0;
    let mut index = 0;
    loop {
        index = skip_whitespace(input, index);
        if index == input.len() {
            if chunk_len > 0 {
                if last_chunk == LastChunk::Strict || chunk_len == 1 {
                    return Err(err);
                }
                decode_chunk(&chunk[..chunk_len], false, &mut out)?;
            }
            return Ok(out);
        }
        let mut c = input[index];
        index += 1;
        if c == b'=' {
            if chunk_len < 2 {
                return Err(err);
            }
            index = skip_whitespace(input, index);
            if chunk_len == 2 {
                if index == input.len() {
                    return Err(err);
                }
                if input[index] == b'=' {
                    index = skip_whitespace(input, index + 1);
                }
            }
            if index < input.len() {
                return Err(err);
            }
            decode_chunk(&chunk[..chunk_len], last_chunk == LastChunk::Strict, &mut out)?;
            return Ok(out);
        }
        if alphabet == Alphabet::Base64Url {
            c = match c {
                b'+' | b'/' => return Err(err),
                b'-' => b'+',
                b'_' => b'/',
                other => other,
            };
        }
        chunk[chunk_len] = sextet(c).ok_or(err)?;
        chunk_len += 1;
        if chunk_len == 4 {
            decode_chunk(&chunk, false, &mut out)?;
            chunk_len = 0;
        }
    }
}

/// `fromBase64(value, { alphabet: 'base64', lastChunkHandling: 'loose' })`.
pub fn decode_forgiving_base64(value: &str) -> Result<Vec<u8>, DecodeError> {
    from_base64(value, Alphabet::Base64, LastChunk::Loose)
}

/// `fromBase64(value, { alphabet: 'base64url', lastChunkHandling: 'loose' })`.
pub fn decode_forgiving_base64url(value: &str) -> Result<Vec<u8>, DecodeError> {
    from_base64(value, Alphabet::Base64Url, LastChunk::Loose)
}

/// Canonical padded base64 only: no whitespace, correct padding, zero trailing bits.
pub fn decode_canonical_base64(value: &str) -> Option<Vec<u8>> {
    let length = value.len();
    if length & 3 != 0 {
        return None;
    }
    let padding = if value.ends_with("==") {
        2
    } else if value.ends_with('=') {
        1
    } else {
        0
    };
    let bytes = from_base64(value, Alphabet::Base64, LastChunk::Strict).ok()?;
    (bytes.len() == (length >> 2) * 3 - padding).then_some(bytes)
}

/// Canonical unpadded base64url only: no whitespace, no `=`, zero trailing bits.
pub fn decode_canonical_base64url(value: &str) -> Option<Vec<u8>> {
    let length = value.len();
    let remainder = length & 3;
    if remainder == 1 || value.ends_with('=') {
        return None;
    }
    let padded = match remainder {
        0 => value.to_owned(),
        2 => format!("{value}=="),
        _ => format!("{value}="),
    };
    let bytes = from_base64(&padded, Alphabet::Base64Url, LastChunk::Strict).ok()?;
    let expected = (length >> 2) * 3 + if remainder == 0 { 0 } else { remainder - 1 };
    (bytes.len() == expected).then_some(bytes)
}

fn to_base64(bytes: &[u8], table: &[u8; 64], pad: bool) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n = u32::from(c[0]) << 16 | u32::from(*c.get(1).unwrap_or(&0)) << 8 | u32::from(*c.get(2).unwrap_or(&0));
        let symbols = c.len() + 1;
        for i in 0..4 {
            if i < symbols {
                out.push(table[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else if pad {
                out.push('=');
            }
        }
    }
    out
}

/// `toBase64()`: standard alphabet, padded.
pub fn encode_base64(bytes: &[u8]) -> String {
    to_base64(bytes, STANDARD, true)
}

/// `toBase64({ alphabet: 'base64url', omitPadding: true })`.
pub fn encode_base64url(bytes: &[u8]) -> String {
    to_base64(bytes, URL_SAFE, false)
}

/// `toHex()`: lowercase.
pub fn encode_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(DIGITS[usize::from(b >> 4)] as char);
        out.push(DIGITS[usize::from(b & 15)] as char);
    }
    out
}

/// `fromHex()`: even length, hex digits of either case, nothing else.
pub fn decode_hex(value: &str) -> Result<Vec<u8>, DecodeError> {
    let err = DecodeError("hex");
    let input = value.as_bytes();
    if !input.len().is_multiple_of(2) {
        return Err(err);
    }
    let digit = |c: u8| (c as char).to_digit(16).map(|d| d as u8).ok_or(err);
    input
        .chunks(2)
        .map(|pair| Ok(digit(pair[0])? << 4 | digit(pair[1])?))
        .collect()
}
