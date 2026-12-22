//! How a stored Responses item is laid out: a gzipped JSON skeleton in the row
//! or a file, with large texts and binary data in files of their own. Port of
//! `gateway/repo/src/openai-responses/payload.ts`.

use std::sync::Arc;

use anyhow::Context as _;
use floway_json::{
    ExternalBlobEncoding, ExternalBlobRef, Json, JsonObject, LazyText, LazyTextChunk, Text, Unspiller,
    decode_canonical_base64, decode_forgiving_base64, encode_base64, encode_base64url, escaped_byte_length,
    match_inline_data_url_prefix, parse,
};
use floway_platform::gzip::{gunzip_bytes, gzip_bytes};
use floway_platform::{FileStore, sha256_hex};
use floway_poly_hash::PolyHashDigest;

use super::hash::OpenAIResponsesHasher;
use crate::ctx::RepoEnv;

const BLOB_SPILL_THRESHOLD_BYTES: usize = 32 * 1024;
/// Caps the row's `payload_json`. Large strings spill on their own; this only
/// triggers when what remains is still larger.
const INLINE_PAYLOAD_LIMIT_BYTES: usize = 64 * 1024;
const MAX_INLINE_DATA_URL_HEADER_CHARS: usize = 256;
const ITEMS_FILE_ROOT: &str = "responses-items/v3/objects/";
const ITEM_BLOBS_FILE_ROOT: &str = "responses-items/v3/blobs/";
const LAZY_TEXT_SENTINEL_KEY: &str = "$flowayLazyText";
const ESCAPED_OBJECT_SENTINEL_KEY: &str = "$flowayEscaped";

/// Members kept inline because later stages read them synchronously: function
/// call arguments and opaque affinity carriers.
const NON_SPILLED_KEYS: [&str; 3] = ["arguments", "encrypted_content", "fingerprint"];

/// A file to write before the row that refers to it.
pub(super) struct PreparedFile {
    pub key: String,
    pub body: Vec<u8>,
}

pub(super) struct PreparedPayload {
    /// The row's `payload_json`.
    pub payload_json: String,
    /// The skeleton, when it is too large for the row.
    pub file: Option<PreparedFile>,
    /// In `blob_index` order.
    pub blobs: Vec<PreparedFile>,
}

struct Spiller<'a> {
    /// `<api key hash>/<item hash>`. Producers choose item ids, which may hold
    /// separators or be long, so only digests enter the path.
    scope: String,
    hasher: &'a OpenAIResponsesHasher,
    files: &'a FileStore,
    env: &'a dyn RepoEnv,
    blobs: Vec<PreparedFile>,
}

/// Lays `item` out for storage under `id`.
pub(super) fn prepare(
    id: &str,
    api_key_id: &str,
    item: &Json,
    hasher: &OpenAIResponsesHasher,
    files: &FileStore,
    env: &dyn RepoEnv,
) -> anyhow::Result<PreparedPayload> {
    let mut spiller = Spiller {
        scope: format!(
            "{}/{}",
            sha256_hex(api_key_id.as_bytes()),
            sha256_hex(format!("{api_key_id}\0{id}").as_bytes())
        ),
        hasher,
        files,
        env,
        blobs: Vec::new(),
    };
    let skeleton = Json::object([("item".to_owned(), spiller.encode(item, true)?)]).stringify()?;
    let gzipped = gzip_bytes(skeleton.as_bytes())?;
    let sha256 = sha256_hex(&gzipped);

    let inline = serde_json::json!({
        "version": 3,
        "storage": "inline",
        "encoding": "gzip",
        "sha256": sha256,
        "payload": encode_base64(&gzipped),
    })
    .to_string();
    if inline.len() <= INLINE_PAYLOAD_LIMIT_BYTES {
        return Ok(PreparedPayload {
            payload_json: inline,
            file: None,
            blobs: spiller.blobs,
        });
    }
    Ok(PreparedPayload {
        payload_json: serde_json::json!({
            "version": 3,
            "storage": "file",
            "encoding": "gzip",
            "sha256": sha256,
            "byteLength": gzipped.len(),
        })
        .to_string(),
        file: Some(PreparedFile {
            key: format!("{ITEMS_FILE_ROOT}{}/{sha256}-{}.gz", spiller.scope, random_suffix(env)),
            body: gzipped,
        }),
        blobs: spiller.blobs,
    })
}

