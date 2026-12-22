//! Port of `platforms/node/src/sharp-image-processor.ts`.

use std::fmt::Write;

use anyhow::Result;
use axum::body::Bytes;
use floway_gateway_repo::Repo;
use floway_images::{ImageDimensions, ImageProcessor, WEBP_QUALITY, compress_to_webp};
use floway_platform::sha256_hex;
use futures_util::future::BoxFuture;

/// Keeps what it made for a day, since a conversation has the same images in
/// each of its requests.
pub struct CachedImageProcessor(Repo);

impl CachedImageProcessor {
    pub fn new(repo: Repo) -> Self {
        Self(repo)
    }

    async fn compress(&self, input: Bytes, target: Option<ImageDimensions>) -> Result<Bytes> {
        let hashed = input.clone();
        let hash = tokio::task::spawn_blocking(move || sha256_hex(&hashed)).await?;
        let mut key = format!("imgwebp:{hash}:");
        match target {
            Some(target) => write!(key, "{}x{}", target.width, target.height)?,
            None => key.push_str("orig"),
        }
        write!(key, ":webp:q{WEBP_QUALITY}")?;

        let wanted = key.clone();
        if let Some(known) = self.0.call(move |repo| repo.image_cache().get(&wanted)).await? {
            return Ok(known.into());
        }
        let made = tokio::task::spawn_blocking(move || compress_to_webp(&input, target)).await??;
        let made = Bytes::from(made);
        let kept = made.clone();
        self.0.call(move |repo| repo.image_cache().put(&key, &kept)).await?;
        Ok(made)
    }
}

impl ImageProcessor for CachedImageProcessor {
    fn compress_to_webp(&self, input: Bytes, target: Option<ImageDimensions>) -> BoxFuture<'_, Result<Bytes>> {
        Box::pin(self.compress(input, target))
    }
}
