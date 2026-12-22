//! Seals what a translated turn was before translation, for the client to
//! carry. Port of `pipelines/chat/common/lib/sidecar-codec.ts`.
//!
//! A sidecar is base64 of an HMAC and of the CBOR (RFC 8949) it signs. The
//! CBOR is written byte for byte as cbor-x does, so both implementations read
//! each other's:
//! <https://github.com/kriszyp/cbor-x/blob/v1.6.9/encode.js>

use std::borrow::Cow;
use std::sync::Arc;

use anyhow::{Result, bail};
use floway_gateway_repo::server_secret::{ServerSecretDomain, derive_server_secret_subkey};
use floway_json::string::{lone_surrogate, wtf8};
use floway_json::{
    Json, JsonNumber, JsonObject, base_encoding::decode_forgiving_base64, decode_canonical_base64,
    decode_canonical_base64url, encode_base64, encode_base64url,
};
use floway_translate::{SidecarCodec, SidecarValue};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

/// What a sidecar is about, so that one is not taken for another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum SidecarDomain {
    TranslatedAssistantTurn = 0,
    OpenAIResponsesHostedToolCall = 1,
    GeminiGenerateContentHostedToolCall = 2,
}

const SIGNATURE: usize = 32;

// https://www.iana.org/assignments/cbor-tags/cbor-tags.xhtml
const BASE64URL_TAG: u64 = 21;
const BASE64_TAG: u64 = 22;
/// A string with lone surrogates, as WTF-8.
const WTF8_TAG: u64 = 273;
/// Tags from here on are the translator's.
const APPLICATION_TAGS: u64 = 65_536;
/// A number in its own spelling, except that this one is the codec's.
const RAW_JSON_TAG: u64 = 65_539;

/// Shorter texts are not worth a look for whether they are base64.
const MIN_BINARY_LENGTH: usize = 22;

/// The first byte's major type, and the argument in the fewest bytes.
fn write_head(major: u8, argument: u64, out: &mut Vec<u8>) {
    let major = major << 5;
    if argument < 24 {
        out.push(major | argument as u8);
    } else if let Ok(argument) = u8::try_from(argument) {
        out.extend([major | 24, argument]);
    } else if let Ok(argument) = u16::try_from(argument) {
        out.push(major | 25);
        out.extend(argument.to_be_bytes());
    } else if let Ok(argument) = u32::try_from(argument) {
        out.push(major | 26);
        out.extend(argument.to_be_bytes());
    } else {
        out.push(major | 27);
        out.extend(argument.to_be_bytes());
    }
}

fn write_bytes(bytes: &[u8], out: &mut Vec<u8>) {
    write_head(2, bytes.len() as u64, out);
    out.extend_from_slice(bytes);
}

fn write_text(text: &str, out: &mut Vec<u8>) {
    match wtf8(text) {
        Cow::Borrowed(text) => {
            write_head(3, text.len() as u64, out);
            out.extend_from_slice(text);
        }
        Cow::Owned(text) => {
            write_head(6, WTF8_TAG, out);
            write_bytes(&text, out);
        }
    }
}

/// Integers of up to 32 bits as such, all else as a double.
fn write_number(value: f64, out: &mut Vec<u8>) {
    let range = -4_294_967_296.0..4_294_967_296.0;
    if value.fract() != 0.0 || !range.contains(&value) {
        out.push(0xfb);
        out.extend(value.to_be_bytes());
    } else if value >= 0.0 {
        write_head(0, value as u64, out);
    } else {
        write_head(1, (-1.0 - value) as u64, out);
    }
}

/// `is_tagged` content belongs to the translator and is kept as it is.
fn write(value: &SidecarValue, is_tagged: bool, out: &mut Vec<u8>) {
    match value {
        SidecarValue::Null => out.push(0xf6),
        SidecarValue::Bool(value) => out.push(0xf4 | u8::from(*value)),
        SidecarValue::Number(JsonNumber::Float(value)) => write_number(*value, out),
        SidecarValue::Number(JsonNumber::Raw(spelling)) => {
            write_head(6, RAW_JSON_TAG, out);
            write_text(spelling, out);
        }
        SidecarValue::Text(text) if text.len() >= MIN_BINARY_LENGTH && !is_tagged => {
            let (tag, bytes) = if let Some(bytes) = decode_canonical_base64(text) {
                (BASE64_TAG, bytes)
            } else if let Some(bytes) = decode_canonical_base64url(text) {
                (BASE64URL_TAG, bytes)
            } else {
                return write_text(text, out);
            };
            write_head(6, tag, out);
            write_bytes(&bytes, out);
        }
        SidecarValue::Text(text) => write_text(text, out),
        SidecarValue::Bytes(bytes) => write_bytes(bytes, out),
        SidecarValue::Array(items) => {
            write_head(4, items.len() as u64, out);
            for item in items {
                write(item, is_tagged, out);
            }
        }
        SidecarValue::Map(entries) => {
            // cbor-x reserves two bytes for the size before it knows it.
            match u16::try_from(entries.len()) {
                Ok(size) => {
                    out.push(0xb9);
                    out.extend(size.to_be_bytes());
                }
                Err(_) => write_head(5, entries.len() as u64, out),
            }
            for (key, value) in entries {
                write_text(key, out);
                write(value, is_tagged, out);
            }
        }
        SidecarValue::Tagged(tag, content) => {
            write_head(6, *tag, out);
            write(content, true, out);
        }
    }
}

