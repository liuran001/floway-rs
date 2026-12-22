//! Port of `round-trip/{sidecar,resolve}.ts` and
//! `round-trip/reference/{content-reference-tag,restore}.ts`.

use std::collections::HashMap;
use std::sync::Arc;

use floway_json::string::{code_units, lone_surrogate};
use floway_json::{Json, JsonNumber, SpilledTextError, Text, Unspiller, parse};

use super::digest::{Digest, digest_of, hash};
use super::references::FieldKind;
use super::{Key, Path};
use crate::error::TranslateError;
use crate::protocols::SourceProtocol;
use crate::{Protocol, TranslateOptions};

/// What a sidecar holds, as the codec encodes it.
#[derive(Debug, Clone, PartialEq)]
pub enum SidecarValue {
    Null,
    Bool(bool),
    Number(JsonNumber),
    Text(Arc<str>),
    Bytes(Vec<u8>),
    Array(Vec<Self>),
    Map(Vec<(String, Self)>),
    /// A CBOR tag. The codec keeps its number and content as they are.
    Tagged(u64, Box<Self>),
}

/// `SidecarCodec`: seals sidecars into text for a client to keep.
pub trait SidecarCodec: Send + Sync {
    fn encode(&self, sidecar: SidecarValue) -> Result<String, Box<dyn std::error::Error + Send + Sync>>;

    /// `None` for a text that is not a sidecar.
    fn decode(&self, text: &str) -> Result<Option<SidecarValue>, Box<dyn std::error::Error + Send + Sync>>;
}

const VERSION: u8 = 4;
const TEXT_REFERENCE_TAG: u64 = 65_536;
const JSON_REFERENCE_TAG: u64 = 65_537;

impl SidecarValue {
    pub(super) fn from_json(value: &Json) -> Result<Self, SpilledTextError> {
        Ok(match value {
            Json::Null => Self::Null,
            Json::Bool(value) => Self::Bool(*value),
            Json::Number(value) => Self::Number(value.clone()),
            Json::Text(Text::Inline(text)) => Self::Text(text.clone()),
            Json::Text(Text::Lazy(_)) => return Err(SpilledTextError),
            Json::Array(items) => Self::Array(items.iter().map(Self::from_json).collect::<Result<_, _>>()?),
            Json::Object(entries) => {
                let entry = |(key, value): (&String, _)| Ok((key.clone(), Self::from_json(value)?));
                Self::Map(entries.iter().map(entry).collect::<Result<_, _>>()?)
            }
        })
    }

    pub(super) fn reference(kind: FieldKind, parts: impl Iterator<Item = (usize, Option<(usize, usize)>)>) -> Self {
        let number = |value: usize| Self::Number(JsonNumber::Float(value as f64));
        let parts = parts.map(|(hash, range)| match range {
            None => number(hash),
            Some((start, end)) => Self::Array(vec![number(hash), number(start), number(end)]),
        });
        let tag = match kind {
            FieldKind::Text => TEXT_REFERENCE_TAG,
            FieldKind::Json => JSON_REFERENCE_TAG,
        };
        Self::Tagged(tag, Box::new(Self::Array(parts.collect())))
    }

    /// Replaces the value at `path`, which must exist.
    pub(super) fn set(&mut self, path: &Path, value: Self) {
        let target = path.iter().try_fold(self, |node, key| match (node, key) {
            (Self::Map(entries), Key::Field(field)) => {
                entries.iter_mut().find(|(key, _)| key == field).map(|(_, value)| value)
            }
            (Self::Array(items), Key::Index(index)) => items.get_mut(*index),
            _ => None,
        });
        if let Some(target) = target {
            *target = value;
        }
    }

    fn as_index(&self) -> Option<usize> {
        match self {
            Self::Number(number) => {
                let value = number.as_f64();
                (value >= 0.0 && value.fract() == 0.0 && value <= 9_007_199_254_740_991.0).then_some(value as usize)
            }
            _ => None,
        }
    }

    fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            _ => None,
        }
    }
}

pub(super) fn envelope(
    source: Protocol,
    target: Protocol,
    turn: SidecarValue,
    hashes: Option<Vec<Digest>>,
    digest: Digest,
) -> SidecarValue {
    let bytes = |digest: Digest| SidecarValue::Bytes(digest.to_vec());
    let mut entries = vec![
        ("v".to_owned(), SidecarValue::Number(JsonNumber::Float(VERSION.into()))),
        ("source".to_owned(), SidecarValue::Text(source.name().into())),
        ("target".to_owned(), SidecarValue::Text(target.name().into())),
        ("targetTurn".to_owned(), turn),
    ];
    if let Some(hashes) = hashes {
        let hashes = hashes.into_iter().map(bytes).collect();
        entries.push(("referencedContentHashes".to_owned(), SidecarValue::Array(hashes)));
    }
    entries.push(("sourceTurnDigest".to_owned(), bytes(digest)));
    SidecarValue::Map(entries)
}

struct Sidecar {
    version: u8,
    target: Protocol,
    turn: SidecarValue,
    hashes: Option<Vec<Vec<u8>>>,
    digest: Vec<u8>,
}

