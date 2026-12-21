//! Shadowsocks AEAD (SIP004) and AEAD-2022 (SIP022) TCP streams:
//! `protocols/shadowsocks.ts`, `shadowsocks-2022.ts`, `shadowsocks-aead.ts`.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes128Gcm, Aes256Gcm};
use bytes::{Buf, BytesMut};
use chacha20poly1305::ChaCha20Poly1305;
use floway_http::{BoxedIo, DialStage, HttpError};
use md5::Md5;
use sha1::Sha1;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};

use crate::bytes::{SOCKS_ATYP, encode_atyp_address};
use crate::config::{Ss2022Method, SsMethod};
use crate::dial::{
    DialOptions, DialResult, DialTarget, Entropy, assert_valid_target_host, assert_valid_target_port,
    connect_or_dial_error, dial_error,
};
use crate::encoding::base64_decode;

const TAG: usize = 16;
/// SIP004 caps a chunk's payload at 0x3FFF bytes.
const MAX_PAYLOAD_AEAD: usize = 0x3fff;
/// SIP022 lets a chunk carry up to 0xFFFF bytes.
const MAX_PAYLOAD_2022: usize = 0xffff;
const SUBKEY_CONTEXT_2022: &str = "shadowsocks 2022 session subkey";

enum Cipher {
    Aes128(Box<Aes128Gcm>),
    Aes256(Box<Aes256Gcm>),
    Chacha(Box<ChaCha20Poly1305>),
}

/// 12-byte little-endian counter nonce, as both specs prescribe.
fn le_nonce(counter: u64) -> [u8; 12] {
    let mut out = [0u8; 12];
    out[..8].copy_from_slice(&counter.to_le_bytes());
    out
}

impl Cipher {
    fn new(chacha: bool, key: &[u8]) -> Self {
        if chacha {
            return Self::Chacha(Box::new(ChaCha20Poly1305::new_from_slice(key).expect("32-byte key")));
        }
        match key.len() {
            16 => Self::Aes128(Box::new(Aes128Gcm::new_from_slice(key).expect("16-byte key"))),
            _ => Self::Aes256(Box::new(Aes256Gcm::new_from_slice(key).expect("32-byte key"))),
        }
    }

    fn seal(&self, counter: u64, plaintext: &[u8]) -> Vec<u8> {
        let nonce = le_nonce(counter);
        let sealed = match self {
            Self::Aes128(c) => c.encrypt(&nonce.into(), plaintext),
            Self::Aes256(c) => c.encrypt(&nonce.into(), plaintext),
            Self::Chacha(c) => c.encrypt(&nonce.into(), plaintext),
        };
        sealed.expect("sealing a bounded chunk cannot fail")
    }

    /// The messages `@noble/ciphers` throws on a tag mismatch.
    fn open(&self, counter: u64, sealed: &[u8]) -> Result<Vec<u8>, String> {
        let nonce = le_nonce(counter);
        match self {
            Self::Aes128(c) => c
                .decrypt(&nonce.into(), sealed)
                .map_err(|_| "aes-gcm: invalid tag".to_owned()),
            Self::Aes256(c) => c
                .decrypt(&nonce.into(), sealed)
                .map_err(|_| "aes-gcm: invalid tag".to_owned()),
            Self::Chacha(c) => c.decrypt(&nonce.into(), sealed).map_err(|_| "invalid tag".to_owned()),
        }
    }
}

/// `evpBytesToKey`: OpenSSL's MD5 key stretch, as SIP004 derives the master key.
pub(crate) fn evp_bytes_to_key(password: &str, key_len: usize) -> Vec<u8> {
    use md5::Digest;
    let mut out = Vec::with_capacity(key_len);
    let mut prev: Vec<u8> = Vec::new();
    while out.len() < key_len {
        let mut hasher = Md5::new();
        hasher.update(&prev);
        hasher.update(password.as_bytes());
        let digest = hasher.finalize().to_vec();
        let take = digest.len().min(key_len - out.len());
        out.extend_from_slice(&digest[..take]);
        prev = digest;
    }
    out
}

fn aead_subkey(master: &[u8], salt: &[u8], key_len: usize) -> Vec<u8> {
    let mut out = vec![0u8; key_len];
    hkdf::Hkdf::<Sha1>::new(Some(salt), master)
        .expand(b"ss-subkey", &mut out)
        .expect("HKDF-SHA1 yields 32 bytes");
    out
}

fn subkey_2022(psk: &[u8], salt: &[u8], key_len: usize) -> Vec<u8> {
    let mut hasher = blake3::Hasher::new_derive_key(SUBKEY_CONTEXT_2022);
    hasher.update(psk);
    hasher.update(salt);
    let mut out = vec![0u8; key_len];
    hasher.finalize_xof().fill(&mut out);
    out
}

