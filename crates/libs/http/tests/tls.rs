//! TCP dialing and TLS against a local server with a self-signed
//! certificate: verification must refuse it unless `insecure` is set.

use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use floway_http::{HttpRequest, TlsClientProfile, TlsOptions, connect_tcp, fetch_on_stream, start_tls};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;

/// A rustls server for `localhost` with a self-signed certificate; it keeps
/// the sessions it hands out, and sends two TLS 1.3 tickets a handshake.
fn acceptor() -> TlsAcceptor {
    let key = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let cert = CertificateDer::from(key.cert.der().to_vec());
    let private = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.signing_key.serialize_der()));
    let mut config =
        rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert], private)
            .unwrap();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    TlsAcceptor::from(Arc::new(config))
}

/// Answers one request: `ok` with a length, or for `/until-hangup` without
/// one and then a hangup with no `close_notify`.
async fn answer<S: AsyncRead + AsyncWrite + Unpin>(mut tls: tokio_rustls::server::TlsStream<S>) {
    let mut seen = Vec::new();
    let mut buf = [0u8; 1024];
    while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
        match tls.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => seen.extend_from_slice(&buf[..n]),
        }
    }
    if seen.starts_with(b"GET /until-hangup") {
        let _ = tls.write_all(b"HTTP/1.1 200 OK\r\n\r\nok").await;
        let _ = tls.flush().await;
        return;
    }
    let _ = tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").await;
    let _ = tls.shutdown().await;
}

async fn tls_server() -> u16 {
    let acceptor = acceptor();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                if let Ok(tls) = acceptor.accept(tcp).await {
                    answer(tls).await;
                }
            });
        }
    });
    port
}

/// [`tls_server`], keeping the ClientHello of each connection.
async fn recording_tls_server() -> (u16, Arc<Mutex<Vec<Hello>>>) {
    let acceptor = acceptor();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let hellos = Arc::new(Mutex::new(Vec::new()));
    let kept = hellos.clone();
    tokio::spawn(async move {
        loop {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let mut header = [0u8; 5];
            tcp.read_exact(&mut header).await.unwrap();
            let mut record = vec![0u8; u16::from_be_bytes([header[3], header[4]]) as usize];
            tcp.read_exact(&mut record).await.unwrap();
            kept.lock().unwrap().push(parse_hello(&record));
            let replayed = Replay {
                head: [&header[..], &record].concat(),
                inner: tcp,
            };
            if let Ok(tls) = acceptor.accept(replayed).await {
                answer(tls).await;
            }
        }
    });
    (port, hellos)
}

/// A stream that reads `head` before what `inner` reads.
struct Replay {
    head: Vec<u8>,
    inner: TcpStream,
}

