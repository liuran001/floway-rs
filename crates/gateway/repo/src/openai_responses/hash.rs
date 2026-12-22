//! Keyed hashes of stored Responses content. Port of
//! `gateway/repo/src/openai-responses/hash.ts`.

use floway_json::{ExternalBlobRef, Json};
use floway_poly_hash::{PolyHashDigest, PolyHashError, PolyHashKey, PolyHasher};
use floway_protocols::openai_responses::hash_framing::{HashByteSink, write_value};

use crate::server_secret::{ServerSecretDomain, derive_server_secret_subkey};

/// Shared by stored item and payload hashes, spilled text digests and upstream
/// prefix chains, so a spilled blob joins any of them without being read.
const RESPONSES_POLY_HASH_DOMAIN: &str = "floway:responses-content:v3";
/// Its leading `f` is disjoint from the value tags, which separates the hash
/// of one value from an upstream prefix chain.
const CANONICAL_HASH_DOMAIN_PREFIX: &[u8] = b"floway:responses-canonical:v3\n";
const HASH_OUTPUT_PREFIX: &str = "v3:";

/// `OpenAIResponsesContentHasher`, with the digests spilling needs.
pub struct OpenAIResponsesHasher {
    key: PolyHashKey,
}

#[derive(Debug, thiserror::Error)]
pub enum ContentHashError {
    #[error("ExternalBlobRef {0} has no precomputed textHash")]
    MissingTextHash(String),
    #[error(transparent)]
    PolyHash(#[from] PolyHashError),
}

/// `IncrementalHashStream`.
pub struct ContentHashStream<'k>(PolyHasher<'k>);

impl ContentHashStream<'_> {
    /// Appends what `checkpoint` was taken over.
    pub fn write_checkpoint(&mut self, checkpoint: &PolyHashDigest) -> Result<(), ContentHashError> {
        self.0.update_digest(checkpoint)?;
        Ok(())
    }

    /// The state so far, to resume from or splice into another stream.
    pub fn checkpoint(&mut self) -> PolyHashDigest {
        self.0.digest()
    }
}

impl HashByteSink for ContentHashStream<'_> {
    type Error = ContentHashError;

    fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), ContentHashError> {
        self.0.update_bytes(bytes)?;
        Ok(())
    }

    fn write_blob(&mut self, blob: &ExternalBlobRef) -> Result<(), ContentHashError> {
        let hash = blob
            .text_hash
            .as_deref()
            .ok_or_else(|| ContentHashError::MissingTextHash(blob.file_key.clone()))?;
        self.write_checkpoint(&PolyHashDigest::from_hex(hash, blob.text_byte_length)?)
    }
}

impl OpenAIResponsesHasher {
    pub fn new(server_secret: &str) -> anyhow::Result<Self> {
        let subkey = derive_server_secret_subkey(server_secret, ServerSecretDomain::ResponsesContent)?;
        Ok(Self {
            key: PolyHashKey::derive(subkey, RESPONSES_POLY_HASH_DOMAIN)?,
        })
    }

    pub fn stream(&self) -> ContentHashStream<'_> {
        ContentHashStream(self.key.hasher())
    }

    /// A stream that continues where `checkpoint` was taken.
    pub fn resume(&self, checkpoint: PolyHashDigest) -> Result<ContentHashStream<'_>, ContentHashError> {
        Ok(ContentHashStream(self.key.hasher_from(checkpoint)?))
    }

    /// The hash of everything `checkpoint` was taken over.
    pub fn finalize(&self, checkpoint: &PolyHashDigest) -> Result<String, ContentHashError> {
        Ok(format!("{HASH_OUTPUT_PREFIX}{}", self.key.finalize_hex(checkpoint)?))
    }

    pub fn hash_value(&self, value: &Json) -> Result<String, ContentHashError> {
        let mut stream = self.stream();
        stream.write_bytes(CANONICAL_HASH_DOMAIN_PREFIX)?;
        write_value(value, &mut stream)?;
        self.finalize(&stream.checkpoint())
    }

    /// The hash of an item's stored payload, `{ item }`.
    pub(super) fn hash_payload(&self, item: &Json) -> Result<String, ContentHashError> {
        self.hash_value(&Json::object([("item".to_owned(), item.clone())]))
    }

    /// `ExternalBlobRef::text_hash` of `text`.
    pub(super) fn digest_text(&self, text: &str) -> String {
        self.key.hash_str(text).to_hex()
    }
}