/// `buildSsAddress`: ATYP | addr | port.
pub(crate) fn ss_address(target: &DialTarget) -> Vec<u8> {
    let mut out = encode_atyp_address(&target.host, SOCKS_ATYP);
    out.extend_from_slice(&target.port.to_be_bytes());
    out
}

fn aead_key_len(method: SsMethod) -> usize {
    match method {
        SsMethod::Aes128Gcm => 16,
        SsMethod::Aes256Gcm | SsMethod::Chacha20IetfPoly1305 => 32,
    }
}

fn key_len_2022(method: Ss2022Method) -> usize {
    match method {
        Ss2022Method::Blake3Aes128Gcm => 16,
        Ss2022Method::Blake3Aes256Gcm | Ss2022Method::Blake3Chacha20Poly1305 => 32,
    }
}

pub(crate) async fn dial_aead(
    host: &str,
    port: u16,
    method: SsMethod,
    password: &str,
    target: &DialTarget,
    options: &DialOptions,
) -> Result<DialResult, HttpError> {
    assert_valid_target_port(target.port, "SS")?;
    assert_valid_target_host(&target.host, "SS", Some(255))?;
    let key_len = aead_key_len(method);
    let mut socket = connect_or_dial_error(options, host, port, false).await?;

    let master = evp_bytes_to_key(password, key_len);
    let chacha = method == SsMethod::Chacha20IetfPoly1305;
    let send_salt = options.random_vec(key_len);
    let send = Cipher::new(chacha, &aead_subkey(&master, &send_salt, key_len));

    let mut initial = send_salt.clone();
    initial.extend(send.seal(0, &(ss_address(target).len() as u16).to_be_bytes()));
    initial.extend(send.seal(1, &ss_address(target)));
    socket.write_all(&initial).await.map_err(HttpError::transport)?;

    let stream = SsStream {
        inner: socket,
        flavor: Flavor::Aead { master },
        chacha,
        key_len,
        send,
        send_nonce: 2,
        send_salt,
        recv: None,
        recv_nonce: 0,
        bootstrapped: false,
        raw: BytesMut::new(),
        plain: BytesMut::new(),
        pending_len: None,
        out: BytesMut::new(),
        eof: false,
        entropy: options.entropy.clone(),
    };
    Ok(DialResult {
        stream: Box::new(stream),
        prefix: None,
    })
}

pub(crate) async fn dial_2022(
    host: &str,
    port: u16,
    method: Ss2022Method,
    password_base64: &str,
    target: &DialTarget,
    options: &DialOptions,
) -> Result<DialResult, HttpError> {
    assert_valid_target_port(target.port, "SS2022")?;
    assert_valid_target_host(&target.host, "SS2022", Some(255))?;
    let key_len = key_len_2022(method);
    let psk = base64_decode(password_base64).map_err(|cause| {
        HttpError::dial(
            DialStage::Config,
            "SS2022: invalid base64 in PSK",
            Some(Box::new(cause)),
        )
    })?;
    if psk.len() != key_len {
        return Err(dial_error(
            DialStage::Config,
            format!("SS2022: PSK is {} bytes, expected {key_len}", psk.len()),
        ));
    }
    let mut socket = connect_or_dial_error(options, host, port, false).await?;

    let chacha = method == Ss2022Method::Blake3Chacha20Poly1305;
    let send_salt = options.random_vec(key_len);
    let send = Cipher::new(chacha, &subkey_2022(&psk, &send_salt, key_len));

    // Variable header: ATYP | addr | port | paddingLen | padding.
    let mut variable = ss_address(target);
    let padding: [u8; 16] = options.random();
    variable.extend_from_slice(&(padding.len() as u16).to_be_bytes());
    variable.extend_from_slice(&padding);

    // Fixed header: type=0 (request) | timestamp | variable header length.
    let mut fixed = vec![0x00];
    fixed.extend_from_slice(&options.entropy.unix_seconds().to_be_bytes());
    fixed.extend_from_slice(&(variable.len() as u16).to_be_bytes());

    let mut initial = send_salt.clone();
    initial.extend(send.seal(0, &fixed));
    initial.extend(send.seal(1, &variable));
    socket.write_all(&initial).await.map_err(HttpError::transport)?;

    let stream = SsStream {
        inner: socket,
        flavor: Flavor::Ss2022 { psk },
        chacha,
        key_len,
        send,
        send_nonce: 2,
        send_salt,
        recv: None,
        recv_nonce: 0,
        bootstrapped: false,
        raw: BytesMut::new(),
        plain: BytesMut::new(),
        pending_len: None,
        out: BytesMut::new(),
        eof: false,
        entropy: options.entropy.clone(),
    };
    Ok(DialResult {
        stream: Box::new(stream),
        prefix: None,
    })
}