fn invalid(message: &str) -> TranslateError {
    TranslateError::stream(message)
}

impl Sidecar {
    /// `None` for what is no sidecar, or one of another source's.
    fn decode(codec: &dyn SidecarCodec, source: Protocol, text: &str) -> Result<Option<Self>, TranslateError> {
        let Some(value) = codec.decode(text)? else {
            return Ok(None);
        };
        let SidecarValue::Map(entries) = value else {
            return Err(invalid("Authenticated assistant-turn sidecar envelope is invalid"));
        };
        let mut entries: HashMap<String, SidecarValue> = entries.into_iter().collect();
        let stated_source = entries
            .get("source")
            .and_then(SidecarValue::as_text)
            .ok_or_else(|| invalid("Authenticated assistant-turn sidecar envelope is invalid"))?;
        if stated_source != source.name() {
            return Ok(None);
        }
        let version = entries.get("v").and_then(SidecarValue::as_index);
        let version = version
            .and_then(|version| u8::try_from(version).ok())
            .filter(|version| (1..=VERSION).contains(version))
            .ok_or_else(|| invalid("Assistant-turn sidecar version is unsupported"))?;
        let target = entries
            .get("target")
            .and_then(SidecarValue::as_text)
            .and_then(Protocol::from_name)
            .ok_or_else(|| invalid("Assistant-turn sidecar target is invalid"))?;
        let turn = entries.remove("targetTurn").filter(|turn| is_turn_of(target, turn));
        let turn = turn.ok_or_else(|| invalid("Assistant-turn sidecar turn is invalid"))?;
        let bytes = |value| match value {
            SidecarValue::Bytes(bytes) => Ok(bytes),
            _ => Err(invalid("Assistant-turn sidecar referenced contents are invalid")),
        };
        let hashes = match entries.remove("referencedContentHashes") {
            None => None,
            Some(SidecarValue::Array(hashes)) => Some(hashes.into_iter().map(bytes).collect::<Result<_, _>>()?),
            Some(_) => return Err(invalid("Assistant-turn sidecar referenced contents are invalid")),
        };
        let Some(SidecarValue::Bytes(digest)) = entries.remove("sourceTurnDigest") else {
            return Err(invalid("Assistant-turn sidecar turn digest is invalid"));
        };
        Ok(Some(Self {
            version,
            target,
            turn,
            hashes,
            digest,
        }))
    }
}

fn is_turn_of(target: Protocol, turn: &SidecarValue) -> bool {
    let is_assistant = |entries: &[(String, SidecarValue)]| {
        entries
            .iter()
            .any(|(key, value)| key == "role" && value.as_text() == Some("assistant"))
    };
    match (target, turn) {
        (Protocol::OpenAiChatCompletions, SidecarValue::Map(entries)) => is_assistant(entries),
        (Protocol::AnthropicMessages, SidecarValue::Map(entries)) => {
            let is_list =
                |(key, value): &(String, SidecarValue)| key == "content" && matches!(value, SidecarValue::Array(_));
            is_assistant(entries) && entries.iter().any(is_list)
        }
        (Protocol::OpenAiResponses | Protocol::GeminiGenerateContent, SidecarValue::Array(_)) => true,
        _ => false,
    }
}

/// Where a target's turn may hold spilled text.
pub(crate) enum LazySchema {
    Text,
    Node {
        text: bool,
        items: Option<&'static Self>,
        fields: &'static [(&'static str, Self)],
    },
}

impl LazySchema {
    fn allows_text(&self) -> bool {
        matches!(self, Self::Text | Self::Node { text: true, .. })
    }

    fn items(&self) -> Option<&'static Self> {
        match self {
            Self::Node { items, .. } => *items,
            Self::Text => None,
        }
    }

    fn field(&self, name: &str) -> Option<&'static Self> {
        match self {
            Self::Node { fields, .. } => fields
                .iter()
                .find(|(field, _)| *field == name)
                .map(|(_, schema)| schema),
            Self::Text => None,
        }
    }
}

/// The texts of the client's turn, by hash.
struct Restorer<'a> {
    hashes: Option<&'a [Vec<u8>]>,
    texts: HashMap<Digest, (Arc<str>, Text)>,
}

