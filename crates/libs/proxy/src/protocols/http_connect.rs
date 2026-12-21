//! HTTP CONNECT: `protocols/http-connect.ts`.
//!
//! As in the TS dialer, the CONNECT request is written and the stream is
//! handed back at once; the proxy's reply is read and stripped on the first
//! read, so the next layer's first bytes (a ClientHello) go out without
//! waiting a round trip. A refused CONNECT surfaces as a `proxy-handshake`
//! dial error on that first read.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use bytes::{Buf, BytesMut};
use floway_http::{BoxedIo, DialStage, HttpError};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};

use crate::bytes::{find_double_crlf_from, format_host_for_uri};
use crate::dial::{
    DialOptions, DialResult, DialTarget, assert_valid_target_host, assert_valid_target_port, connect_or_dial_error,
    dial_error,
};

/// Bound on the CONNECT reply head; far above any real reply.
const HEADER_BUFFER_CAP: usize = 64 * 1024;

pub(crate) async fn dial(
    host: &str,
    port: u16,
    tls: bool,
    auth: Option<(&str, &str)>,
    target: &DialTarget,
    options: &DialOptions,
) -> Result<DialResult, HttpError> {
    assert_valid_target_port(target.port, "CONNECT")?;
    assert_valid_target_host(&target.host, "CONNECT", None)?;
    let mut socket = connect_or_dial_error(options, host, port, tls).await?;

    let authority = format!("{}:{}", format_host_for_uri(&target.host), target.port);
    let mut head = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Connection: keep-alive\r\n");
    if let Some((username, password)) = auth {
        // RFC 7617 leaves the credential charset open; Floway sends UTF-8.
        // https://www.rfc-editor.org/rfc/rfc7617.html#section-2.1
        let token = base64_encode(format!("{username}:{password}").as_bytes());
        head.push_str(&format!("Proxy-Authorization: Basic {token}\r\n"));
    }
    head.push_str("\r\n");
    socket.write_all(head.as_bytes()).await.map_err(HttpError::transport)?;

    Ok(DialResult {
        stream: Box::new(ConnectPeel {
            inner: socket,
            state: PeelState::Head(BytesMut::new()),
        }),
        prefix: None,
    })
}

fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

enum PeelState {
    Head(BytesMut),
    /// Bytes that arrived after the reply head, then passthrough.
    Body(BytesMut),
    Failed,
}

struct ConnectPeel {
    inner: BoxedIo,
    state: PeelState,
}

/// RFC 9112 §4 status line, as the TS `STATUS_LINE` pattern reads it.
fn parse_status_line(line: &str) -> Option<(&str, &str)> {
    let rest = line
        .strip_prefix("HTTP/1.0 ")
        .or_else(|| line.strip_prefix("HTTP/1.1 "))?;
    let (code, reason) = (rest.get(..3)?, rest.get(3..)?);
    if !code.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let reason = reason.strip_prefix(' ')?;
    if reason.starts_with(char::is_whitespace) {
        return None;
    }
    Some((code, reason))
}

fn check_reply(head: &[u8]) -> Result<(), HttpError> {
    let text = String::from_utf8_lossy(head);
    let status_line = text.split("\r\n").next().unwrap_or("");
    let Some((code, reason)) = parse_status_line(status_line) else {
        return Err(dial_error(
            DialStage::ProxyHandshake,
            format!("CONNECT bad status line: {}", json_quote(status_line)),
        ));
    };
    let status: u16 = code.parse().expect("three digits");
    if !(200..300).contains(&status) {
        return Err(dial_error(
            DialStage::ProxyHandshake,
            format!("CONNECT replied {code} {reason}").trim_end().to_owned(),
        ));
    }
    Ok(())
}

fn json_quote(value: &str) -> String {
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

impl AsyncRead for ConnectPeel {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            match &mut this.state {
                PeelState::Failed => return Poll::Ready(Err(io::Error::other("CONNECT handshake already failed"))),
                PeelState::Body(leftover) => {
                    if !leftover.is_empty() {
                        let n = leftover.len().min(buf.remaining());
                        buf.put_slice(&leftover[..n]);
                        leftover.advance(n);
                        return Poll::Ready(Ok(()));
                    }
                    return Pin::new(&mut this.inner).poll_read(cx, buf);
                }
                PeelState::Head(acc) => {
                    let scan_from = acc.len().saturating_sub(3);
                    let mut chunk = [0u8; 4096];
                    let mut read = ReadBuf::new(&mut chunk);
                    ready!(Pin::new(&mut this.inner).poll_read(cx, &mut read))?;
                    if read.filled().is_empty() {
                        let error = dial_error(
                            DialStage::ProxyHandshake,
                            format!("CONNECT: EOF before status ({} bytes read)", acc.len()),
                        );
                        this.state = PeelState::Failed;
                        return Poll::Ready(Err(HttpError::into_io(error)));
                    }
                    acc.extend_from_slice(read.filled());
                    match find_double_crlf_from(acc, scan_from) {
                        Some(end) => {
                            if let Err(error) = check_reply(&acc[..end]) {
                                this.state = PeelState::Failed;
                                return Poll::Ready(Err(HttpError::into_io(error)));
                            }
                            let mut rest = std::mem::take(acc);
                            rest.advance(end + 4);
                            this.state = PeelState::Body(rest);
                        }
                        None if acc.len() > HEADER_BUFFER_CAP => {
                            this.state = PeelState::Failed;
                            return Poll::Ready(Err(HttpError::into_io(dial_error(
                                DialStage::ProxyHandshake,
                                format!(
                                    "CONNECT response exceeded {HEADER_BUFFER_CAP} bytes without a header terminator"
                                ),
                            ))));
                        }
                        None => {}
                    }
                }
            }
        }
    }
}

impl AsyncWrite for ConnectPeel {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}
