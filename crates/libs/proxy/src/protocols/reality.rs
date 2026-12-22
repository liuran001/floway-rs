//! VLESS over REALITY: `protocols/reality.ts`.
//!
//! REALITY is a TLS 1.3 client that
//!   1. names a real domain (e.g. www.cloudflare.com) in its SNI;
//!   2. seals a proof of the server's public key into the 32-byte session id
//!      of its ClientHello, in place, with AES-256-GCM:
//!      plaintext = [version_x, version_y, version_z, 0, ts(4 BE), shortId(8)]
//!      key       = HKDF-SHA256(X25519(key share, serverPub), salt = random[0..20], info = "REALITY", 32)
//!      nonce     = random[20..32]
//!      AAD       = the ClientHello with its session id zeroed
//!   3. knows the server by the tag in the last 64 bytes of its leaf
//!      certificate, HMAC-SHA512(authKey, leaf Ed25519 public key), which
//!      stands in place of the chain and of the transcript signature.
//!
//! The server computes X25519(serverPriv, key share), so the TLS key share
//! and the seal use one key pair.
//!
//! rustls neither shows the ClientHello before it is sent nor takes a session
//! id. Its ClientHello is a function of the randomness and the key share it
//! is given, though, so it is written twice from the same ones: once with an
//! empty session id, to be sealed, and once with the sealed session id, to be
//! sent.
//!
//! <https://github.com/XTLS/REALITY>
//! <https://github.com/XTLS/Xray-core/blob/main/transport/internet/reality/reality.go>

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, OnceLock};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use aws_lc_rs::agreement::{self, PrivateKey, UnparsedPublicKey, X25519};
use floway_http::{BoxedIo, DialStage, HttpError, tls_stream};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use rustls::client::Resumption;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{
    ActiveKeyExchange, CryptoProvider, GetRandomFailed, SecureRandom, SharedSecret, SupportedKxGroup,
};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, NamedGroup, SignatureScheme};
use sha2::{Sha256, Sha512};
use tokio_rustls::TlsConnector;

use super::vless;
use crate::dial::{
    DialOptions, DialResult, DialTarget, assert_valid_target_host, assert_valid_target_port, connect_or_dial_error,
    dial_error,
};
use crate::encoding::base64url_decode;

/// Xray version stamp in the session id.
const XRAY_VERSION: [u8; 3] = [25, 4, 30];

/// Per Xray-core's `copy(hello.SessionId[8:], config.ShortId)` any slice up to
/// 8 bytes is accepted and the rest of the slot stays zero.
const MAX_SHORT_ID_BYTES: usize = 8;

/// Where the session id is in a ClientHello handshake message: after
/// type (1), length (3), version (2), random (32) and its own length (1).
const SESSION_ID: std::ops::Range<usize> = 39..71;

/// SubjectPublicKeyInfo of an Ed25519 key up to its 32 raw bytes (RFC 8410 §4).
const ED25519_SPKI_PREFIX: [u8; 12] = [0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00];

pub(crate) struct RealityServer<'a> {
    pub host: &'a str,
    pub port: u16,
    pub uuid: &'a str,
    pub public_key: &'a str,
    pub server_name: &'a str,
    pub short_id: Option<&'a str>,
}

/// `dialReality`.
pub(crate) async fn dial(
    server: RealityServer<'_>,
    target: &DialTarget,
    options: &DialOptions,
) -> Result<DialResult, HttpError> {
    assert_valid_target_port(target.port, "REALITY")?;
    assert_valid_target_host(&target.host, "REALITY", Some(255))?;
    let server_pub = base64url_decode(server.public_key).map_err(|cause| {
        HttpError::dial(
            DialStage::Config,
            "REALITY: invalid base64 in pbk",
            Some(Box::new(cause)),
        )
    })?;
    let server_pub: [u8; 32] = server_pub.try_into().map_err(|bytes: Vec<u8>| {
        dial_error(
            DialStage::Config,
            format!("REALITY: server pubkey must be 32 bytes, got {}", bytes.len()),
        )
    })?;
    let short_id = parse_short_id(server.short_id.unwrap_or(""))?;

    let socket = connect_or_dial_error(options, server.host, server.port, false).await?;
    let hello = Hello::new(options);
    let auth_key = hello.auth_key(&server_pub)?;
    let session_id = session_id(options.entropy.unix_seconds(), short_id);
    let stream = handshake(socket, server.server_name, hello, auth_key, session_id).await?;
    vless::frame_over_stream(stream, server.uuid, target).await
}

