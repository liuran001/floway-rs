//! Per-protocol dialers.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::{Buf, BytesMut};
use floway_http::{BoxedIo, HttpError};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::config::ProxyConfig;
use crate::dial::{DialOptions, DialResult, DialTarget};

pub(crate) mod http_connect;
pub(crate) mod reality;
pub(crate) mod shadowsocks;
pub(crate) mod socks5;
pub(crate) mod trojan;
pub(crate) mod vless;

pub(crate) async fn dispatch(
    config: &ProxyConfig,
    target: &DialTarget,
    options: &DialOptions,
) -> Result<DialResult, HttpError> {
    match config {
        ProxyConfig::Http {
            host,
            port,
            tls,
            username,
            password,
            ..
        } => {
            let auth = username.as_deref().map(|u| (u, password.as_deref().unwrap_or("")));
            http_connect::dial(host, *port, *tls, auth, target, options).await
        }
        ProxyConfig::Socks5 {
            host,
            port,
            username,
            password,
            ..
        } => {
            let auth = username.as_deref().map(|u| (u, password.as_deref().unwrap_or("")));
            socks5::dial(host, *port, auth, target, options).await
        }
        ProxyConfig::Shadowsocks {
            host,
            port,
            method,
            password,
            ..
        } => shadowsocks::dial_aead(host, *port, *method, password, target, options).await,
        ProxyConfig::Shadowsocks2022 {
            host,
            port,
            method,
            password_base64,
            ..
        } => shadowsocks::dial_2022(host, *port, *method, password_base64, target, options).await,
        ProxyConfig::Trojan {
            host,
            port,
            password,
            sni,
            allow_insecure,
            ..
        } => trojan::dial(host, *port, password, sni.as_deref(), *allow_insecure, target, options).await,
        ProxyConfig::VlessTcp { host, port, uuid, .. } => vless::dial_tcp_tls(host, *port, uuid, target, options).await,
        ProxyConfig::VlessWs {
            host,
            port,
            uuid,
            ws_host,
            path,
            ..
        } => vless::dial_ws_tls(host, *port, uuid, ws_host.as_deref(), path, target, options).await,
        ProxyConfig::Reality {
            host,
            port,
            uuid,
            public_key,
            server_name,
            short_id,
            ..
        } => {
            let server = reality::RealityServer {
                host,
                port: *port,
                uuid,
                public_key,
                server_name,
                short_id: short_id.as_deref(),
            };
            reality::dial(server, target, options).await
        }
    }
}

/// A stream that serves `leftover` before reading `inner`: the bytes a
/// handshake read past its own reply.
pub(crate) fn with_read_prefix(inner: BoxedIo, leftover: Vec<u8>) -> BoxedIo {
    if leftover.is_empty() {
        return inner;
    }
    Box::new(ReadPrefixed {
        inner,
        leftover: BytesMut::from(&leftover[..]),
    })
}

struct ReadPrefixed {
    inner: BoxedIo,
    leftover: BytesMut,
}

impl AsyncRead for ReadPrefixed {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if !this.leftover.is_empty() {
            let n = this.leftover.len().min(buf.remaining());
            buf.put_slice(&this.leftover[..n]);
            this.leftover.advance(n);
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for ReadPrefixed {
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
