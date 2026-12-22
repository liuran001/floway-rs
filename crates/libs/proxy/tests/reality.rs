//! VLESS over REALITY against a server that opens the seal and stamps its
//! certificate the way XTLS/REALITY does, and, when `FLOWAY_REALITY_URI`
//! names one, against a real Xray server. The refusals are those of
//! `__tests__/protocols/reality_test.ts`.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use aws_lc_rs::agreement::{self, PrivateKey, UnparsedPublicKey, X25519};
use floway_http::{HttpError, HttpRequest, HttpResponse};
use floway_proxy::{DialOptions, ProxyConfig, ProxyRequestTarget, parse_proxy_uri, run_proxied_request};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use sha2::{Sha256, Sha512};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio_rustls::TlsAcceptor;

const UUID: &str = "11111111-2222-3333-4444-555555555555";
const SERVER_KEY: [u8; 32] = [7; 32];

fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().fold(0u32, |n, b| (n << 8) | u32::from(*b)) << (8 * (3 - chunk.len()));
        for i in 0..=chunk.len() {
            out.push(char::from(ALPHABET[(n >> (18 - 6 * i)) as usize & 63]));
        }
    }
    out
}

fn server_public() -> String {
    let key = PrivateKey::from_private_key(&X25519, &SERVER_KEY).unwrap();
    base64url(key.compute_public_key().unwrap().as_ref())
}

fn config(port: u16, public_key: &str, short_id: Option<&str>) -> ProxyConfig {
    ProxyConfig::Reality {
        name: "r".into(),
        host: "127.0.0.1".into(),
        port,
        uuid: UUID.into(),
        public_key: public_key.into(),
        server_name: "www.cloudflare.com".into(),
        short_id: short_id.map(str::to_owned),
    }
}

fn target() -> ProxyRequestTarget {
    ProxyRequestTarget {
        host: "upstream.test".into(),
        port: 80,
        tls: false,
        sni: None,
        verify_host: None,
        alpn: None,
    }
}

fn get(path: &str) -> HttpRequest {
    HttpRequest {
        method: "GET".into(),
        path: path.into(),
        headers: Vec::new(),
        body: None,
    }
}

async fn request(config: &ProxyConfig) -> Result<HttpResponse, HttpError> {
    run_proxied_request(config, &target(), &get("/"), &DialOptions::default()).await
}

/// What a REALITY server reads from a ClientHello.
struct Seen {
    server_name: String,
    session_id: Vec<u8>,
    auth_key: [u8; 32],
}