impl Restorer<'_> {
    /// `None` when the client's turn holds a text no longer.
    fn value(&self, value: SidecarValue, schema: Option<&'static LazySchema>) -> Result<Option<Json>, TranslateError> {
        Ok(Some(match value {
            SidecarValue::Null => Json::Null,
            SidecarValue::Bool(value) => value.into(),
            SidecarValue::Number(value) => value.into(),
            SidecarValue::Text(text) => text.into(),
            SidecarValue::Array(items) => {
                let items_schema = schema.and_then(LazySchema::items);
                let mut restored = Vec::with_capacity(items.len());
                for item in items {
                    let Some(item) = self.value(item, items_schema)? else {
                        return Ok(None);
                    };
                    restored.push(item);
                }
                restored.into()
            }
            SidecarValue::Map(entries) => {
                let mut restored = floway_json::JsonObject::with_capacity(entries.len());
                for (key, value) in entries {
                    let field_schema = schema.and_then(|schema| schema.field(&key));
                    let Some(value) = self.value(value, field_schema)? else {
                        return Ok(None);
                    };
                    restored.insert(key, value);
                }
                restored.into()
            }
            SidecarValue::Tagged(TEXT_REFERENCE_TAG, parts) => {
                return Ok(self
                    .text(&parts, schema.is_some_and(LazySchema::allows_text))?
                    .map(Json::Text));
            }
            SidecarValue::Tagged(JSON_REFERENCE_TAG, parts) => {
                let Some(Text::Inline(text)) = self.text(&parts, false)? else {
                    return Ok(None);
                };
                let value = parse(&text)?;
                if value.as_object().is_none() {
                    return Err(invalid("Tool arguments require a JSON object"));
                }
                value
            }
            SidecarValue::Bytes(_) | SidecarValue::Tagged(..) => {
                return Err(invalid("Assistant-turn sidecar turn is invalid"));
            }
        }))
    }

    fn text(&self, parts: &SidecarValue, keep_spilled: bool) -> Result<Option<Text>, TranslateError> {
        let malformed = || invalid("Thin reference sidecar tag requires reference parts");
        let SidecarValue::Array(parts) = parts else {
            return Err(malformed());
        };
        let hashes = self
            .hashes
            .ok_or_else(|| invalid("Thin reference requires referenced contents"))?;
        let mut texts = Vec::with_capacity(parts.len());
        for part in parts {
            let (index, range) = match part {
                SidecarValue::Array(range) => match range.iter().map(SidecarValue::as_index).collect::<Vec<_>>()[..] {
                    [Some(index), Some(start), Some(end)] if start <= end => (index, Some((start, end))),
                    _ => return Err(malformed()),
                },
                part => (part.as_index().ok_or_else(malformed)?, None),
            };
            let hash = hashes
                .get(index)
                .ok_or_else(|| invalid(&format!("Referenced content hash index is out of bounds: {index}")))?;
            let hash = Digest::try_from(&hash[..]).ok();
            let Some((text, original)) = hash.and_then(|hash| self.texts.get(&hash)) else {
                return Ok(None);
            };
            texts.push(match range {
                Some((start, end)) => slice(text, start, end).into(),
                None if keep_spilled => original.clone(),
                None => Text::Inline(text.clone()),
            });
        }
        Ok(Some(Text::concat(&texts)))
    }
}

/// `text.slice(start, end)`.
fn slice(text: &str, start: usize, end: usize) -> String {
    let units = code_units(text).skip(start).take(end - start);
    char::decode_utf16(units)
        .map(|unit| unit.unwrap_or_else(|error| lone_surrogate(error.unpaired_surrogate())))
        .collect()
}

/// A text in a client's turn that may be a sidecar, and how the turn was before
/// it.
pub(crate) struct SidecarOccurrence<'t> {
    pub text: &'t str,
    pub without: Box<dyn Fn() -> Json + 't>,
}

/// `roundTripAssistantTurn`: the target's own turn, if the client's turn comes
/// from the target and has come back unchanged.
pub(crate) fn restore_turn(
    source: &dyn SourceProtocol,
    target: Protocol,
    schema: &'static LazySchema,
    turn: &Json,
    options: &TranslateOptions<'_>,
) -> Result<Option<Json>, TranslateError> {
    let mut selected = None;
    for occurrence in source.sidecars(turn) {
        let Some(sidecar) = Sidecar::decode(&*options.sidecar_codec, source.protocol(), occurrence.text)? else {
            continue;
        };
        if selected.is_some() {
            return Err(invalid("Assistant turn has multiple recognized round-trip sidecars"));
        }
        selected = Some((occurrence, sidecar));
    }
    let Some((occurrence, sidecar)) = selected.filter(|(_, sidecar)| sidecar.target == target) else {
        return Ok(None);
    };
    let spilled = (occurrence.without)();
    let mut unspiller = Unspiller::new(options.files);
    let turn = unspiller.all(&spilled)?;
    let digest = digest_of(&source.digest_material(&turn, sidecar.version)?)?;
    if sidecar.digest != digest {
        return Ok(None);
    }
    let mut texts = HashMap::new();
    if sidecar.hashes.is_some() {
        for candidate in source.replay_contents(&spilled) {
            let (text, original) = match candidate {
                Json::Text(original) => (unspiller.text(&original)?, original),
                value => {
                    let text: Arc<str> = unspiller.all(&value)?.stringify()?.into();
                    (text.clone(), Text::Inline(text))
                }
            };
            texts.insert(hash(&text), (text, original));
        }
    }
    let restorer = Restorer {
        hashes: sidecar.hashes.as_deref(),
        texts,
    };
    restorer
        .value(sidecar.turn, Some(schema))?
        .map(Some)
        .ok_or_else(|| invalid("Authenticated assistant-turn sidecar restoration failed: missing-reference"))
}