enum Flavor {
    Aead { master: Vec<u8> },
    Ss2022 { psk: Vec<u8> },
}

struct SsStream {
    inner: BoxedIo,
    flavor: Flavor,
    chacha: bool,
    key_len: usize,
    send: Cipher,
    send_nonce: u64,
    send_salt: Vec<u8>,
    recv: Option<Cipher>,
    recv_nonce: u64,
    bootstrapped: bool,
    /// Ciphertext read but not yet decrypted.
    raw: BytesMut,
    /// Plaintext decrypted but not yet handed out.
    plain: BytesMut,
    /// A decrypted chunk length whose payload has not arrived yet.
    pending_len: Option<usize>,
    /// Ciphertext accepted from the caller but not yet written.
    out: BytesMut,
    eof: bool,
    entropy: Arc<dyn Entropy>,
}

enum Step {
    /// More plaintext is ready, or the state advanced.
    Progress,
    /// The peer closed cleanly between chunks.
    End,
}

impl SsStream {
    fn label(&self) -> &'static str {
        match self.flavor {
            Flavor::Aead { .. } => "SS",
            Flavor::Ss2022 { .. } => "SS2022",
        }
    }

    fn max_payload(&self) -> usize {
        match self.flavor {
            Flavor::Aead { .. } => MAX_PAYLOAD_AEAD,
            Flavor::Ss2022 { .. } => MAX_PAYLOAD_2022,
        }
    }

    /// Length chunk then payload chunk, each sealed with its own nonce.
    fn seal_chunk(&mut self, payload: &[u8]) -> Vec<u8> {
        let mut out = self.send.seal(self.send_nonce, &(payload.len() as u16).to_be_bytes());
        out.extend(self.send.seal(self.send_nonce + 1, payload));
        self.send_nonce += 2;
        out
    }

    /// Read from the transport until `raw` holds `n` bytes.
    fn poll_fill(&mut self, cx: &mut Context<'_>, n: usize) -> Poll<io::Result<bool>> {
        while self.raw.len() < n {
            if self.eof {
                return Poll::Ready(Ok(false));
            }
            let mut chunk = [0u8; 16 * 1024];
            let mut read = ReadBuf::new(&mut chunk);
            ready!(Pin::new(&mut self.inner).poll_read(cx, &mut read))?;
            if read.filled().is_empty() {
                self.eof = true;
            } else {
                self.raw.extend_from_slice(read.filled());
            }
        }
        Poll::Ready(Ok(true))
    }

    fn eof_error(&self, n: usize) -> HttpError {
        HttpError::Local(format!("{}: EOF, want {n} got {}", self.label(), self.raw.len()))
    }

    fn open(&mut self, n: usize) -> Result<Vec<u8>, HttpError> {
        let sealed = self.raw.split_to(n);
        let cipher = self.recv.as_ref().expect("receive cipher set before any chunk");
        let opened = cipher.open(self.recv_nonce, &sealed).map_err(HttpError::Local)?;
        self.recv_nonce += 1;
        Ok(opened)
    }

    fn step(&mut self, cx: &mut Context<'_>) -> Poll<Result<Step, HttpError>> {
        let key_len = self.key_len;
        if self.recv.is_none() {
            if !ready!(self.poll_fill(cx, key_len)).map_err(HttpError::transport)? {
                return Poll::Ready(Err(self.eof_error(key_len)));
            }
            let salt = self.raw.split_to(key_len);
            let key = match &self.flavor {
                Flavor::Aead { master } => aead_subkey(master, &salt, key_len),
                Flavor::Ss2022 { psk } => subkey_2022(psk, &salt, key_len),
            };
            self.recv = Some(Cipher::new(self.chacha, &key));
            return Poll::Ready(Ok(Step::Progress));
        }

        if matches!(self.flavor, Flavor::Ss2022 { .. }) && !self.bootstrapped {
            return self.step_2022_response_header(cx);
        }

        match self.pending_len {
            None => {
                let n = 2 + TAG;
                if !ready!(self.poll_fill(cx, n)).map_err(HttpError::transport)? {
                    // A clean close between chunks ends the stream.
                    if self.raw.is_empty() && self.bootstrapped {
                        return Poll::Ready(Ok(Step::End));
                    }
                    return Poll::Ready(Err(self.eof_error(n)));
                }
                let len_plain = self.open(n)?;
                let len = usize::from(u16::from_be_bytes([len_plain[0], len_plain[1]]));
                match self.flavor {
                    Flavor::Aead { .. } if len == 0 || len > MAX_PAYLOAD_AEAD => {
                        return Poll::Ready(Err(dial_error(
                            DialStage::ProxyHandshake,
                            format!("SS: bad payload length {len}"),
                        )));
                    }
                    Flavor::Ss2022 { .. } if len == 0 => {
                        return Poll::Ready(Err(dial_error(
                            DialStage::ProxyHandshake,
                            "SS2022: zero-length payload",
                        )));
                    }
                    _ => {}
                }
                self.pending_len = Some(len);
                Poll::Ready(Ok(Step::Progress))
            }
            Some(len) => {
                let n = len + TAG;
                if !ready!(self.poll_fill(cx, n)).map_err(HttpError::transport)? {
                    return Poll::Ready(Err(self.eof_error(n)));
                }
                let payload = self.open(n)?;
                self.pending_len = None;
                self.bootstrapped = true;
                self.plain.extend_from_slice(&payload);
                Poll::Ready(Ok(Step::Progress))
            }
        }
    }

    /// SIP022 response: type=1 | timestamp | request salt | first chunk
    /// length, then the first payload chunk.
    fn step_2022_response_header(&mut self, cx: &mut Context<'_>) -> Poll<Result<Step, HttpError>> {
        let key_len = self.key_len;
        match self.pending_len {
            None => {
                let n = 1 + 8 + key_len + 2 + TAG;
                if !ready!(self.poll_fill(cx, n)).map_err(HttpError::transport)? {
                    return Poll::Ready(Err(self.eof_error(n)));
                }
                let fixed = self.open(n)?;
                if fixed[0] != 0x01 {
                    return Poll::Ready(Err(dial_error(
                        DialStage::ProxyHandshake,
                        format!("SS2022: bad response type {}", fixed[0]),
                    )));
                }
                let timestamp = u64::from_be_bytes(fixed[1..9].try_into().expect("8 bytes"));
                let skew = i128::from(self.entropy.unix_seconds()) - i128::from(timestamp);
                if !(-30..=30).contains(&skew) {
                    return Poll::Ready(Err(dial_error(
                        DialStage::ProxyHandshake,
                        format!("SS2022: response timestamp skew {skew}s outside ±30s window"),
                    )));
                }
                if fixed[9..9 + key_len] != self.send_salt[..] {
                    return Poll::Ready(Err(dial_error(DialStage::ProxyHandshake, "SS2022: salt-echo mismatch")));
                }
                let first = usize::from(u16::from_be_bytes([fixed[9 + key_len], fixed[10 + key_len]]));
                self.pending_len = Some(first);
                Poll::Ready(Ok(Step::Progress))
            }
            Some(len) => {
                let n = len + TAG;
                if !ready!(self.poll_fill(cx, n)).map_err(HttpError::transport)? {
                    return Poll::Ready(Err(self.eof_error(n)));
                }
                let payload = self.open(n)?;
                self.pending_len = None;
                self.bootstrapped = true;
                self.plain.extend_from_slice(&payload);
                Poll::Ready(Ok(Step::Progress))
            }
        }
    }

    /// Before the first payload chunk, anything but a typed dial error is a
    /// handshake failure.
    fn classify(&self, error: HttpError) -> HttpError {
        if self.bootstrapped || matches!(error, HttpError::Dial { .. }) {
            return error;
        }
        let label = self.label();
        dial_error(
            DialStage::ProxyHandshake,
            format!("{label} handshake decrypt failed: {error}"),
        )
    }

    fn poll_flush_out(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while !self.out.is_empty() {
            let n = ready!(Pin::new(&mut self.inner).poll_write(cx, &self.out))?;
            if n == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.out.advance(n);
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncRead for SsStream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            if !this.plain.is_empty() {
                let n = this.plain.len().min(buf.remaining());
                buf.put_slice(&this.plain[..n]);
                this.plain.advance(n);
                return Poll::Ready(Ok(()));
            }
            match ready!(this.step(cx)) {
                Ok(Step::Progress) => {}
                Ok(Step::End) => return Poll::Ready(Ok(())),
                Err(error) => return Poll::Ready(Err(HttpError::into_io(this.classify(error)))),
            }
        }
    }
}

impl AsyncWrite for SsStream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        ready!(this.poll_flush_out(cx))?;
        let max = this.max_payload();
        for piece in buf.chunks(max) {
            let sealed = this.seal_chunk(piece);
            this.out.extend_from_slice(&sealed);
        }
        // Push what the transport takes now; the rest goes on the next
        // write or flush.
        let _ = this.poll_flush_out(cx)?;
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        ready!(this.poll_flush_out(cx))?;
        Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        ready!(this.poll_flush_out(cx))?;
        Pin::new(&mut this.inner).poll_shutdown(cx)
    }
}
