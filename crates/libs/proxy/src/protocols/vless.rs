//! VLESS framing and VLESS over TLS: `protocols/vless-core.ts`,
//! `protocols/vless.ts`.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use bytes::{Buf, BytesMut};
use std::sync::Arc;

use floway_http::{BoxedIo, DialStage, HttpError, RandomSource, WsUpgradeOptions, ws_upgrade_and_frame};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};

use crate::bytes::{VLESS_ATYP, encode_atyp_address};
use crate::dial::{
    DialOptions, DialResult, DialTarget, assert_valid_target_host, assert_valid_target_port, connect_or_dial_error,
    dial_error,
};

fn parse_uuid(uuid: &str) -> Result<[u8; 16], HttpError> {
    let hex: String = uuid.chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(dial_error(DialStage::ProxyHandshake, "VLESS: malformed UUID"));
    }
    let mut out = [0u8; 16];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).expect("hex checked");
    }
    Ok(out)
}

/// ver=0 | UUID | addonsLen=0 | cmd=1 (TCP) | port | ATYP | addr.
/// VLESS numbers ATYP 1 v4, 2 domain, 3 v6, unlike SOCKS.
/// <https://xtls.github.io/development/protocols/vless.html>
pub(crate) fn request_header(uuid: &str, target: &DialTarget) -> Result<Vec<u8>, HttpError> {
    let uuid = parse_uuid(uuid)?;
    let mut out = Vec::with_capacity(1 + 16 + 2 + 2 + 18);
    out.push(0x00);
    out.extend_from_slice(&uuid);
    out.extend_from_slice(&[0x00, 0x01]);
    out.extend_from_slice(&target.port.to_be_bytes());
    out.extend(encode_atyp_address(&target.host, VLESS_ATYP));
    Ok(out)
}

/// `vlessFrameOverStream`: write the request header, strip the reply's
/// `ver | addonsLen | addons` prefix lazily on read.
pub(crate) async fn frame_over_stream(
    mut transport: BoxedIo,
    uuid: &str,
    target: &DialTarget,
) -> Result<DialResult, HttpError> {
    let header = request_header(uuid, target)?;
    transport.write_all(&header).await.map_err(HttpError::from_io)?;
    transport.flush().await.map_err(HttpError::from_io)?;
    Ok(DialResult {
        stream: Box::new(ReplyStrip {
            inner: transport,
            state: StripState::Prefix(BytesMut::new()),
        }),
        prefix: None,
    })
}

pub(crate) async fn dial_tcp_tls(
    host: &str,
    port: u16,
    uuid: &str,
    target: &DialTarget,
    options: &DialOptions,
) -> Result<DialResult, HttpError> {
    assert_valid_target_port(target.port, "VLESS")?;
    assert_valid_target_host(&target.host, "VLESS", Some(255))?;
    let socket = connect_or_dial_error(options, host, port, true).await?;
    frame_over_stream(socket, uuid, target).await
}

/// `dialVlessWsTls`: TLS to the proxy, a WebSocket upgrade, then VLESS
/// framing over the tunnel.
pub(crate) async fn dial_ws_tls(
    host: &str,
    port: u16,
    uuid: &str,
    ws_host: Option<&str>,
    path: &str,
    target: &DialTarget,
    options: &DialOptions,
) -> Result<DialResult, HttpError> {
    assert_valid_target_port(target.port, "VLESS")?;
    assert_valid_target_host(&target.host, "VLESS", Some(255))?;
    let socket = connect_or_dial_error(options, host, port, true).await?;
    let upgrade = WsUpgradeOptions {
        host: ws_host.unwrap_or(host).to_owned(),
        path: path.to_owned(),
        ..WsUpgradeOptions::default()
    };
    let random: Arc<dyn RandomSource> = options.entropy.clone();
    let tunnel = ws_upgrade_and_frame(socket, &upgrade, random).await?;
    frame_over_stream(tunnel, uuid, target).await
}

enum StripState {
    Prefix(BytesMut),
    Body(BytesMut),
    Failed,
}

struct ReplyStrip {
    inner: BoxedIo,
    state: StripState,
}

impl AsyncRead for ReplyStrip {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            match &mut this.state {
                StripState::Failed => return Poll::Ready(Err(io::Error::other("VLESS reply already failed"))),
                StripState::Body(leftover) => {
                    if !leftover.is_empty() {
                        let n = leftover.len().min(buf.remaining());
                        buf.put_slice(&leftover[..n]);
                        leftover.advance(n);
                        return Poll::Ready(Ok(()));
                    }
                    return Pin::new(&mut this.inner).poll_read(cx, buf);
                }
                StripState::Prefix(acc) => {
                    if acc.len() >= 2 {
                        if acc[0] != 0x00 {
                            let error = dial_error(
                                DialStage::ProxyHandshake,
                                format!("VLESS reply: bad version 0x{:x}", acc[0]),
                            );
                            this.state = StripState::Failed;
                            return Poll::Ready(Err(HttpError::into_io(error)));
                        }
                        let need = 2 + usize::from(acc[1]);
                        if acc.len() >= need {
                            let mut rest = std::mem::take(acc);
                            rest.advance(need);
                            this.state = StripState::Body(rest);
                            continue;
                        }
                    }
                    let mut chunk = [0u8; 4096];
                    let mut read = ReadBuf::new(&mut chunk);
                    ready!(Pin::new(&mut this.inner).poll_read(cx, &mut read))?;
                    if read.filled().is_empty() {
                        let message = if acc.len() < 2 {
                            "VLESS reply: EOF before prefix"
                        } else {
                            "VLESS reply: EOF in addons"
                        };
                        this.state = StripState::Failed;
                        return Poll::Ready(Err(HttpError::into_io(dial_error(DialStage::ProxyHandshake, message))));
                    }
                    acc.extend_from_slice(read.filled());
                }
            }
        }
    }
}

impl AsyncWrite for ReplyStrip {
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