impl AsyncRead for Replay {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        if self.head.is_empty() {
            return Pin::new(&mut self.inner).poll_read(cx, buf);
        }
        let n = self.head.len().min(buf.remaining());
        buf.put_slice(&self.head[..n]);
        self.head.drain(..n);
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Replay {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

fn get() -> HttpRequest {
    HttpRequest {
        method: "GET".into(),
        path: "/".into(),
        headers: vec![("Host".into(), "localhost".into())],
        body: None,
    }
}

/// rustls for every other host, BoringSSL for the hosts of Claude Code: the
/// certificate is checked the same way by each.
const PROFILES: [TlsClientProfile; 3] = [
    TlsClientProfile::Default,
    TlsClientProfile::ClaudeCodeMessages,
    TlsClientProfile::ClaudeCodeOAuth,
];

#[tokio::test]
async fn self_signed_certificate_is_refused_by_default() {
    let port = tls_server().await;
    for profile in PROFILES {
        let tcp = connect_tcp("127.0.0.1", port).await.unwrap();
        let options = TlsOptions {
            host: "localhost".into(),
            profile,
            ..TlsOptions::default()
        };
        let error = start_tls(Box::new(tcp), &options)
            .await
            .err()
            .expect("an untrusted certificate must fail");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{profile:?}");
        assert_eq!(
            error.to_string(),
            "invalid peer certificate: UnknownIssuer",
            "{profile:?}"
        );
    }
}

#[tokio::test]
async fn identity_override_still_verifies_the_chain() {
    let port = tls_server().await;
    for profile in PROFILES {
        let tcp = connect_tcp("127.0.0.1", port).await.unwrap();
        let options = TlsOptions {
            host: "localhost".into(),
            verify_host: Some("example.com".into()),
            profile,
            ..TlsOptions::default()
        };
        let error = start_tls(Box::new(tcp), &options)
            .await
            .err()
            .expect("an untrusted certificate must fail");
        assert!(error.to_string().contains("UnknownIssuer"), "{profile:?}: {error}");
    }
}

#[tokio::test]
async fn insecure_accepts_and_carries_a_request() {
    let port = tls_server().await;
    for (profile, offered) in [
        (TlsClientProfile::Default, None),
        // Bun's fetch offers http/1.1 unasked.
        (TlsClientProfile::ClaudeCodeMessages, Some(&b"http/1.1"[..])),
        (TlsClientProfile::ClaudeCodeOAuth, None),
    ] {
        // `localhost` may resolve to ::1 first; the server listens on IPv4
        // only, so this also exercises falling through to the next address.
        let tcp = connect_tcp("localhost", port).await.unwrap();
        let options = TlsOptions {
            host: "localhost".into(),
            insecure: true,
            profile,
            ..TlsOptions::default()
        };
        let (tls, alpn) = start_tls(Box::new(tcp), &options).await.unwrap();
        assert_eq!(alpn.as_deref(), offered, "{profile:?}");
        let response = fetch_on_stream(tls, &get(), None).await.unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(&response.body.collect().await.unwrap()[..], b"ok");
    }
}

/// Node ends a TLS socket whose peer hangs up without a `close_notify`.
#[tokio::test]
async fn a_hangup_without_close_notify_ends_the_body() {
    let port = tls_server().await;
    for profile in PROFILES {
        let tcp = connect_tcp("127.0.0.1", port).await.unwrap();
        let options = TlsOptions {
            host: "localhost".into(),
            insecure: true,
            profile,
            ..TlsOptions::default()
        };
        let (tls, _) = start_tls(Box::new(tcp), &options).await.unwrap();
        let request = HttpRequest {
            path: "/until-hangup".into(),
            ..get()
        };
        let response = fetch_on_stream(tls, &request, None).await.unwrap();
        assert_eq!(&response.body.collect().await.unwrap()[..], b"ok", "{profile:?}");
    }
}

#[tokio::test]
async fn alpn_is_offered_when_asked() {
    let port = tls_server().await;
    let tcp = connect_tcp("127.0.0.1", port).await.unwrap();
    let options = TlsOptions {
        host: "127.0.0.1".into(),
        insecure: true,
        alpn: Some(vec!["http/1.1".into()]),
        ..TlsOptions::default()
    };
    let (_, alpn) = start_tls(Box::new(tcp), &options).await.unwrap();
    assert_eq!(alpn.as_deref(), Some(&b"http/1.1"[..]));
}

#[tokio::test]
async fn claude_code_tls_profiles_select_alpn_and_handshakes() {
    assert_eq!(
        TlsClientProfile::for_host("api.anthropic.com"),
        TlsClientProfile::ClaudeCodeMessages
    );
    assert_eq!(
        TlsClientProfile::for_host("platform.claude.com"),
        TlsClientProfile::ClaudeCodeOAuth
    );
    assert_eq!(
        TlsClientProfile::for_host("claude.ai"),
        TlsClientProfile::ClaudeCodeOAuth
    );
    assert_eq!(TlsClientProfile::for_host("example.com"), TlsClientProfile::Default);

    let port = tls_server().await;
    // OAuth profile omits ALPN even if caller passed one.
    let tcp = connect_tcp("127.0.0.1", port).await.unwrap();
    let oauth_opts = TlsOptions {
        host: "127.0.0.1".into(),
        insecure: true,
        alpn: Some(vec!["http/1.1".into()]),
        profile: TlsClientProfile::ClaudeCodeOAuth,
        ..TlsOptions::default()
    };
    let (_, oauth_alpn) = start_tls(Box::new(tcp), &oauth_opts).await.unwrap();
    assert_eq!(oauth_alpn, None);

    // Messages profile defaults to http/1.1 ALPN.
    let tcp2 = connect_tcp("127.0.0.1", port).await.unwrap();
    let msg_opts = TlsOptions {
        host: "127.0.0.1".into(),
        insecure: true,
        profile: TlsClientProfile::ClaudeCodeMessages,
        ..TlsOptions::default()
    };
    let (_, msg_alpn) = start_tls(Box::new(tcp2), &msg_opts).await.unwrap();
    assert_eq!(msg_alpn.as_deref(), Some(&b"http/1.1"[..]));
}

#[tokio::test]
async fn bracketed_host_is_normalized() {
    // `[127.0.0.1]` normalizes to the bare literal before resolution.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let tcp = connect_tcp("[127.0.0.1]", port).await.unwrap();
    assert_eq!(tcp.peer_addr().unwrap().port(), port);
}

/// Mozilla roots and SNI against a public host. Needs the network.
#[tokio::test]
#[ignore = "needs the network"]
async fn public_https_roundtrip() {
    let tcp = connect_tcp("example.com", 443).await.unwrap();
    let options = TlsOptions {
        host: "example.com".into(),
        ..TlsOptions::default()
    };
    let (tls, _) = start_tls(Box::new(tcp), &options).await.unwrap();
    let request = HttpRequest {
        method: "GET".into(),
        path: "/".into(),
        headers: vec![
            ("Host".into(), "example.com".into()),
            ("accept-encoding".into(), "gzip, br, zstd".into()),
        ],
        body: None,
    };
    let response = fetch_on_stream(tls, &request, None).await.unwrap();
    assert_eq!(response.status, 200);
    assert!(response.headers.get(http::header::CONTENT_ENCODING).is_none());
    let body = response.body.collect().await.unwrap();
    assert!(String::from_utf8_lossy(&body).contains("Example Domain"));
}

/// A ClientHello's fields as they went out.
#[derive(Debug, Default)]
struct Hello {
    suites: Vec<u16>,
    /// In wire order, which rustls shuffles on every connection.
    extensions: Vec<u16>,
    sni: Option<String>,
    groups: Vec<u16>,
    point_formats: Vec<u8>,
    signature_schemes: Vec<u16>,
    alpn: Vec<String>,
    versions: Vec<u16>,
    psk_modes: Vec<u8>,
    key_shares: Vec<(u16, usize)>,
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> &'a [u8] {
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        head
    }

    fn u8(&mut self) -> u8 {
        self.take(1)[0]
    }

    fn u16(&mut self) -> u16 {
        u16::from_be_bytes(self.take(2).try_into().unwrap())
    }

    fn vec8(&mut self) -> Reader<'a> {
        let n = self.u8() as usize;
        Reader(self.take(n))
    }