struct Reader<'b>(&'b [u8]);

/// What may be missing where a value is expected.
enum Item {
    Value(SidecarValue),
    Undefined,
}

impl<'b> Reader<'b> {
    fn take(&mut self, length: u64) -> Result<&'b [u8]> {
        let taken = usize::try_from(length)
            .ok()
            .and_then(|length| self.0.split_at_checked(length));
        let Some((taken, rest)) = taken else {
            bail!("Unexpected end of CBOR data");
        };
        self.0 = rest;
        Ok(taken)
    }

    fn unsigned(&mut self, bytes: u64) -> Result<u64> {
        let taken = self.take(bytes)?;
        Ok(taken.iter().fold(0, |value, byte| value << 8 | u64::from(*byte)))
    }

    fn argument(&mut self, info: u8) -> Result<u64> {
        match info {
            0..24 => Ok(info.into()),
            24..28 => self.unsigned(1 << (info - 24)),
            _ => bail!("Unsupported CBOR length {info}"),
        }
    }

    fn value(&mut self) -> Result<SidecarValue> {
        Ok(match self.item()? {
            Item::Value(value) => value,
            Item::Undefined => SidecarValue::Null,
        })
    }

    fn item(&mut self) -> Result<Item> {
        let number = |value| SidecarValue::Number(JsonNumber::Float(value));
        let first = self.take(1)?[0];
        let (major, info) = (first >> 5, first & 0x1f);
        if major == 7 {
            return Ok(Item::Value(match info {
                20 | 21 => SidecarValue::Bool(info == 21),
                22 => SidecarValue::Null,
                23 => return Ok(Item::Undefined),
                26 => number(f32::from_bits(self.unsigned(4)? as u32).into()),
                27 => number(f64::from_bits(self.unsigned(8)?)),
                _ => bail!("Unknown CBOR token {first:#x}"),
            }));
        }
        let argument = self.argument(info)?;
        Ok(Item::Value(match major {
            0 => number(argument as f64),
            1 => number(-1.0 - argument as f64),
            2 => SidecarValue::Bytes(self.take(argument)?.to_vec()),
            3 => SidecarValue::Text(String::from_utf8_lossy(self.take(argument)?).into()),
            4 => {
                // An item takes a byte or more.
                let mut items = Vec::with_capacity(self.0.len().min(argument as usize));
                for _ in 0..argument {
                    items.push(self.value()?);
                }
                SidecarValue::Array(items)
            }
            5 => {
                let mut entries = Vec::with_capacity(self.0.len().min(argument as usize));
                for _ in 0..argument {
                    let SidecarValue::Text(key) = self.value()? else {
                        bail!("Expected a text as the key of a CBOR map");
                    };
                    if let Item::Value(value) = self.item()? {
                        entries.push((String::from(&*key), value));
                    }
                }
                SidecarValue::Map(entries)
            }
            _ => tagged(argument, self.value()?)?,
        }))
    }
}

fn tagged(tag: u64, content: SidecarValue) -> Result<SidecarValue> {
    Ok(match (tag, content) {
        (BASE64_TAG, SidecarValue::Bytes(bytes)) => SidecarValue::Text(encode_base64(&bytes).into()),
        (BASE64_TAG, _) => bail!("Base64 sidecar tag requires bytes"),
        (BASE64URL_TAG, SidecarValue::Bytes(bytes)) => SidecarValue::Text(encode_base64url(&bytes).into()),
        (BASE64URL_TAG, _) => bail!("Base64URL sidecar tag requires bytes"),
        (WTF8_TAG, SidecarValue::Bytes(bytes)) => SidecarValue::Text(from_wtf8(&bytes).into()),
        (RAW_JSON_TAG, SidecarValue::Text(spelling)) => SidecarValue::Number(JsonNumber::Raw(spelling)),
        (RAW_JSON_TAG, _) => bail!("Raw JSON sidecar tag requires a string"),
        (APPLICATION_TAGS.., content) => SidecarValue::Tagged(tag, Box::new(content)),
        _ => bail!("Unknown CBOR tag {tag}"),
    })
}

