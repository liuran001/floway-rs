//! SOCKS5 (TCP CONNECT): `protocols/socks5.ts`. The whole handshake runs
//! inside the dial, so its deadline covers it.

use floway_http::{DialStage, HttpError};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::bytes::{SOCKS_ATYP, encode_atyp_address};
use crate::dial::{
    DialOptions, DialResult, DialTarget, assert_valid_target_host, assert_valid_target_port, connect_or_dial_error,
    dial_error,
};

/// `buildSocks5ConnectRequest`: VER | CMD=CONNECT | RSV | ATYP+addr | port.
pub(crate) fn connect_request(host: &str, port: u16) -> Vec<u8> {
    let mut out = vec![0x05, 0x01, 0x00];
    out.extend(encode_atyp_address(host, SOCKS_ATYP));
    out.extend_from_slice(&port.to_be_bytes());
    out
}

fn handshake(message: impl Into<String>) -> HttpError {
    dial_error(DialStage::ProxyHandshake, message)
}

pub(crate) async fn dial(
    host: &str,
    port: u16,
    auth: Option<(&str, &str)>,
    target: &DialTarget,
    options: &DialOptions,
) -> Result<DialResult, HttpError> {
    assert_valid_target_port(target.port, "SOCKS5")?;
    assert_valid_target_host(&target.host, "SOCKS5", Some(255))?;
    let mut socket = connect_or_dial_error(options, host, port, false).await?;

    // Reads exactly `n` bytes, with the TS EOF message.
    let mut pending: Vec<u8> = Vec::new();
    macro_rules! expect {
        ($n:expr) => {{
            let n: usize = $n;
            while pending.len() < n {
                let mut chunk = [0u8; 512];
                let read = socket.read(&mut chunk).await.map_err(HttpError::transport)?;
                if read == 0 {
                    return Err(handshake(format!(
                        "SOCKS5: unexpected EOF, want {n} got {}",
                        pending.len()
                    )));
                }
                pending.extend_from_slice(&chunk[..read]);
            }
            pending.drain(..n).collect::<Vec<u8>>()
        }};
    }

    // 1. Greeting.
    let greeting: &[u8] = if auth.is_some() {
        &[0x05, 0x02, 0x00, 0x02]
    } else {
        &[0x05, 0x01, 0x00]
    };
    socket.write_all(greeting).await.map_err(HttpError::transport)?;
    let select = expect!(2);
    if select[0] != 0x05 {
        return Err(handshake(format!("SOCKS5 bad version in method-select: {}", select[0])));
    }
    if select[1] == 0xff {
        return Err(handshake("SOCKS5 no acceptable methods"));
    }
    if select[1] != 0x00 && select[1] != 0x02 {
        return Err(handshake(format!("SOCKS5 unexpected method: {}", select[1])));
    }

    // 2. Username/password sub-negotiation (RFC 1929).
    if select[1] == 0x02 {
        let Some((username, password)) = auth else {
            return Err(handshake("SOCKS5 server demanded user/pass but no creds"));
        };
        let (u, p) = (username.as_bytes(), password.as_bytes());
        if u.len() > 255 || p.len() > 255 {
            return Err(handshake("SOCKS5 cred too long"));
        }
        let mut frame = vec![0x01, u.len() as u8];
        frame.extend_from_slice(u);
        frame.push(p.len() as u8);
        frame.extend_from_slice(p);
        socket.write_all(&frame).await.map_err(HttpError::transport)?;
        let reply = expect!(2);
        if reply[0] != 0x01 {
            return Err(handshake(format!("SOCKS5 auth bad version: {}", reply[0])));
        }
        if reply[1] != 0x00 {
            return Err(handshake(format!("SOCKS5 auth failed status={}", reply[1])));
        }
    }

    // 3. CONNECT.
    socket
        .write_all(&connect_request(&target.host, target.port))
        .await
        .map_err(HttpError::transport)?;

    // 4. Reply: VER REP RSV ATYP, then BND.ADDR and BND.PORT.
    let head = expect!(4);
    if head[0] != 0x05 {
        return Err(handshake(format!("SOCKS5 reply bad version: {}", head[0])));
    }
    if head[1] != 0x00 {
        return Err(handshake(format!("SOCKS5 connect failed status={}", head[1])));
    }
    // RFC 1928 §6: RSV must be zero.
    if head[2] != 0x00 {
        return Err(handshake(format!(
            "SOCKS5 reply RSV byte non-zero (got 0x{:02x})",
            head[2]
        )));
    }
    let bound_len = match head[3] {
        0x01 => 4,
        0x04 => 16,
        0x03 => usize::from(expect!(1)[0]),
        other => return Err(handshake(format!("SOCKS5 reply unknown ATYP: {other}"))),
    };
    let _bound = expect!(bound_len + 2);

    // Bytes past the reply already belong to the tunnel.
    let prefix_read = std::mem::take(&mut pending);
    Ok(DialResult {
        stream: super::with_read_prefix(socket, prefix_read),
        prefix: None,
    })
}