/// The ClientHello as a handshake message, left in the socket.
async fn peek_hello(tcp: &TcpStream) -> Vec<u8> {
    let mut buf = vec![0; 16 * 1024];
    loop {
        let n = tcp.peek(&mut buf).await.unwrap();
        if n >= 5 {
            let length = usize::from(u16::from_be_bytes([buf[3], buf[4]]));
            if n >= 5 + length {
                return buf[5..5 + length].to_vec();
            }
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

fn read_hello(hello: &[u8]) -> Seen {
    let u16_at = |at: usize| usize::from(u16::from_be_bytes([hello[at], hello[at + 1]]));
    let random = &hello[6..38];
    assert_eq!(hello[38], 32, "length of the session id");
    let mut at = 71 + 2 + u16_at(71);
    at += 1 + usize::from(hello[at]);
    at += 2;
    let (mut server_name, mut share) = (None, None);
    while at < hello.len() {
        let (kind, length) = (u16_at(at), u16_at(at + 2));
        let body = &hello[at + 4..at + 4 + length];
        match kind {
            0 => server_name = Some(String::from_utf8(body[5..].to_vec()).unwrap()),
            51 => {
                assert_eq!(body[..6], [0, 36, 0, 0x1d, 0, 32], "one X25519 key share");
                share = Some(body[6..].to_vec());
            }
            _ => {}
        }
        at += 4 + length;
    }

    let private = PrivateKey::from_private_key(&X25519, &SERVER_KEY).unwrap();
    let share = UnparsedPublicKey::new(&X25519, share.unwrap());
    let shared = agreement::agree(&private, share, (), |secret| Ok(secret.to_vec())).unwrap();
    let mut auth_key = [0; 32];
    Hkdf::<Sha256>::new(Some(&random[..20]), &shared)
        .expand(b"REALITY", &mut auth_key)
        .unwrap();
    let mut aad = hello.to_vec();
    aad[39..71].fill(0);
    let nonce: [u8; 12] = random[20..].try_into().unwrap();
    let session_id = Aes256Gcm::new(&auth_key.into())
        .decrypt(
            &Nonce::from(nonce),
            Payload {
                msg: &hello[39..71],
                aad: &aad,
            },
        )
        .expect("the seal opens");
    Seen {
        server_name: server_name.unwrap(),
        session_id,
        auth_key,
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Leaf {
    Stamped,
    /// Ed25519, with its own signature.
    Unstamped,
    Ecdsa,
}

/// Serves one connection: the handshake, one VLESS request, and an answer
/// that ends when the server hangs up, without a `close_notify`.
async fn serve(leaf: Leaf) -> (u16, oneshot::Receiver<(Seen, Vec<u8>)>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (send, seen) = oneshot::channel();
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let hello = read_hello(&peek_hello(&tcp).await);

        let algorithm = match leaf {
            Leaf::Ecdsa => &rcgen::PKCS_ECDSA_P256_SHA256,
            _ => &rcgen::PKCS_ED25519,
        };
        let key = rcgen::KeyPair::generate_for(algorithm).unwrap();
        let certificate = rcgen::CertificateParams::default().self_signed(&key).unwrap();
        let mut der = certificate.der().to_vec();
        if leaf == Leaf::Stamped {
            let tag = Hmac::<Sha512>::new_from_slice(&hello.auth_key)
                .unwrap()
                .chain_update(key.public_key_raw())
                .finalize()
                .into_bytes();
            let start = der.len() - 64;
            der[start..].copy_from_slice(&tag);
        }
        let private = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![CertificateDer::from(der)], private)
            .unwrap();
        let Ok(mut tls) = TlsAcceptor::from(Arc::new(config)).accept(tcp).await else {
            return;
        };

        let mut received = Vec::new();
        let mut buf = [0; 1024];
        while !received.ends_with(b"\r\n\r\n") {
            match tls.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(n) => received.extend_from_slice(&buf[..n]),
            }
        }
        tls.write_all(b"\0\0HTTP/1.1 200 OK\r\n\r\nthrough reality")
            .await
            .unwrap();
        tls.flush().await.unwrap();
        let _ = send.send((hello, received));
        // Dropped without `shutdown`: the client sees only the FIN.
    });
    (port, seen)
}

#[tokio::test]
async fn a_request_goes_through() {
    let (port, seen) = serve(Leaf::Stamped).await;
    let response = request(&config(port, &server_public(), Some("a1b2")))
        .await
        .unwrap_or_else(|error| panic!("{error:?}"));
    assert_eq!(response.status, 200);
    assert_eq!(&response.body.collect().await.unwrap()[..], b"through reality");

    let (hello, received) = seen.await.unwrap();
    assert_eq!(hello.server_name, "www.cloudflare.com");
    assert_eq!(hello.session_id[..4], [25, 4, 30, 0]);
    assert_eq!(hello.session_id[8..], [0xa1, 0xb2, 0, 0, 0, 0, 0, 0]);
    let stated = u32::from_be_bytes(hello.session_id[4..8].try_into().unwrap());
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    assert!(now.abs_diff(u64::from(stated)) < 30, "{stated} against {now}");

    let mut expected = vec![0];
    expected.extend((0..5u8).flat_map(|i| {
        let length = if i == 0 {
            4
        } else if i == 4 {
            6
        } else {
            2
        };
        vec![(i + 1) * 0x11; length]
    }));
    expected.extend_from_slice(b"\0\x01\0\x50\x02\x0dupstream.test");
    assert!(received.starts_with(&expected), "{received:02x?}");
}

async fn refusal(config: ProxyConfig) -> (String, String) {
    match request(&config).await {
        Err(HttpError::Dial { stage, message, .. }) => (stage.as_str().to_owned(), message),
        Err(other) => panic!("{other:?}"),
        Ok(response) => panic!("answered with {}", response.status),
    }
}

fn error(stage: &str, message: &str) -> (String, String) {
    (stage.to_owned(), message.to_owned())
}

#[tokio::test]
async fn a_server_without_the_tag_is_refused() {
    let (port, _seen) = serve(Leaf::Unstamped).await;
    assert_eq!(
        refusal(config(port, &server_public(), None)).await,
        error(
            "proxy-handshake",
            "REALITY: server HMAC-SHA512 over leaf pubkey did not match cert signatureValue"
        )
    );
    let (port, _seen) = serve(Leaf::Ecdsa).await;
    assert_eq!(
        refusal(config(port, &server_public(), None)).await,
        error(
            "proxy-handshake",
            "REALITY: leaf cert is not Ed25519 (REALITY servers always present an Ed25519 leaf)"
        )
    );
}

#[tokio::test]
async fn a_bad_configuration_is_refused_before_connecting() {
    // Nothing listens on port 1: a connect would fail in its own stage.
    for (public_key, short_id, message) in [
        ("!!!not-base64!!!", None, "REALITY: invalid base64 in pbk"),
        ("AAAA", None, "REALITY: server pubkey must be 32 bytes, got 3"),
        (
            &server_public()[..],
            Some("001122334455667788"),
            "REALITY: shortId hex must be 0..16 chars, got 18",
        ),
        (&server_public()[..], Some("abc"), "REALITY: invalid hex in sid"),
        (&server_public()[..], Some("zz"), "REALITY: invalid hex in sid"),
    ] {
        assert_eq!(refusal(config(1, public_key, short_id)).await, error("config", message));
    }
}

#[tokio::test]
async fn a_public_key_of_low_order_is_a_bad_configuration() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    assert_eq!(
        refusal(config(port, &"A".repeat(43), None)).await,
        error(
            "config",
            "REALITY: pbk failed X25519 derive — public key is invalid or off-curve"
        )
    );
}

#[tokio::test]
async fn a_server_that_hangs_up_fails_the_outer_tls() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await.unwrap();
        let _ = tcp.read(&mut [0; 4096]).await;
    });
    assert_eq!(
        refusal(config(port, &server_public(), None)).await,
        error("outer-tls", "REALITY outer tls handshake failed")
    );
}

/// `FLOWAY_REALITY_URI=vless://…&security=reality… FLOWAY_REALITY_TARGET=host:port`
#[tokio::test]
#[ignore = "needs an Xray server"]
async fn through_xray() {
    let config = parse_proxy_uri(&std::env::var("FLOWAY_REALITY_URI").unwrap()).unwrap();
    let address = std::env::var("FLOWAY_REALITY_TARGET").unwrap();
    let (host, port) = address.rsplit_once(':').unwrap();
    let target = ProxyRequestTarget {
        host: host.into(),
        port: port.parse().unwrap(),
        ..target()
    };
    // Many, for what differs between ClientHellos.
    for _ in 0..50 {
        let response = run_proxied_request(&config, &target, &get("/"), &DialOptions::default())
            .await
            .unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(response.status, 200);
        let body = response.body.collect().await.unwrap();
        assert!(!body.is_empty());
    }
}
