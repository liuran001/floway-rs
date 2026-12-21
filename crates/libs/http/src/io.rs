//! Duplex byte streams: the `DuplexStream` of the TS code.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::{Buf, Bytes};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

pub trait Io: AsyncRead + AsyncWrite + Send + Unpin + 'static {}

impl<T: AsyncRead + AsyncWrite + Send + Unpin + 'static> Io for T {}

pub type BoxedIo = Box<dyn Io>;

/// A stream whose first write is preceded by `prefix`: the bytes a proxy
/// protocol defers so they share a packet with the first payload write
/// (`DialResult.prefix`). The prefix goes out with the first write and is
/// never sent on its own.
pub struct PrefixedIo<T> {
    inner: T,
    prefix: Option<Bytes>,
}

impl<T> PrefixedIo<T> {
    pub fn new(inner: T, prefix: Option<Bytes>) -> Self {
        Self {
            inner,
            prefix: prefix.filter(|p| !p.is_empty()),
        }
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for PrefixedIo<T> {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for PrefixedIo<T> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if let Some(prefix) = this.prefix.as_mut() {
            // Flush the prefix fully before accepting payload bytes, joining
            // it with the start of the payload in one write.
            while !prefix.is_empty() {
                let mut joined = Vec::with_capacity(prefix.len() + buf.len());
                joined.extend_from_slice(prefix);
                joined.extend_from_slice(buf);
                let n = std::task::ready!(Pin::new(&mut this.inner).poll_write(cx, &joined))?;
                if n == 0 {
                    return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
                }
                if n >= prefix.len() {
                    let payload = n - prefix.len();
                    this.prefix = None;
                    if payload > 0 {
                        return Poll::Ready(Ok(payload));
                    }
                    break;
                }
                prefix.advance(n);
            }
            this.prefix = None;
        }
        Pin::new(&mut this.inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}