/// `parseShortId`: hex, padded with zeros on the right.
fn parse_short_id(hex: &str) -> Result<[u8; MAX_SHORT_ID_BYTES], HttpError> {
    let length = hex.encode_utf16().count();
    if length > MAX_SHORT_ID_BYTES * 2 {
        return Err(dial_error(
            DialStage::Config,
            format!(
                "REALITY: shortId hex must be 0..{} chars, got {length}",
                MAX_SHORT_ID_BYTES * 2
            ),
        ));
    }
    if !hex.len().is_multiple_of(2) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(dial_error(DialStage::Config, "REALITY: invalid hex in sid"));
    }
    let mut out = [0; MAX_SHORT_ID_BYTES];
    for (i, byte) in out.iter_mut().take(hex.len() / 2).enumerate() {
        *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).expect("hex checked");
    }
    Ok(out)
}

/// `buildRealitySessionId`, without the 16 bytes the seal's tag takes.
fn session_id(unix_seconds: u64, short_id: [u8; MAX_SHORT_ID_BYTES]) -> [u8; 16] {
    let mut out = [0; 16];
    out[..3].copy_from_slice(&XRAY_VERSION);
    // The low 32 bits, as `tsSec >>> 24` and so on take them.
    out[4..8].copy_from_slice(&(unix_seconds as u32).to_be_bytes());
    out[8..].copy_from_slice(&short_id);
    out
}

/// Everything a ClientHello is made of that is random.
struct Hello {
    random: [u8; 32],
    extension_order: [u8; 2],
    key_share: Arc<PrivateKey>,
}

impl Hello {
    fn new(options: &DialOptions) -> Self {
        let private = PrivateKey::from_private_key(&X25519, &options.random::<32>());
        Self {
            random: options.random(),
            extension_order: options.random(),
            key_share: Arc::new(private.expect("any 32 bytes are an X25519 key")),
        }
    }

    /// The key shared by the seal and the tag in the server's certificate. A
    /// public key of low order is the operator's mistake.
    fn auth_key(&self, server_pub: &[u8; 32]) -> Result<[u8; 32], HttpError> {
        let peer = UnparsedPublicKey::new(&X25519, server_pub);
        let shared = agreement::agree(&self.key_share, peer, (), |secret| Ok(secret.to_vec())).map_err(|()| {
            dial_error(
                DialStage::Config,
                "REALITY: pbk failed X25519 derive — public key is invalid or off-curve",
            )
        })?;
        let mut key = [0; 32];
        Hkdf::<Sha256>::new(Some(&self.random[..20]), &shared)
            .expand(b"REALITY", &mut key)
            .expect("32 bytes are a valid HKDF length");
        Ok(key)
    }
}

/// What rustls draws while it writes the ClientHello this thread is making:
/// its random numbers in order, and the key share.
struct Drawn {
    random: VecDeque<Vec<u8>>,
    key_share: Option<Arc<PrivateKey>>,
}

thread_local! {
    static DRAWN: RefCell<Option<Drawn>> = const { RefCell::new(None) };
}

/// Run `build`, which writes one ClientHello, with `hello` and `session_id`
/// for its randomness.
fn with_drawn<T>(hello: &Hello, session_id: &[u8], build: impl FnOnce() -> T) -> T {
    let drawn = Drawn {
        random: [session_id, &hello.extension_order, &hello.random]
            .map(<[u8]>::to_vec)
            .into(),
        key_share: Some(hello.key_share.clone()),
    };
    DRAWN.with_borrow_mut(|slot| *slot = Some(drawn));
    let built = build();
    DRAWN.with_borrow_mut(|slot| *slot = None);
    built
}

#[derive(Debug)]
struct HelloRandom;

impl SecureRandom for HelloRandom {
    fn fill(&self, buf: &mut [u8]) -> Result<(), GetRandomFailed> {
        let next = DRAWN.with_borrow_mut(|slot| slot.as_mut().and_then(|drawn| drawn.random.pop_front()));
        match next {
            Some(bytes) if bytes.len() == buf.len() => {
                buf.copy_from_slice(&bytes);
                Ok(())
            }
            Some(_) => Err(GetRandomFailed),
            None => aws_lc_rs::rand::fill(buf).map_err(|_| GetRandomFailed),
        }
    }
}

