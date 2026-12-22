//! Values of upstreams that carry Floway's own bytes behind theirs. Port of
//! `upstreams/core/runtime/src/opaque-trailer.ts`.

use anyhow::{Result, bail};
use floway_json::{
    decode_canonical_base64, decode_canonical_base64url, encode_base64, encode_base64url,
    string::{code_units, lone_surrogate},
};

/// How a value spells its bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpaqueValueOrigin {
    /// Not an encoding: the bytes are the text's UTF-16 code units.
    Raw,
    Base64,
    Base64Url,
}

impl OpaqueValueOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Raw => "raw",
            Self::Base64 => "base64",
            Self::Base64Url => "base64url",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedOpaqueValue {
    pub bytes: Vec<u8>,
    pub origin: OpaqueValueOrigin,
}

const LENGTH_MARKER: usize = 2;
pub const MAX_OPAQUE_TRAILER_BYTES: usize = 0xffff;

pub fn decode_opaque_value(value: &str) -> DecodedOpaqueValue {
    let encoded = |bytes: Option<Vec<u8>>, origin| Some(DecodedOpaqueValue { bytes: bytes?, origin });
    (!value.is_empty())
        .then(|| {
            encoded(decode_canonical_base64(value), OpaqueValueOrigin::Base64)
                .or_else(|| encoded(decode_canonical_base64url(value), OpaqueValueOrigin::Base64Url))
        })
        .flatten()
        .unwrap_or_else(|| DecodedOpaqueValue {
            bytes: code_units(value).flat_map(u16::to_be_bytes).collect(),
            origin: OpaqueValueOrigin::Raw,
        })
}

pub fn encode_opaque_value(bytes: &[u8], origin: OpaqueValueOrigin) -> Result<String> {
    Ok(match origin {
        OpaqueValueOrigin::Base64 => encode_base64(bytes),
        OpaqueValueOrigin::Base64Url => encode_base64url(bytes),
        OpaqueValueOrigin::Raw => {
            let (units, []) = bytes.as_chunks::<2>() else {
                bail!("Raw opaque value has an odd byte length");
            };
            char::decode_utf16(units.iter().map(|unit| u16::from_be_bytes(*unit)))
                .map(|unit| unit.unwrap_or_else(|unpaired| lone_surrogate(unpaired.unpaired_surrogate())))
                .collect()
        }
    })
}

/// The value with `trailer` and its length behind the original's bytes.
pub fn append_opaque_trailer(original: Option<&DecodedOpaqueValue>, trailer: &[u8]) -> Result<String> {
    let Some(length) = u16::try_from(trailer.len()).ok() else {
        bail!("Opaque trailer exceeds the 2-byte length marker");
    };
    let mut framed = original.map_or_else(Vec::new, |original| original.bytes.clone());
    framed.extend_from_slice(trailer);
    framed.extend(length.to_be_bytes());
    Ok(match original {
        Some(original) if original.origin == OpaqueValueOrigin::Base64Url => encode_base64url(&framed),
        _ => encode_base64(&framed),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitOpaqueTrailer {
    bytes: Vec<u8>,
    original: usize,
}

impl SplitOpaqueTrailer {
    pub fn original(&self) -> &[u8] {
        &self.bytes[..self.original]
    }

    pub fn trailer(&self) -> &[u8] {
        &self.bytes[self.original..]
    }
}

pub fn split_opaque_trailer(value: &str, minimum_trailer: usize) -> Option<SplitOpaqueTrailer> {
    let mut bytes = decode_canonical_base64(value).or_else(|| decode_canonical_base64url(value))?;
    let marker = bytes.len().checked_sub(LENGTH_MARKER)?;
    let trailer = usize::from(u16::from_be_bytes([bytes[marker], bytes[marker + 1]]));
    let original = marker.checked_sub(trailer)?;
    bytes.truncate(marker);
    (trailer >= minimum_trailer).then_some(SplitOpaqueTrailer { bytes, original })
}
