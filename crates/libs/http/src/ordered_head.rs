//! Request heads in the caller's order and case. hyper writes every header
//! name in lowercase and the repeats of a name together: its case map is
//! private and its order map needs the `ffi` feature, so a request cannot ask
//! for more. The stream under it puts the lines hyper wrote back in the order
//! and case the caller gave, as CLIProxyAPI does under Go's `net/http`, which
//! has the same limits:
//! <https://github.com/router-for-me/CLIProxyAPI/blob/d7cf8b619c3f817540e4b9ec5761bf1eec1cf7b2/internal/httpwire/ordered_conn.go>
//!
//! Only the order of the lines and the case of their names change: no line
//! is added, dropped or altered, so the framing hyper chose from its head
//! holds for the bytes that go out.

use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, ready};

use bytes::{Buf, Bytes};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// The most head bytes held while looking for the blank line.
const MAX_HEAD: usize = 1 << 20;

/// A header line as it goes out, its name in the caller's case.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WireLine {
    pub(crate) name: String,
    pub(crate) value: Bytes,
}

/// The lines of the next request on one connection, told before hyper
/// writes it.
#[derive(Clone, Default)]
pub(crate) struct HeadSlot(Arc<Mutex<Option<Vec<WireLine>>>>);

impl HeadSlot {
    pub(crate) fn set(&self, lines: Vec<WireLine>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(lines);
    }

