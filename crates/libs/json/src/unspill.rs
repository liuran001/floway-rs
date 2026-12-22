//! Reads spilled text back. Port of the unspilling half of
//! `libs/json/shared/src/lazy-text.ts`.
//!
//! These functions read files, hash and decode on the calling thread, so
//! async callers run them on the blocking pool.

use std::collections::HashMap;
use std::sync::Arc;

use floway_platform::{FileStore, FileStoreError, sha256_hex};

use crate::base_encoding::encode_base64;
use crate::lazy_text::{ExternalBlobEncoding, ExternalBlobRef, LazyTextChunk, Text};
use crate::value::{Json, JsonObject};

#[derive(Debug, thiserror::Error)]
pub enum UnspillError {
    #[error("External lazy-text blob missing: {0}")]
    Missing(String),
    #[error("External lazy-text blob size mismatch for {key}: expected {expected}, got {actual}")]
    Size { key: String, expected: u64, actual: u64 },
    #[error("External lazy-text blob hash mismatch for {0}")]
    Hash(String),
    #[error("External lazy-text base64 length mismatch for {key}: expected {expected}, got {actual}")]
    Base64Length { key: String, expected: u64, actual: u64 },
    #[error("The encoded data was not valid for encoding utf-8")]
    Utf8,
    #[error(transparent)]
    Store(#[from] FileStoreError),
}

/// Reads spilled text from `files`, each blob once.
pub struct Unspiller<'f> {
    files: &'f FileStore,
    read: HashMap<Arc<ExternalBlobRef>, Arc<str>>,
}

impl<'f> Unspiller<'f> {
    pub fn new(files: &'f FileStore) -> Self {
        Self {
            files,
            read: HashMap::new(),
        }
    }

    /// `unspillLazyText`.
    pub fn text(&mut self, text: &Text) -> Result<Arc<str>, UnspillError> {
        let lazy = match text {
            Text::Inline(text) => return Ok(text.clone()),
            Text::Lazy(lazy) => lazy,
        };
        if let [LazyTextChunk::Blob(blob)] = lazy.chunks() {
            return self.blob(blob);
        }
        let mut out = String::new();
        for chunk in lazy.chunks() {
            match chunk {
                LazyTextChunk::Inline(text) => out.push_str(text),
                LazyTextChunk::Blob(blob) => out.push_str(&self.blob(blob)?),
            }
        }
        Ok(out.into())
    }

    /// `unspillAllLazyText`: `value` with every text inline.
    pub fn all(&mut self, value: &Json) -> Result<Json, UnspillError> {
        Ok(self
            .replace(value, &|_, _| true, true)?
            .unwrap_or_else(|| value.clone()))
    }

    /// `unspillLazyFields`: `value` with the text inline inside every member
    /// `matches` accepts, given the object and the key.
    pub fn fields(&mut self, value: &Json, matches: &dyn Fn(&JsonObject, &str) -> bool) -> Result<Json, UnspillError> {
        Ok(self.replace(value, matches, false)?.unwrap_or_else(|| value.clone()))
    }

    /// The replacement for `value`; `None` when nothing in it changes.
    /// `matched` says `value` lies inside an accepted member.
    fn replace(
        &mut self,
        value: &Json,
        matches: &dyn Fn(&JsonObject, &str) -> bool,
        matched: bool,
    ) -> Result<Option<Json>, UnspillError> {
        match value {
            Json::Text(text @ Text::Lazy(_)) if matched => Ok(Some(Json::text(self.text(text)?))),
            Json::Array(items) => {
                let mut changed = None;
                for (at, item) in items.iter().enumerate() {
                    if let Some(item) = self.replace(item, matches, matched)? {
                        changed.get_or_insert_with(|| items.to_vec())[at] = item;
                    }
                }
                Ok(changed.map(Json::array))
            }
            Json::Object(entries) => {
                let mut changed = None;
                for (key, entry) in entries.iter() {
                    if let Some(entry) = self.replace(entry, matches, matched || matches(entries, key))? {
                        changed.get_or_insert_with(|| JsonObject::clone(entries))[key] = entry;
                    }
                }
                Ok(changed.map(Json::from))
            }
            _ => Ok(None),
        }
    }

    fn blob(&mut self, blob: &Arc<ExternalBlobRef>) -> Result<Arc<str>, UnspillError> {
        if let Some(text) = self.read.get(blob) {
            return Ok(text.clone());
        }
        let text: Arc<str> = read_verified(blob, self.files)?.into();
        self.read.insert(blob.clone(), text.clone());
        Ok(text)
    }
}

fn read_verified(blob: &ExternalBlobRef, files: &FileStore) -> Result<String, UnspillError> {
    let key = || blob.file_key.clone();
    let bytes = files
        .get_blocking(&blob.file_key)?
        .ok_or_else(|| UnspillError::Missing(key()))?;
    if bytes.len() as u64 != blob.raw_byte_length {
        return Err(UnspillError::Size {
            key: key(),
            expected: blob.raw_byte_length,
            actual: bytes.len() as u64,
        });
    }
    if sha256_hex(&bytes) != blob.sha256 {
        return Err(UnspillError::Hash(key()));
    }
    match blob.encoding {
        ExternalBlobEncoding::Utf8 => String::from_utf8(bytes).map_err(|_| UnspillError::Utf8),
        ExternalBlobEncoding::Base64Binary => {
            let encoded = encode_base64(&bytes);
            if encoded.len() as u64 != blob.text_byte_length {
                return Err(UnspillError::Base64Length {
                    key: key(),
                    expected: blob.text_byte_length,
                    actual: encoded.len() as u64,
                });
            }
            Ok(encoded)
        }
    }
}