/// X25519 whose key pair the seal knows too.
#[derive(Debug)]
struct SharedX25519;

impl SupportedKxGroup for SharedX25519 {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, rustls::Error> {
        let drawn = DRAWN.with_borrow_mut(|slot| slot.as_mut().and_then(|drawn| drawn.key_share.take()));
        let private = match drawn {
            Some(private) => private,
            None => Arc::new(PrivateKey::generate(&X25519).map_err(|_| GetRandomFailed)?),
        };
        let public = private.compute_public_key().map_err(|_| GetRandomFailed)?;
        Ok(Box::new(SharedExchange {
            private,
            public: public.as_ref().to_vec(),
        }))
    }

    fn name(&self) -> NamedGroup {
        NamedGroup::X25519
    }
}

struct SharedExchange {
    private: Arc<PrivateKey>,
    public: Vec<u8>,
}

impl ActiveKeyExchange for SharedExchange {
    fn complete(self: Box<Self>, peer: &[u8]) -> Result<SharedSecret, rustls::Error> {
        agreement::agree(
            &self.private,
            UnparsedPublicKey::new(&X25519, peer),
            rustls::Error::PeerMisbehaved(rustls::PeerMisbehaved::InvalidKeyShare),
            |secret| Ok(SharedSecret::from(secret)),
        )
    }

    fn pub_key(&self) -> &[u8] {
        &self.public
    }

    fn group(&self) -> NamedGroup {
        NamedGroup::X25519
    }
}

fn provider() -> Arc<CryptoProvider> {
    static PROVIDER: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| {
            Arc::new(CryptoProvider {
                kx_groups: vec![&SharedX25519],
                secure_random: &HelloRandom,
                ..rustls::crypto::aws_lc_rs::default_provider()
            })
        })
        .clone()
}

/// Knows the server by the tag in its leaf certificate. Why it refused one is
/// kept, since the handshake's own error does not carry a dial stage.
#[derive(Debug)]
struct LeafTag {
    auth_key: [u8; 32],
    refused: Arc<OnceLock<String>>,
}

impl ServerCertVerifier for LeafTag {
    fn verify_server_cert(
        &self,
        leaf: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        verify_leaf(&self.auth_key, leaf).map_err(|reason| {
            let _ = self.refused.set(reason);
            rustls::Error::InvalidCertificate(rustls::CertificateError::ApplicationVerificationFailure)
        })?;
        Ok(ServerCertVerified::assertion())
    }

    // The certificate is forged; its tag is the whole proof, and the
    // signature over the transcript says nothing more.
    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        provider().signature_verification_algorithms.supported_schemes()
    }
}

/// `verifyRealityLeaf`. The server writes the tag over the last 64 bytes of
/// the certificate, which are the signature of an Ed25519 one
/// (XTLS/REALITY handshake_server_tls13.go:149-151, Xray-core
/// reality.go:84-87).
fn verify_leaf(auth_key: &[u8; 32], leaf: &[u8]) -> Result<(), String> {
    let public = subject_public_key_info(leaf)
        .and_then(|spki| spki.strip_prefix(&ED25519_SPKI_PREFIX))
        .filter(|key| key.len() == 32)
        .ok_or("REALITY: leaf cert is not Ed25519 (REALITY servers always present an Ed25519 leaf)")?;
    let Some(tag) = leaf.len().checked_sub(64).map(|start| &leaf[start..]) else {
        return Err(format!(
            "REALITY: leaf cert DER is {} bytes, cannot hold a 64-byte HMAC tag",
            leaf.len()
        ));
    };
    Hmac::<Sha512>::new_from_slice(auth_key)
        .expect("HMAC takes a key of any length")
        .chain_update(public)
        .verify_slice(tag)
        .map_err(|_| "REALITY: server HMAC-SHA512 over leaf pubkey did not match cert signatureValue".to_owned())
}