fn random_suffix(env: &dyn RepoEnv) -> String {
    let mut bytes = [0u8; 16];
    env.fill_random(&mut bytes);
    encode_base64url(&bytes)
}

fn sentinel(key: &str, value: Json) -> Json {
    Json::object([(key.to_owned(), value)])
}

impl Spiller<'_> {
    fn encode(&mut self, value: &Json, allow_spill: bool) -> anyhow::Result<Json> {
        match value {
            Json::Text(text) if !allow_spill => Ok(Json::text(Unspiller::new(self.files).text(text)?)),
            Json::Text(Text::Inline(text)) => Ok(match self.try_spill(text) {
                Some(chunks) => sentinel(LAZY_TEXT_SENTINEL_KEY, serialize_chunks(chunks)),
                None => value.clone(),
            }),
            Json::Text(Text::Lazy(lazy)) => self.encode_lazy(lazy),
            Json::Array(items) => {
                let items = items.iter().map(|item| self.encode(item, allow_spill));
                Ok(Json::array(items.collect::<anyhow::Result<_>>()?))
            }
            Json::Object(entries) => {
                let mut out = JsonObject::with_capacity(entries.len());
                for (key, entry) in entries.iter() {
                    let allow_spill = allow_spill && !NON_SPILLED_KEYS.contains(&key.as_str());
                    out.insert(key.clone(), self.encode(entry, allow_spill)?);
                }
                // An object that reads like a sentinel is wrapped in one.
                let reserved = out.len() == 1
                    && (out.contains_key(LAZY_TEXT_SENTINEL_KEY) || out.contains_key(ESCAPED_OBJECT_SENTINEL_KEY));
                Ok(if reserved {
                    sentinel(ESCAPED_OBJECT_SENTINEL_KEY, out.into())
                } else {
                    out.into()
                })
            }
            Json::Null | Json::Bool(_) | Json::Number(_) => Ok(value.clone()),
        }
    }

    /// Copies every file `lazy` refers to under this item's own keys.
    fn encode_lazy(&mut self, lazy: &LazyText) -> anyhow::Result<Json> {
        let mut chunks = Vec::new();
        for chunk in lazy.chunks() {
            let blob = match chunk {
                LazyTextChunk::Inline(text) => {
                    match self.try_spill(text) {
                        Some(spilled) => chunks.extend(spilled),
                        None => chunks.push(chunk.clone()),
                    }
                    continue;
                }
                LazyTextChunk::Blob(blob) => blob,
            };
            let key = &blob.file_key;
            let body = self
                .files
                .get_blocking(key)?
                .with_context(|| format!("External lazy-text blob missing while re-staging: {key}"))?;
            anyhow::ensure!(
                body.len() as u64 == blob.raw_byte_length,
                "External lazy-text blob size mismatch while re-staging {key}: expected {}, got {}",
                blob.raw_byte_length,
                body.len()
            );
            anyhow::ensure!(
                sha256_hex(&body) == blob.sha256,
                "External lazy-text blob hash mismatch while re-staging: {key}"
            );
            anyhow::ensure!(
                blob.text_hash.is_some(),
                "External lazy-text blob missing textHash while re-staging: {key}"
            );
            let mut copy = ExternalBlobRef::clone(blob);
            copy.file_key = self.stage(&blob.sha256, blob.encoding, body);
            chunks.push(LazyTextChunk::Blob(Arc::new(copy)));
        }
        Ok(sentinel(LAZY_TEXT_SENTINEL_KEY, serialize_chunks(chunks)))
    }

    /// The new file's key.
    fn stage(&mut self, sha256: &str, encoding: ExternalBlobEncoding, body: Vec<u8>) -> String {
        let extension = match encoding {
            ExternalBlobEncoding::Base64Binary => "bin",
            ExternalBlobEncoding::Utf8 => "txt",
        };
        let key = format!(
            "{ITEM_BLOBS_FILE_ROOT}{}/{sha256}-{}.{extension}",
            self.scope,
            random_suffix(self.env)
        );
        self.blobs.push(PreparedFile { key: key.clone(), body });
        key
    }

    /// Moves `text` to a file that holds `body`.
    fn spill(&mut self, text: &str, encoding: ExternalBlobEncoding, body: Vec<u8>) -> LazyTextChunk {
        let sha256 = sha256_hex(&body);
        LazyTextChunk::Blob(Arc::new(ExternalBlobRef {
            raw_byte_length: body.len() as u64,
            text_byte_length: text.len() as u64,
            json_escaped_byte_length: escaped_byte_length(text) as u64,
            text_hash: Some(self.hasher.digest_text(text)),
            file_key: self.stage(&sha256, encoding, body),
            encoding,
            sha256,
        }))
    }

    /// `None` when `text` is small enough to stay.
    fn try_spill(&mut self, text: &str) -> Option<Vec<LazyTextChunk>> {
        if text.len() < BLOB_SPILL_THRESHOLD_BYTES {
            return None;
        }
        let inline = |text: &str| LazyTextChunk::Inline(text.into());
        if let Some(url) = match_inline_data_url_prefix(text)
            && url.rest.len() >= BLOB_SPILL_THRESHOLD_BYTES
            && let Some(decoded) = decode_canonical_base64(url.rest)
        {
            let blob = self.spill(url.rest, ExternalBlobEncoding::Base64Binary, decoded);
            return Some(vec![inline(&url.header), blob]);
        }
        if let Some(decoded) = decode_canonical_base64(text) {
            return Some(vec![self.spill(text, ExternalBlobEncoding::Base64Binary, decoded)]);
        }
        // The prefix stays inline so that telling a data URL or a URL scheme
        // needs no file.
        let (prefix, tail) = text.split_at(inline_url_prefix_length(text));
        let blob = self.spill(tail, ExternalBlobEncoding::Utf8, tail.as_bytes().to_vec());
        Some(vec![inline(prefix), blob])
    }
}

