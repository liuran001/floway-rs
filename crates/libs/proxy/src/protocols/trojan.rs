//! Trojan: `protocols/trojan.ts`. TLS to the server, then the request
//! header rides ahead of the first payload write as the dial prefix.
//! Spec: <https://trojan-gfw.github.io/trojan/protocol>

use bytes::Bytes;
use floway_http::{DialStage, HttpError, TlsOptions};
use sha2::{Digest, Sha224};

use crate::bytes::{SOCKS_ATYP, encode_atyp_address};
use crate::dial::{
    DialOptions, DialResult, DialTarget, assert_valid_target_host, assert_valid_target_port, connect_or_dial_error,
};

/// hex(SHA-224(password)) | CRLF | CMD=0x01 | ATYP | addr | port | CRLF
pub(crate) fn request_header(password: &str, target: &DialTarget) -> Vec<u8> {
    let hash = Sha224::digest(password.as_bytes());
    let mut out = Vec::with_capacity(56 + 2 + 1 + 18 + 2 + 2);
    for b in hash.iter() {
        out.extend_from_slice(format!("{b:02x}").as_bytes());
    }
    out.extend_from_slice(b"\r\n\x01");
    out.extend(encode_atyp_address(&target.host, SOCKS_ATYP));
    out.extend_from_slice(&target.port.to_be_bytes());
    out.extend_from_slice(b"\r\n");
    out
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn dial(
    host: &str,
    port: u16,
    password: &str,
    sni: Option<&str>,
    allow_insecure: Option<bool>,
    target: &DialTarget,
    options: &DialOptions,
) -> Result<DialResult, HttpError> {
    assert_valid_target_port(target.port, "Trojan")?;
    assert_valid_target_host(&target.host, "Trojan", Some(255))?;
    let socket = connect_or_dial_error(options, host, port, false).await?;
    let tls = TlsOptions {
        host: sni.unwrap_or(host).to_owned(),
        insecure: allow_insecure.unwrap_or(false),
        ..TlsOptions::default()
    };
    let stream = options.socket_dial.start_tls(socket, tls).await.map_err(|cause| {
        HttpError::dial(
            DialStage::OuterTls,
            "outer tls handshake to trojan server failed",
            Some(Box::new(cause)),
        )
    })?;
    Ok(DialResult {
        stream,
        prefix: Some(Bytes::from(request_header(password, target))),
    })
}