    fn vec16(&mut self) -> Reader<'a> {
        let n = self.u16() as usize;
        Reader(self.take(n))
    }

    fn u16s(mut self) -> Vec<u16> {
        let mut all = Vec::new();
        while !self.0.is_empty() {
            all.push(self.u16());
        }
        all
    }
}

fn parse_hello(handshake: &[u8]) -> Hello {
    let mut r = Reader(handshake);
    assert_eq!(r.u8(), 1, "a ClientHello");
    let length = r.take(3);
    assert_eq!(
        usize::from_be_bytes([0, 0, 0, 0, 0, length[0], length[1], length[2]]),
        r.0.len()
    );
    assert_eq!(r.u16(), 0x0303, "legacy_version");
    r.take(32);
    r.vec8();
    let mut hello = Hello {
        suites: r.vec16().u16s(),
        ..Hello::default()
    };
    assert_eq!(r.vec8().0, [0], "compression");
    let mut extensions = r.vec16();
    assert!(r.0.is_empty());
    while !extensions.0.is_empty() {
        let kind = extensions.u16();
        let mut data = extensions.vec16();
        hello.extensions.push(kind);
        match kind {
            0x0000 => {
                let mut list = data.vec16();
                assert_eq!(list.u8(), 0, "host_name");
                hello.sni = Some(String::from_utf8(list.vec16().0.to_vec()).unwrap());
            }
            0x000a => hello.groups = data.vec16().u16s(),
            0x000b => hello.point_formats = data.vec8().0.to_vec(),
            0x000d => hello.signature_schemes = data.vec16().u16s(),
            0x0010 => {
                let mut list = data.vec16();
                while !list.0.is_empty() {
                    hello.alpn.push(String::from_utf8(list.vec8().0.to_vec()).unwrap());
                }
            }
            0x002b => hello.versions = data.vec8().u16s(),
            0x002d => hello.psk_modes = data.vec8().0.to_vec(),
            0x0033 => {
                let mut list = data.vec16();
                while !list.0.is_empty() {
                    let group = list.u16();
                    hello.key_shares.push((group, list.vec16().0.len()));
                }
            }
            _ => {}
        }
    }
    hello
}