/// The bytes of a `data:` header, or of a scheme with its `//`.
fn inline_url_prefix_length(text: &str) -> usize {
    if text.get(..5).is_some_and(|scheme| scheme.eq_ignore_ascii_case("data:")) {
        return match text.find(',') {
            Some(comma) if floway_json::string::length(&text[..comma]) < MAX_INLINE_DATA_URL_HEADER_CHARS => comma + 1,
            _ => 5,
        };
    }
    let is_scheme_byte = |b: &u8| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-');
    let scheme = text.bytes().take_while(|b| is_scheme_byte(b)).count();
    if !(1..=64).contains(&scheme) || !text.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return 0;
    }
    match &text[scheme..] {
        rest if rest.starts_with("://") => scheme + 3,
        rest if rest.starts_with(':') => scheme + 1,
        _ => 0,
    }
}

/// Inline chunks as strings, blobs as `{k, e, rb, tb, jb, s, ph}`.
fn serialize_chunks(chunks: Vec<LazyTextChunk>) -> Json {
    let text = Text::from_chunks(chunks);
    let Text::Lazy(lazy) = &text else {
        unreachable!("spilled text holds a blob")
    };
    let integer = |n: u64| Json::from(n as f64);
    Json::array(
        lazy.chunks()
            .iter()
            .map(|chunk| match chunk {
                LazyTextChunk::Inline(text) => Json::text(text.clone()),
                LazyTextChunk::Blob(blob) => Json::object([
                    ("k".to_owned(), Json::from(blob.file_key.as_str())),
                    ("e".to_owned(), Json::from(encoding_name(blob.encoding))),
                    ("rb".to_owned(), integer(blob.raw_byte_length)),
                    ("tb".to_owned(), integer(blob.text_byte_length)),
                    ("jb".to_owned(), integer(blob.json_escaped_byte_length)),
                    ("s".to_owned(), Json::from(blob.sha256.as_str())),
                    (
                        "ph".to_owned(),
                        Json::from(blob.text_hash.as_deref().unwrap_or_default()),
                    ),
                ]),
            })
            .collect(),
    )
}

