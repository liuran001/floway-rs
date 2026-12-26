//! TCP dialing and TLS against a local server with a self-signed
//! certificate: verification must refuse it unless `insecure` is set.

use std::sync::Arc;

use floway_http::{HttpRequest, TlsOptions, connect_tcp, fetch_on_stream, start_tls};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

async fn tls_server() -> u16 {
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
    let acceptor = TlsAcceptor::from(Arc::new(config));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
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
            });
        }
    });
    port
}

fn get() -> HttpRequest {
    HttpRequest {
        method: "GET".into(),
        path: "/".into(),
        headers: vec![("Host".into(), "localhost".into())],
        body: None,
    }
}

#[tokio::test]
async fn self_signed_certificate_is_refused_by_default() {
    let port = tls_server().await;
    let tcp = connect_tcp("127.0.0.1", port).await.unwrap();
    let options = TlsOptions {
        host: "localhost".into(),
        ..TlsOptions::default()
    };
    let error = start_tls(Box::new(tcp), &options)
        .await
        .err()
        .expect("an untrusted certificate must fail");
    assert!(error.to_string().contains("UnknownIssuer"), "{error}");
}

#[tokio::test]
async fn identity_override_still_verifies_the_chain() {
    let port = tls_server().await;
    let tcp = connect_tcp("127.0.0.1", port).await.unwrap();
    let options = TlsOptions {
        host: "localhost".into(),
        verify_host: Some("example.com".into()),
        ..TlsOptions::default()
    };
    let error = start_tls(Box::new(tcp), &options)
        .await
        .err()
        .expect("an untrusted certificate must fail");
    assert!(error.to_string().contains("UnknownIssuer"), "{error}");
}

#[tokio::test]
async fn insecure_accepts_and_carries_a_request() {
    let port = tls_server().await;
    // `localhost` may resolve to ::1 first; the server listens on IPv4 only,
    // so this also exercises falling through to the next address.
    let tcp = connect_tcp("localhost", port).await.unwrap();
    let options = TlsOptions {
        host: "localhost".into(),
        insecure: true,
        ..TlsOptions::default()
    };
    let (tls, alpn) = start_tls(Box::new(tcp), &options).await.unwrap();
    assert_eq!(alpn, None, "no ALPN offered, none negotiated");
    let response = fetch_on_stream(tls, &get(), None).await.unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(&response.body.collect().await.unwrap()[..], b"ok");
}

/// Node ends a TLS socket whose peer hangs up without a `close_notify`.
#[tokio::test]
async fn a_hangup_without_close_notify_ends_the_body() {
    let port = tls_server().await;
    let tcp = connect_tcp("127.0.0.1", port).await.unwrap();
    let options = TlsOptions {
        host: "localhost".into(),
        insecure: true,
        ..TlsOptions::default()
    };
    let (tls, _) = start_tls(Box::new(tcp), &options).await.unwrap();
    let request = HttpRequest {
        path: "/until-hangup".into(),
        ..get()
    };
    let response = fetch_on_stream(tls, &request, None).await.unwrap();
    assert_eq!(&response.body.collect().await.unwrap()[..], b"ok");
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
    use floway_http::TlsClientProfile;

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
