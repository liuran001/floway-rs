//! Port of `libs/platform/src/verified-blob.ts`: wraps a blob byte stream so
//! its exact length and SHA-256 are checked incrementally, failing before EOF
//! is reported so a corrupt or truncated blob never ends cleanly.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use futures_util::Stream;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone)]
pub struct VerifiedBlobDescriptor {
    pub file_key: String,
    pub byte_length: u64,
    /// Lowercase hex SHA-256.
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct VerifiedBlobError(pub String);

pin_project_lite::pin_project! {
    pub struct VerifiedBlobStream<S> {
        #[pin]
        inner: S,
        descriptor: VerifiedBlobDescriptor,
        hasher: Sha256,
        bytes_read: u64,
        done: bool,
    }
}

/// `verifyBlobStream`.
pub fn verify_blob_stream<S>(inner: S, descriptor: VerifiedBlobDescriptor) -> VerifiedBlobStream<S>
where
    S: Stream<Item = io::Result<Bytes>>,
{
    VerifiedBlobStream {
        inner,
        descriptor,
        hasher: Sha256::new(),
        bytes_read: 0,
        done: false,
    }
}

fn failure(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, VerifiedBlobError(message))
}

impl<S> Stream for VerifiedBlobStream<S>
where
    S: Stream<Item = io::Result<Bytes>>,
{
    type Item = io::Result<Bytes>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut this = self.project();
        if *this.done {
            return Poll::Ready(None);
        }
        loop {
            match this.inner.as_mut().poll_next(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Some(Err(error))) => {
                    *this.done = true;
                    return Poll::Ready(Some(Err(error)));
                }
                Poll::Ready(Some(Ok(chunk))) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    *this.bytes_read += chunk.len() as u64;
                    if *this.bytes_read > this.descriptor.byte_length {
                        *this.done = true;
                        return Poll::Ready(Some(Err(failure(format!(
                            "Blob size mismatch for {}: exceeded expected {} bytes",
                            this.descriptor.file_key, this.descriptor.byte_length
                        )))));
                    }
                    this.hasher.update(&chunk);
                    return Poll::Ready(Some(Ok(chunk)));
                }
                Poll::Ready(None) => {
                    *this.done = true;
                    if *this.bytes_read != this.descriptor.byte_length {
                        return Poll::Ready(Some(Err(failure(format!(
                            "Blob size mismatch for {}: expected {}, got {}",
                            this.descriptor.file_key, this.descriptor.byte_length, this.bytes_read
                        )))));
                    }
                    let actual = crate::sha256_hex_of(std::mem::take(this.hasher).finalize().as_slice());
                    if actual != this.descriptor.sha256 {
                        return Poll::Ready(Some(Err(failure(format!(
                            "Blob hash mismatch for {}",
                            this.descriptor.file_key
                        )))));
                    }
                    return Poll::Ready(None);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use futures_util::StreamExt;

    use super::*;

    fn descriptor(body: &[u8]) -> VerifiedBlobDescriptor {
        VerifiedBlobDescriptor {
            file_key: "k".into(),
            byte_length: body.len() as u64,
            sha256: crate::sha256_hex(body),
        }
    }

    async fn run(chunks: Vec<&'static [u8]>, descriptor: VerifiedBlobDescriptor) -> Result<Vec<u8>, String> {
        let stream = futures_util::stream::iter(chunks.into_iter().map(|c| Ok(Bytes::from_static(c))));
        let mut verified = std::pin::pin!(verify_blob_stream(stream, descriptor));
        let mut out = Vec::new();
        while let Some(chunk) = verified.next().await {
            out.extend_from_slice(&chunk.map_err(|e| e.to_string())?);
        }
        Ok(out)
    }

    #[tokio::test]
    async fn passes_intact_blobs_and_rejects_damage() {
        let body = b"hello world";
        assert_eq!(
            run(vec![b"hello", b"", b" world"], descriptor(body)).await.unwrap(),
            body
        );
        assert_eq!(
            run(vec![b"hello"], descriptor(body)).await.unwrap_err(),
            "Blob size mismatch for k: expected 11, got 5"
        );
        assert_eq!(
            run(vec![b"hello world!"], descriptor(body)).await.unwrap_err(),
            "Blob size mismatch for k: exceeded expected 11 bytes"
        );
        assert_eq!(
            run(vec![b"hello wurld"], descriptor(body)).await.unwrap_err(),
            "Blob hash mismatch for k"
        );
    }
}
