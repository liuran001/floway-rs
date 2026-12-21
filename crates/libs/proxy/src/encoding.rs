//! `libs/proxy/shared/src/encoding.ts`: WHATWG forgiving-base64 decoding
//! (the Web `atob` input policy) and its base64url variant.

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Base64Error {
    #[error("Invalid base64 length")]
    Length,
    #[error("Invalid base64 character")]
    Character,
}

fn sextet(b: u8) -> Option<u32> {
    ALPHABET.iter().position(|a| *a == b).map(|i| i as u32)
}

/// `base64DecodeBytes`: ASCII whitespace dropped, padding optional, the
/// unused bits of a final partial group ignored.
/// <https://infra.spec.whatwg.org/#forgiving-base64-decode>
pub fn base64_decode(value: &str) -> Result<Vec<u8>, Base64Error> {
    // UTF-16 code units, so the length rules count as JS `.length` does.
    let mut data: Vec<u16> = value
        .encode_utf16()
        .filter(|u| !matches!(u, 0x09 | 0x0a | 0x0c | 0x0d | 0x20))
        .collect();
    let pad = u16::from(b'=');
    if data.len().is_multiple_of(4) {
        if data.ends_with(&[pad, pad]) {
            data.truncate(data.len() - 2);
        } else if data.ends_with(&[pad]) {
            data.truncate(data.len() - 1);
        }
    }
    if data.len() % 4 == 1 {
        return Err(Base64Error::Length);
    }
    let values: Vec<u32> = data
        .iter()
        .map(|u| u8::try_from(*u).ok().and_then(sextet).ok_or(Base64Error::Character))
        .collect::<Result<_, _>>()?;
    let mut out = Vec::with_capacity(values.len() * 3 / 4);
    for group in values.chunks(4) {
        let mut acc = 0u32;
        for (i, v) in group.iter().enumerate() {
            acc |= v << (18 - 6 * i);
        }
        let bytes = acc.to_be_bytes();
        out.extend_from_slice(&bytes[1..group.len()]);
    }
    Ok(out)
}

/// `base64UrlDecodeBytes`: `-` and `_` read as `+` and `/`.
pub fn base64url_decode(value: &str) -> Result<Vec<u8>, Base64Error> {
    base64_decode(&value.replace('-', "+").replace('_', "/"))
}