fn encoding_name(encoding: ExternalBlobEncoding) -> &'static str {
    match encoding {
        ExternalBlobEncoding::Utf8 => "utf8",
        ExternalBlobEncoding::Base64Binary => "base64-binary",
    }
}

/// Reads an item back, its large texts still in their files. `None` for a
/// layout this version does not know, which a write then replaces.
pub(super) fn read(
    id: &str,
    payload_json: &str,
    file_key: Option<&str>,
    files: &FileStore,
) -> anyhow::Result<Option<Json>> {
    let descriptor = parse(payload_json)
        .map_err(|error| anyhow::anyhow!("Malformed responses_items.payload_json JSON for id={id}: {error}"))?;
    anyhow::ensure!(
        descriptor.as_object().is_some(),
        "Invalid responses_items.payload_json for id={id}"
    );
    if descriptor.get("version").and_then(safe_integer) != Some(3) {
        return Ok(None);
    }
    let field = |name: &str| descriptor.get(name).and_then(Json::as_str);
    let sha256 = field("sha256").filter(|hex| is_sha256_hex(hex) && field("encoding") == Some("gzip"));
    let byte_length = descriptor.get("byteLength").and_then(safe_integer);
    let body = match (field("storage"), sha256, field("payload"), byte_length) {
        (Some("inline"), Some(sha256), Some(payload), _) => {
            anyhow::ensure!(
                file_key.is_none(),
                "Inline OpenAI Responses payload unexpectedly owns a file for id={id}"
            );
            let body = decode_forgiving_base64(payload)?;
            anyhow::ensure!(
                sha256_hex(&body) == sha256,
                "Stored OpenAI Responses inline payload hash mismatch for id={id}"
            );
            body
        }
        (Some("file"), Some(sha256), _, Some(byte_length)) => {
            let file_key =
                file_key.with_context(|| format!("Stored OpenAI Responses payload file key missing for id={id}"))?;
            let body = files
                .get_blocking(file_key)?
                .with_context(|| format!("Stored OpenAI Responses payload file missing for id={id}"))?;
            anyhow::ensure!(
                body.len() as u64 == byte_length,
                "Stored OpenAI Responses payload file size mismatch for id={id}"
            );
            anyhow::ensure!(
                sha256_hex(&body) == sha256,
                "Stored OpenAI Responses payload file hash mismatch for id={id}"
            );
            body
        }
        (storage, ..) => anyhow::bail!(
            "Invalid responses_items.payload_json for id={id} (storage={}, encoding={})",
            storage.unwrap_or("unknown"),
            field("encoding").unwrap_or("absent")
        ),
    };
    let skeleton = gunzip_bytes(&body)?;
    let skeleton = parse(&String::from_utf8_lossy(&skeleton))
        .map_err(|error| anyhow::anyhow!("Malformed stored OpenAI Responses payload JSON for id={id}: {error}"))?;
    let item = skeleton
        .get("item")
        .with_context(|| format!("Invalid stored OpenAI Responses payload for id={id}"))?;
    decode_skeleton(id, item).map(Some)
}

/// A non-negative integer an f64 holds exactly.
fn safe_integer(value: &Json) -> Option<u64> {
    const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
    let number = value.as_number()?.as_f64();
    (number.fract() == 0.0 && (0.0..=MAX_SAFE_INTEGER).contains(&number)).then_some(number as u64)
}