/// The ClientHello `start_tls` writes for `options`, read off a pipe whose
/// far end then hangs up.
async fn client_hello(options: TlsOptions) -> Hello {
    let (client, mut server) = tokio::io::duplex(1 << 16);
    let handshake = tokio::spawn(async move { start_tls(Box::new(client), &options).await.map(|_| ()) });
    let mut header = [0u8; 5];
    server.read_exact(&mut header).await.unwrap();
    assert_eq!(header[0], 0x16, "a handshake record");
    let mut record = vec![0u8; u16::from_be_bytes([header[3], header[4]]) as usize];
    server.read_exact(&mut record).await.unwrap();
    drop(server);
    assert!(handshake.await.unwrap().is_err());
    parse_hello(&record)
}

/// The JA4 of `hello` over TCP; it has no GREASE values to leave out.
/// <https://github.com/FoxIO-LLC/ja4/blob/main/technical_details/JA4.md>
fn ja4(hello: &Hello) -> String {
    use sha2::{Digest, Sha256};

    let truncated_hash = |text: String| -> String {
        Sha256::digest(text.as_bytes())
            .iter()
            .take(6)
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    let hex = |value: &u16| format!("{value:04x}");
    let version = match hello.versions.first() {
        Some(0x0304) => "13",
        Some(0x0303) => "12",
        _ => "00",
    };
    let sni = if hello.sni.is_some() { "d" } else { "i" };
    let alpn = hello.alpn.first().map_or("00".to_owned(), |p| {
        format!("{}{}", p.chars().next().unwrap(), p.chars().last().unwrap())
    });
    let mut suites: Vec<String> = hello.suites.iter().map(hex).collect();
    suites.sort();
    let mut extensions: Vec<String> = hello
        .extensions
        .iter()
        .filter(|e| **e != 0x0000 && **e != 0x0010)
        .map(hex)
        .collect();
    extensions.sort();
    let signatures: Vec<String> = hello.signature_schemes.iter().map(hex).collect();
    format!(
        "t{version}{sni}{:02}{:02}{alpn}_{}_{}",
        hello.suites.len(),
        hello.extensions.len(),
        truncated_hash(suites.join(",")),
        truncated_hash(format!("{}_{}", extensions.join(","), signatures.join(","))),
    )
}

/// Claude Code 2.1.351 on Bun 1.5.0 (BoringSSL), reaching `api.anthropic.com`.
/// <https://github.com/router-for-me/CLIProxyAPI/blob/d7cf8b619c3f817540e4b9ec5761bf1eec1cf7b2/internal/runtime/executor/helps/utls_client.go#L199-L273>
const BUN_SUITES: [u16; 17] = [
    0x1301, 0x1302, 0x1303, 0xc02b, 0xc02f, 0xc02c, 0xc030, 0xcca9, 0xcca8, 0xc009, 0xc013, 0xc00a, 0xc014, 0x009c,
    0x009d, 0x002f, 0x0035,
];
/// Without pre_shared_key, which only a resumption sends, last.
const BUN_EXTENSIONS: [u16; 13] = [
    0x0000, 0x0017, 0xff01, 0x000a, 0x000b, 0x0023, 0x0010, 0x0005, 0x000d, 0x0012, 0x0033, 0x002d, 0x002b,
];
const BUN_SIGNATURE_SCHEMES: [u16; 14] = [
    0x0905, 0x0906, 0x0904, 0x0403, 0x0804, 0x0401, 0x0503, 0x0805, 0x0501, 0x0806, 0x0601, 0x0807, 0x0603, 0x0201,
];
/// Claude Code 2.1.332's undici stack, the newest capture of it.
/// <https://github.com/Wei-Shaw/sub2api/blob/02bf0d0/backend/internal/pkg/tlsfingerprint/claude_code_bun_profile.go>
const UNDICI_SUITES: [u16; 18] = [
    0x1301, 0x1302, 0x1303, 0xc02f, 0xc02b, 0xc030, 0xc02c, 0xc027, 0xcca9, 0xcca8, 0xc009, 0xc013, 0xc00a, 0xc014,
    0x009c, 0x009d, 0x002f, 0x0035,
];
const UNDICI_EXTENSIONS: [u16; 10] = [
    0x0000, 0x0017, 0xff01, 0x000a, 0x000b, 0x0023, 0x000d, 0x0033, 0x002d, 0x002b,
];
const UNDICI_SIGNATURE_SCHEMES: [u16; 11] = [
    0x0403, 0x0804, 0x0401, 0x0503, 0x0805, 0x0501, 0x0806, 0x0601, 0x0807, 0x0603, 0x0201,
];
const GROUPS: [u16; 4] = [0x11ec, 0x001d, 0x0017, 0x0018];

/// The hello Floway sends `api.anthropic.com` is Bun's in every field and in
/// BoringSSL's extension order, the same on every connection. The TLS 1.3
/// suites come in this order on hardware with AES instructions, as in Bun.
#[tokio::test]
async fn the_messages_hello_is_buns() {
    let options = || TlsOptions {
        host: "api.anthropic.com".into(),
        profile: TlsClientProfile::ClaudeCodeMessages,
        ..TlsOptions::default()
    };
    let hello = client_hello(options()).await;
    assert_eq!(hello.sni.as_deref(), Some("api.anthropic.com"));
    assert_eq!(hello.suites, BUN_SUITES);
    assert_eq!(hello.extensions, BUN_EXTENSIONS);
    assert_eq!(hello.groups, GROUPS);
    assert_eq!(hello.key_shares, [(0x11ec, 1216), (0x001d, 32)]);
    assert_eq!(hello.signature_schemes, BUN_SIGNATURE_SCHEMES);
    assert_eq!(hello.alpn, ["http/1.1"]);
    assert_eq!(hello.versions, [0x0304, 0x0303]);
    assert_eq!(hello.psk_modes, [1]);
    assert_eq!(hello.point_formats, [0]);
    assert_eq!(ja4(&hello), "t13d1713h1_5b57614c22b0_cede769a2fb3");
    assert_eq!(client_hello(options()).await.extensions, BUN_EXTENSIONS);
}

/// The hello Floway sends Claude's OAuth hosts is the ALPN-less stack's:
/// undici's suites, no ALPN whatever was asked, no OCSP or SCT request, and
/// signature_algorithms without ML-DSA.
#[tokio::test]
async fn the_oauth_hello_is_the_alpn_less_stacks() {
    let hello = client_hello(TlsOptions {
        host: "platform.claude.com".into(),
        alpn: Some(vec!["http/1.1".into()]),
        profile: TlsClientProfile::ClaudeCodeOAuth,
        ..TlsOptions::default()
    })
    .await;
    assert_eq!(hello.sni.as_deref(), Some("platform.claude.com"));
    assert_eq!(hello.suites, UNDICI_SUITES);
    assert_eq!(hello.extensions, UNDICI_EXTENSIONS);
    assert_eq!(hello.groups, GROUPS);
    assert_eq!(hello.key_shares, [(0x11ec, 1216), (0x001d, 32)]);
    assert_eq!(hello.signature_schemes, UNDICI_SIGNATURE_SCHEMES);
    assert!(hello.alpn.is_empty());
    assert_eq!(hello.versions, [0x0304, 0x0303]);
    assert_eq!(hello.psk_modes, [1]);
    assert_eq!(hello.point_formats, [0]);
    assert_eq!(ja4(&hello), "t13d181000_5d04281c6031_25d8bb11352d");
}

/// Every other host keeps the rustls hello: the SCSV, and neither
/// renegotiation_info nor an SCT request.
#[tokio::test]
async fn other_hosts_keep_the_rustls_hello() {
    let hello = client_hello(TlsOptions {
        host: "example.com".into(),
        ..TlsOptions::default()
    })
    .await;
    assert_eq!(hello.sni.as_deref(), Some("example.com"));
    assert!(hello.suites.contains(&0x00ff));
    assert!(!hello.extensions.contains(&0xff01));
    assert!(!hello.extensions.contains(&0x0012));
}

/// A Claude Code stack resumes a session as Bun does: the native extensions
/// in their order, then pre_shared_key, with both key shares still sent.
#[tokio::test]
async fn claude_code_sessions_resume_with_the_pre_shared_key_last() {
    let (port, hellos) = recording_tls_server().await;
    let options = TlsOptions {
        // Sessions are kept by host for the whole process: a name of its own
        // keeps those of the other tests out.
        host: "resumption.localhost".into(),
        insecure: true,
        profile: TlsClientProfile::ClaudeCodeMessages,
        ..TlsOptions::default()
    };
    for _ in 0..2 {
        let tcp = connect_tcp("127.0.0.1", port).await.unwrap();
        let (tls, _) = start_tls(Box::new(tcp), &options).await.unwrap();
        // Reading the answer reads the session tickets ahead of it.
        let response = fetch_on_stream(tls, &get(), None).await.unwrap();
        response.body.collect().await.unwrap();
    }
    let hellos = hellos.lock().unwrap();
    assert_eq!(hellos[0].extensions, BUN_EXTENSIONS);
    assert_eq!(hellos[1].extensions, [&BUN_EXTENSIONS[..], &[0x0029]].concat());
    assert_eq!(hellos[1].key_shares, [(0x11ec, 1216), (0x001d, 32)]);
}