fn from_wtf8(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len());
    let mut rest = bytes;
    while !rest.is_empty() {
        let valid = match std::str::from_utf8(rest) {
            Ok(valid) => valid,
            Err(error) => std::str::from_utf8(&rest[..error.valid_up_to()]).expect("checked"),
        };
        text.push_str(valid);
        rest = &rest[valid.len()..];
        if let [first, second, third, after @ ..] = rest {
            let bits = |byte: u8, mask: u8| u16::from(byte & mask);
            text.push(lone_surrogate(
                bits(*first, 0x0f) << 12 | bits(*second, 0x3f) << 6 | bits(*third, 0x3f),
            ));
            rest = after;
        } else {
            break;
        }
    }
    text
}

/// JSON as a sidecar holds it.
pub fn from_json(value: &Json) -> Result<SidecarValue> {
    Ok(match value {
        Json::Null => SidecarValue::Null,
        Json::Bool(value) => SidecarValue::Bool(*value),
        Json::Number(value) => SidecarValue::Number(value.clone()),
        Json::Text(_) => match value.as_str() {
            Some(text) => SidecarValue::Text(text.into()),
            None => bail!("A text that was spilled into a file cannot be put into a sidecar"),
        },
        Json::Array(items) => SidecarValue::Array(items.iter().map(from_json).collect::<Result<_>>()?),
        Json::Object(fields) => {
            let fields = fields.iter().map(|(name, value)| Ok((name.clone(), from_json(value)?)));
            SidecarValue::Map(fields.collect::<Result<_>>()?)
        }
    })
}

/// What [`from_json`] put into a sidecar.
pub fn to_json(value: SidecarValue) -> Result<Json> {
    Ok(match value {
        SidecarValue::Null => Json::Null,
        SidecarValue::Bool(value) => value.into(),
        SidecarValue::Number(value) => Json::Number(value),
        SidecarValue::Text(text) => (*text).into(),
        SidecarValue::Array(items) => items.into_iter().map(to_json).collect::<Result<Vec<_>>>()?.into(),
        SidecarValue::Map(fields) => {
            let fields = fields.into_iter().map(|(name, value)| Ok((name, to_json(value)?)));
            fields.collect::<Result<JsonObject>>()?.into()
        }
        SidecarValue::Bytes(_) | SidecarValue::Tagged(..) => bail!("The sidecar holds more than JSON"),
    })
}

/// The sidecars of one API key: `createSidecarCodecFactory`.
#[derive(Clone)]
pub struct Sidecars(Hmac<Sha256>);

impl Sidecars {
    pub fn new(server_secret: &str) -> Result<Self> {
        let key = derive_server_secret_subkey(server_secret, ServerSecretDomain::Sidecar)?;
        Ok(Self(
            Hmac::new_from_slice(&key).expect("an HMAC key may have any length"),
        ))
    }

    pub fn codec(&self, domain: SidecarDomain) -> Arc<dyn SidecarCodec> {
        Arc::new(DomainCodec {
            sidecars: self.clone(),
            domain,
        })
    }
}

struct DomainCodec {
    sidecars: Sidecars,
    domain: SidecarDomain,
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

impl SidecarCodec for DomainCodec {
    fn encode(&self, sidecar: SidecarValue) -> Result<String, BoxError> {
        let domain = SidecarValue::Number(JsonNumber::Float(f64::from(self.domain as u8)));
        let envelope = SidecarValue::Map(vec![("domain".to_owned(), domain), ("payload".to_owned(), sidecar)]);
        let mut sealed = vec![0; SIGNATURE];
        write(&envelope, false, &mut sealed);
        let mut mac = self.sidecars.0.clone();
        mac.update(&sealed[SIGNATURE..]);
        sealed[..SIGNATURE].copy_from_slice(&mac.finalize().into_bytes());
        Ok(encode_base64(&sealed))
    }

    fn decode(&self, text: &str) -> Result<Option<SidecarValue>, BoxError> {
        let sealed = decode_forgiving_base64(text).ok();
        let Some((signature, data)) = sealed.as_deref().and_then(|sealed| sealed.split_at_checked(SIGNATURE)) else {
            return Ok(None);
        };
        let mut mac = self.sidecars.0.clone();
        mac.update(data);
        if mac.verify_slice(signature).is_err() {
            return Ok(None);
        }
        let SidecarValue::Map(entries) = Reader(data).value()? else {
            return Err("Authenticated sidecar envelope is invalid".into());
        };
        let (mut domain, mut payload) = (None, None);
        for (name, value) in entries {
            match (name.as_str(), value) {
                ("domain", SidecarValue::Number(number)) => domain = Some(number.as_f64()),
                ("payload", value) => payload = Some(value),
                _ => {}
            }
        }
        let Some(domain) = domain.filter(|domain| domain.fract() == 0.0) else {
            return Err("Authenticated sidecar domain is invalid".into());
        };
        if domain != f64::from(self.domain as u8) {
            return Ok(None);
        }
        payload
            .map(Some)
            .ok_or_else(|| "Authenticated sidecar payload is missing".into())
    }
}