fn is_sha256_hex(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn decode_skeleton(id: &str, value: &Json) -> anyhow::Result<Json> {
    let entries = match value {
        Json::Array(items) => {
            let items = items.iter().map(|item| decode_skeleton(id, item));
            return Ok(Json::array(items.collect::<anyhow::Result<_>>()?));
        }
        Json::Object(entries) => entries,
        _ => return Ok(value.clone()),
    };
    let mut entries = &**entries;
    if entries.len() == 1 {
        if let Some(chunks) = entries.get(LAZY_TEXT_SENTINEL_KEY) {
            return decode_lazy_text(id, chunks).map(Json::from);
        }
        if let Some(escaped) = entries.get(ESCAPED_OBJECT_SENTINEL_KEY) {
            entries = escaped
                .as_object()
                .with_context(|| format!("Invalid escaped object sentinel in OpenAI Responses payload for id={id}"))?;
        }
    }
    let mut out = JsonObject::with_capacity(entries.len());
    for (key, entry) in entries {
        out.insert(key.clone(), decode_skeleton(id, entry)?);
    }
    Ok(out.into())
}

fn decode_lazy_text(id: &str, chunks: &Json) -> anyhow::Result<Text> {
    let chunks = chunks
        .as_array()
        .filter(|chunks| !chunks.is_empty())
        .with_context(|| format!("Invalid lazy-text sentinel in OpenAI Responses payload for id={id}"))?;
    let chunks = chunks.iter().map(|chunk| match chunk {
        Json::Text(Text::Inline(text)) => Ok(LazyTextChunk::Inline(text.clone())),
        chunk => Ok(LazyTextChunk::Blob(Arc::new(decode_blob_ref(id, chunk)?))),
    });
    let text = Text::from_chunks(chunks.collect::<anyhow::Result<Vec<_>>>()?);
    anyhow::ensure!(
        matches!(text, Text::Lazy(_)),
        "Lazy-text sentinel contains no external blobs for id={id}"
    );
    Ok(text)
}

fn decode_blob_ref(id: &str, value: &Json) -> anyhow::Result<ExternalBlobRef> {
    anyhow::ensure!(
        value.as_object().is_some(),
        "Invalid lazy-text blob entry in OpenAI Responses payload for id={id}"
    );
    let text = |name: &str| value.get(name).and_then(Json::as_str);
    let integer = |name: &str| value.get(name).and_then(safe_integer);
    let blob = (|| {
        Some(ExternalBlobRef {
            file_key: text("k").filter(|key| !key.is_empty())?.to_owned(),
            encoding: match text("e")? {
                "utf8" => ExternalBlobEncoding::Utf8,
                "base64-binary" => ExternalBlobEncoding::Base64Binary,
                _ => return None,
            },
            raw_byte_length: integer("rb")?,
            text_byte_length: integer("tb")?,
            json_escaped_byte_length: integer("jb")?,
            sha256: text("s").filter(|hex| is_sha256_hex(hex))?.to_owned(),
            text_hash: Some(text("ph")?.to_owned()),
        })
    })()
    .with_context(|| format!("Invalid lazy-text blob metadata in OpenAI Responses payload for id={id}"))?;
    let (raw, text, escaped) = (
        blob.raw_byte_length,
        blob.text_byte_length,
        blob.json_escaped_byte_length,
    );
    match blob.encoding {
        ExternalBlobEncoding::Base64Binary => anyhow::ensure!(
            text == raw.div_ceil(3) * 4 && escaped == text,
            "Inconsistent base64-binary blob lengths in OpenAI Responses payload for id={id}"
        ),
        ExternalBlobEncoding::Utf8 => anyhow::ensure!(
            raw == text && escaped >= text,
            "Inconsistent utf8 blob lengths in OpenAI Responses payload for id={id}"
        ),
    }
    PolyHashDigest::from_hex(blob.text_hash.as_deref().unwrap_or_default(), text)
        .with_context(|| format!("Invalid lazy-text blob hash in OpenAI Responses payload for id={id}"))?;
    Ok(blob)
}