/// The SubjectPublicKeyInfo of an X.509 certificate, header included. The
/// leaf is minimal (serial number 0, no names), so nothing else of it is
/// judged.
fn subject_public_key_info(certificate: &[u8]) -> Option<&[u8]> {
    const SEQUENCE: u8 = 0x30;
    const INTEGER: u8 = 0x02;
    const EXPLICIT_VERSION: u8 = 0xa0;

    let (certificate, _) = der_value(certificate, SEQUENCE)?;
    let (mut tbs, _) = der_value(certificate, SEQUENCE)?;
    if tbs.first() == Some(&EXPLICIT_VERSION) {
        tbs = der_value(tbs, EXPLICIT_VERSION)?.1;
    }
    tbs = der_value(tbs, INTEGER)?.1;
    // Signature algorithm, issuer, validity, subject.
    for _ in 0..4 {
        tbs = der_value(tbs, SEQUENCE)?.1;
    }
    let (_, rest) = der_value(tbs, SEQUENCE)?;
    Some(&tbs[..tbs.len() - rest.len()])
}

/// The contents of the DER value `input` starts with, and what follows it.
fn der_value(input: &[u8], tag: u8) -> Option<(&[u8], &[u8])> {
    let (&[found, first], rest) = input.split_first_chunk::<2>()?;
    if found != tag {
        return None;
    }
    let (length, rest) = if first < 0x80 {
        (usize::from(first), rest)
    } else {
        let count = usize::from(first & 0x7f);
        if count == 0 || count > 4 {
            return None;
        }
        let (length, rest) = rest.split_at_checked(count)?;
        (length.iter().fold(0, |n, b| (n << 8) | usize::from(*b)), rest)
    };
    rest.split_at_checked(length)
}

/// The ClientHello rustls writes from `hello`, as a handshake message.
fn client_hello(
    config: &Arc<ClientConfig>,
    name: &ServerName<'static>,
    hello: &Hello,
    session_id: &[u8; 32],
) -> io::Result<Vec<u8>> {
    let mut connection = with_drawn(hello, session_id, || {
        ClientConnection::new(config.clone(), name.clone())
    })
    .map_err(io::Error::other)?;
    let mut record = Vec::new();
    connection.write_tls(&mut record)?;
    // One plaintext record: type (1), version (2), length (2).
    let message = record.split_off(5.min(record.len()));
    if message.get(SESSION_ID) != Some(session_id) {
        return Err(io::Error::other("REALITY: session_id placeholder mismatch"));
    }
    Ok(message)
}

/// `runRealityHandshake`.
async fn handshake(
    socket: BoxedIo,
    server_name: &str,
    hello: Hello,
    auth_key: [u8; 32],
    session_id: [u8; 16],
) -> Result<BoxedIo, HttpError> {
    let refused = Arc::new(OnceLock::new());
    let connect = connect(
        socket,
        server_name,
        &hello,
        &session_id,
        LeafTag {
            auth_key,
            refused: refused.clone(),
        },
    );
    connect.await.map_err(|cause| match refused.get() {
        Some(reason) => dial_error(DialStage::ProxyHandshake, reason.as_str()),
        // Whether the server refused the seal or the handshake itself failed
        // cannot be told apart.
        None => HttpError::dial(
            DialStage::OuterTls,
            "REALITY outer tls handshake failed",
            Some(Box::new(cause)),
        ),
    })
}

async fn connect(
    socket: BoxedIo,
    server_name: &str,
    hello: &Hello,
    session_id: &[u8; 16],
    verifier: LeafTag,
) -> io::Result<BoxedIo> {
    let auth_key = verifier.auth_key;
    let mut config = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    config.resumption = Resumption::disabled();
    let config = Arc::new(config);
    let name = ServerName::try_from(server_name.to_owned())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;

    let unsealed = client_hello(&config, &name, hello, &[0; 32])?;
    let sealed = seal(&auth_key, &hello.random, &unsealed, session_id);
    let stream = with_drawn(hello, &sealed, || TlsConnector::from(config).connect(name, socket)).await?;
    Ok(tls_stream(stream))
}

/// The sealed session id: 16 bytes of ciphertext and the 16-byte tag.
/// `unsealed` is the ClientHello with its session id zeroed.
fn seal(auth_key: &[u8; 32], random: &[u8; 32], unsealed: &[u8], session_id: &[u8; 16]) -> [u8; 32] {
    let nonce: [u8; 12] = random[20..].try_into().expect("12 bytes");
    Aes256Gcm::new(auth_key.into())
        .encrypt(
            &Nonce::from(nonce),
            Payload {
                msg: session_id,
                aad: unsealed,
            },
        )
        .expect("AES-GCM seals 16 bytes")
        .try_into()
        .expect("16 bytes and a 16-byte tag")
}