    fn take(&self) -> Option<Vec<WireLine>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

enum Writing {
    /// The bytes of a head so far.
    Head(Vec<u8>),
    /// What is left of a body of known length.
    Body(u64),
    /// A framing this layer does not follow: the rest goes out as written.
    Raw,
}

/// The stream under hyper's HTTP/1.1 connection.
pub(crate) struct OrderedHeadIo<T> {
    inner: T,
    slot: HeadSlot,
    writing: Writing,
    /// A rewritten head `inner` has not taken yet.
    pending: Bytes,
}

impl<T> OrderedHeadIo<T> {
    pub(crate) fn new(inner: T, slot: HeadSlot) -> Self {
        Self {
            inner,
            slot,
            writing: Writing::Head(Vec::new()),
            pending: Bytes::new(),
        }
    }
}

impl<T: AsyncWrite + Unpin> OrderedHeadIo<T> {
    fn poll_pending(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while !self.pending.is_empty() {
            let written = ready!(Pin::new(&mut self.inner).poll_write(cx, &self.pending))?;
            if written == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.pending.advance(written);
        }
        Poll::Ready(Ok(()))
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for OrderedHeadIo<T> {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for OrderedHeadIo<T> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        ready!(this.poll_pending(cx))?;
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        match &mut this.writing {
            Writing::Raw => Pin::new(&mut this.inner).poll_write(cx, buf),
            Writing::Body(left) => {
                let take = usize::try_from(*left).map_or(buf.len(), |left| left.min(buf.len()));
                let written = ready!(Pin::new(&mut this.inner).poll_write(cx, &buf[..take]))?;
                *left -= written as u64;
                if *left == 0 {
                    this.writing = Writing::Head(Vec::new());
                }
                Poll::Ready(Ok(written))
            }
            Writing::Head(head) => {
                let before = head.len();
                head.extend_from_slice(buf);
                let from = before.saturating_sub(3);
                let Some(at) = head[from..].windows(4).position(|end| end == b"\r\n\r\n") else {
                    if head.len() > MAX_HEAD {
                        let error = io::Error::new(io::ErrorKind::InvalidData, "request head exceeds 1 MiB");
                        return Poll::Ready(Err(error));
                    }
                    return Poll::Ready(Ok(buf.len()));
                };
                let end = from + at + 4;
                let (rewritten, next) = reorder(&head[..end], this.slot.take().as_deref());
                this.pending = rewritten;
                this.writing = next;
                Poll::Ready(Ok(end - before))
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        ready!(this.poll_pending(cx))?;
        Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        ready!(this.poll_pending(cx))?;
        Pin::new(&mut this.inner).poll_shutdown(cx)
    }
}

/// One header line of a written head: its name, its value and the line.
type Field<'a> = (&'a [u8], &'a [u8], &'a [u8]);

/// `head` with its lines in the order and case of `plan`; lines the plan
/// does not name follow, as written. Also how the body after it is framed.
fn reorder(head: &[u8], plan: Option<&[WireLine]>) -> (Bytes, Writing) {
    let as_written = || (Bytes::copy_from_slice(head), Writing::Raw);
    // hyper ends every line with CRLF, and no value holds a LF.
    let mut lines = head[..head.len() - 4]
        .split(|&byte| byte == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line));
    let Some(request_line) = lines.next() else {
        return as_written();
    };
    let mut fields: Vec<Field<'_>> = Vec::new();
    for line in lines {
        let Some(colon) = line.iter().position(|&byte| byte == b':') else {
            return as_written();
        };
        let value = &line[colon + 1..];
        fields.push((&line[..colon], value.strip_prefix(b" ").unwrap_or(value), line));
    }

    let mut out = Vec::with_capacity(head.len());
    out.extend_from_slice(request_line);
    out.extend_from_slice(b"\r\n");
    let mut used = vec![false; fields.len()];
    for line in plan.unwrap_or_default() {
        let found = fields.iter().enumerate().position(|(index, (name, value, _))| {
            !used[index] && name.eq_ignore_ascii_case(line.name.as_bytes()) && line.value[..] == **value
        });
        if let Some(index) = found {
            used[index] = true;
            out.extend_from_slice(line.name.as_bytes());
            out.extend_from_slice(b": ");
            out.extend_from_slice(&line.value);
            out.extend_from_slice(b"\r\n");
        }
    }
    for (index, (_, _, line)) in fields.iter().enumerate() {
        if !used[index] {
            out.extend_from_slice(line);
            out.extend_from_slice(b"\r\n");
        }
    }
    out.extend_from_slice(b"\r\n");
    (Bytes::from(out), framing(&fields))
}

/// How the body behind a head is framed, as far as this layer follows it.
fn framing(fields: &[Field<'_>]) -> Writing {
    let named = |wanted: &'static [u8]| {
        fields
            .iter()
            .filter(move |(name, ..)| name.eq_ignore_ascii_case(wanted))
    };
    if named(b"transfer-encoding").next().is_some() {
        return Writing::Raw;
    }
    let mut length = None;
    for (_, value, _) in named(b"content-length") {
        let parsed = std::str::from_utf8(value)
            .ok()
            .and_then(|text| text.trim().parse::<u64>().ok());
        match (parsed, length) {
            (Some(parsed), None) => length = Some(parsed),
            (Some(parsed), Some(known)) if parsed == known => {}
            _ => return Writing::Raw,
        }
    }
    match length.unwrap_or(0) {
        0 => Writing::Head(Vec::new()),
        left => Writing::Body(left),
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncWriteExt;

    use super::*;

    fn line(name: &str, value: &str) -> WireLine {
        WireLine {
            name: name.to_owned(),
            value: Bytes::copy_from_slice(value.as_bytes()),
        }
    }

    /// A head as hyper writes it: lowercase names, repeats together.
    const HYPER_HEAD: &str = "POST /v1/messages?beta=true HTTP/1.1\r\n\
        accept: application/json\r\n\
        x-dup: 1\r\n\
        x-dup: 2\r\n\
        authorization: Bearer k\r\n\
        x-unplanned: u\r\n\
        content-length: 4\r\n\r\n";

    fn plan() -> Vec<WireLine> {
        vec![
            line("Accept", "application/json"),
            line("Authorization", "Bearer k"),
            line("X-Dup", "1"),
            line("anthropic-beta", "absent from the head"),
            line("x-DUP", "2"),
            line("Content-Length", "4"),
        ]
    }

    const PLANNED_HEAD: &str = "POST /v1/messages?beta=true HTTP/1.1\r\n\
        Accept: application/json\r\n\
        Authorization: Bearer k\r\n\
        X-Dup: 1\r\n\
        x-DUP: 2\r\n\
        Content-Length: 4\r\n\
        x-unplanned: u\r\n\r\n";

    #[test]
    fn lines_take_the_planned_order_and_case_and_nothing_else_changes() {
        let (out, next) = reorder(HYPER_HEAD.as_bytes(), Some(&plan()));
        assert_eq!(std::str::from_utf8(&out).unwrap(), PLANNED_HEAD);
        assert!(matches!(next, Writing::Body(4)));
        let (out, _) = reorder(HYPER_HEAD.as_bytes(), None);
        assert_eq!(&out[..], HYPER_HEAD.as_bytes());
    }

    #[test]
    fn framings_it_does_not_follow_go_out_raw() {
        let chunked = "POST / HTTP/1.1\r\ntransfer-encoding: chunked\r\n\r\n";
        assert!(matches!(reorder(chunked.as_bytes(), None).1, Writing::Raw));
        let conflicting = "POST / HTTP/1.1\r\ncontent-length: 1\r\ncontent-length: 2\r\n\r\n";
        assert!(matches!(reorder(conflicting.as_bytes(), None).1, Writing::Raw));
        let bodiless = "GET / HTTP/1.1\r\nhost: a\r\n\r\n";
        assert!(matches!(reorder(bodiless.as_bytes(), None).1, Writing::Head(_)));
    }

    /// Takes at most `limit` bytes a write, as a busy socket does.
    struct Trickle {
        out: Vec<u8>,
        limit: usize,
    }

    impl AsyncWrite for Trickle {
        fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
            let this = self.get_mut();
            let taken = buf.len().min(this.limit);
            this.out.extend_from_slice(&buf[..taken]);
            Poll::Ready(Ok(taken))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn heads_are_rewritten_across_writes_and_bodies_pass_through() {
        for (piece, limit) in [(usize::MAX, usize::MAX), (1, 1), (7, 3)] {
            let slot = HeadSlot::default();
            let mut io = OrderedHeadIo::new(Trickle { out: Vec::new(), limit }, slot.clone());
            // Two requests on one connection: the second one is not planned.
            let wire = format!("{HYPER_HEAD}body{HYPER_HEAD}next");
            slot.set(plan());
            for chunk in wire.as_bytes().chunks(piece.min(wire.len())) {
                io.write_all(chunk).await.unwrap();
            }
            io.flush().await.unwrap();
            assert!(slot.take().is_none(), "a plan serves one head");
            let expected = format!("{PLANNED_HEAD}body{HYPER_HEAD}next");
            assert_eq!(String::from_utf8(io.inner.out).unwrap(), expected, "pieces of {piece}");
        }
    }
}
