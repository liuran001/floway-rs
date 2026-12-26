//! Client TLS over an established stream: `startNodeTls`.
//!
//! Node's `tls.connect` trusts its bundled Mozilla CA list; `webpki-roots` is
//! the same list.

use std::io;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};

use bytes::Bytes;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{Resumption, WebPkiServerVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use crate::io::{BoxedIo, PrefixedIo};
use crate::socket::normalize_dial_host;

/// TLS client profile controlling cipher suite order, ALPN, and session
/// resumption so Anthropic first-party hosts see Node.js/OpenSSL-shaped
/// handshakes (including ALPN-free HTTP/1.1 for OAuth control-plane hosts).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TlsClientProfile {
    #[default]
    Default,
    /// Node.js/OpenSSL-ordered cipher suites with HTTP/1.1 ALPN and session
    /// resumption for `api.anthropic.com`.
    ClaudeCodeMessages,
    /// Node.js/OpenSSL-ordered cipher suites with ALPN omitted (matching
    /// Claude Code's OAuth control-plane HTTP/1.1 transport).
    ClaudeCodeOAuth,
}

impl TlsClientProfile {
    /// Automatically selects a first-party Claude TLS profile for known
    /// Anthropic/Claude hosts.
    pub fn for_host(host: &str) -> Self {
        let lower = host.trim_end_matches('.').to_ascii_lowercase();
        match lower.as_str() {
            "platform.claude.com" | "claude.ai" | "claude.com" => Self::ClaudeCodeOAuth,
            "api.anthropic.com" => Self::ClaudeCodeMessages,
            _ => Self::Default,
        }
    }
}

/// `TlsUpgradeOptions`.
#[derive(Clone, Debug, Default)]
pub struct TlsOptions {
    /// TLS peer identity: the SNI, and the certificate identity unless
    /// `verify_host` is set. IP literals send no SNI.
    pub host: String,
    pub verify_host: Option<String>,
    pub alpn: Option<Vec<String>>,
    /// Skip certificate verification.
    pub insecure: bool,
    /// Bytes written raw, ahead of the ClientHello.
    pub prefix: Option<Bytes>,
    /// ClientHello / resumption profile.
    pub profile: TlsClientProfile,
}

fn provider() -> Arc<CryptoProvider> {
    static PROVIDER: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
        .clone()
}

/// Node.js (OpenSSL 3.x) cipher suite ordering over `aws-lc-rs`: TLS 1.3
/// AES-256 -> ChaCha20 -> AES-128 followed by ECDHE TLS 1.2 suites.
fn node_openssl_provider() -> Arc<CryptoProvider> {
    static PROVIDER: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| {
            use rustls::crypto::aws_lc_rs::cipher_suite as cs;
            let mut p = rustls::crypto::aws_lc_rs::default_provider();
            p.cipher_suites = vec![
                cs::TLS13_AES_256_GCM_SHA384,
                cs::TLS13_CHACHA20_POLY1305_SHA256,
                cs::TLS13_AES_128_GCM_SHA256,
                cs::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
                cs::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384,
                cs::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
                cs::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
                cs::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
                cs::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
            ];
            Arc::new(p)
        })
        .clone()
}

fn provider_for(profile: TlsClientProfile) -> Arc<CryptoProvider> {
    match profile {
        TlsClientProfile::Default => provider(),
        TlsClientProfile::ClaudeCodeMessages | TlsClientProfile::ClaudeCodeOAuth => node_openssl_provider(),
    }
}

fn roots() -> Arc<RootCertStore> {
    static ROOTS: OnceLock<Arc<RootCertStore>> = OnceLock::new();
    ROOTS
        .get_or_init(|| {
            Arc::new(RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            })
        })
        .clone()
}

fn webpki_verifier() -> Arc<WebPkiServerVerifier> {
    static VERIFIER: OnceLock<Arc<WebPkiServerVerifier>> = OnceLock::new();
    VERIFIER
        .get_or_init(|| {
            WebPkiServerVerifier::builder_with_provider(roots(), provider())
                .build()
                .expect("the bundled Mozilla roots build a verifier")
        })
        .clone()
}

/// Checks the chain against the Mozilla roots, but for a fixed identity
/// rather than the SNI name (`checkServerIdentity(verifyHost, …)`).
#[derive(Debug)]
struct IdentityVerifier {
    identity: ServerName<'static>,
}

impl ServerCertVerifier for IdentityVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        webpki_verifier().verify_server_cert(end_entity, intermediates, &self.identity, ocsp_response, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        webpki_verifier().verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        webpki_verifier().verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        webpki_verifier().supported_verify_schemes()
    }
}

/// Accepts any certificate (`rejectUnauthorized: false`); handshake
/// signatures are still checked so the session keys belong to the peer that
/// sent the certificate.
#[derive(Debug)]
struct InsecureVerifier;

impl ServerCertVerifier for InsecureVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &provider().signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &provider().signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        provider().signature_verification_algorithms.supported_schemes()
    }
}

fn base_builder(profile: TlsClientProfile) -> rustls::ConfigBuilder<ClientConfig, rustls::WantsVerifier> {
    ClientConfig::builder_with_provider(provider_for(profile))
        .with_safe_default_protocol_versions()
        .expect("aws-lc-rs supports the default protocol versions")
}

fn client_config(options: &TlsOptions, host: &str) -> io::Result<Arc<ClientConfig>> {
    let profile = options.profile;
    let alpn: Vec<Vec<u8>> = match profile {
        // Claude Code's OAuth HTTP/1.1 transport intentionally omits ALPN.
        TlsClientProfile::ClaudeCodeOAuth => Vec::new(),
        TlsClientProfile::ClaudeCodeMessages => match &options.alpn {
            Some(list) => list.iter().map(|p| p.as_bytes().to_vec()).collect(),
            None => vec![b"http/1.1".to_vec()],
        },
        TlsClientProfile::Default => options.alpn.iter().flatten().map(|p| p.as_bytes().to_vec()).collect(),
    };
    let identity = options
        .verify_host
        .as_deref()
        .map(normalize_dial_host)
        .filter(|v| *v != host);

    // Cached common configs share TLS session resumption memory per profile.
    if !options.insecure && identity.is_none() {
        if profile == TlsClientProfile::Default && alpn.is_empty() {
            static DEFAULT: OnceLock<Arc<ClientConfig>> = OnceLock::new();
            return Ok(DEFAULT
                .get_or_init(|| {
                    Arc::new(
                        base_builder(TlsClientProfile::Default)
                            .with_root_certificates(roots())
                            .with_no_client_auth(),
                    )
                })
                .clone());
        }
        if profile == TlsClientProfile::ClaudeCodeMessages && alpn.as_slice() == [b"http/1.1".to_vec()] {
            static CC_MESSAGES: OnceLock<Arc<ClientConfig>> = OnceLock::new();
            return Ok(CC_MESSAGES
                .get_or_init(|| {
                    let mut cfg = base_builder(TlsClientProfile::ClaudeCodeMessages)
                        .with_root_certificates(roots())
                        .with_no_client_auth();
                    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
                    cfg.resumption = Resumption::in_memory_sessions(256);
                    Arc::new(cfg)
                })
                .clone());
        }
        if profile == TlsClientProfile::ClaudeCodeOAuth {
            static CC_OAUTH: OnceLock<Arc<ClientConfig>> = OnceLock::new();
            return Ok(CC_OAUTH
                .get_or_init(|| {
                    let mut cfg = base_builder(TlsClientProfile::ClaudeCodeOAuth)
                        .with_root_certificates(roots())
                        .with_no_client_auth();
                    cfg.alpn_protocols = Vec::new();
                    cfg.resumption = Resumption::in_memory_sessions(64);
                    Arc::new(cfg)
                })
                .clone());
        }
    }

    let mut config = if options.insecure {
        base_builder(profile)
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(InsecureVerifier))
            .with_no_client_auth()
    } else if let Some(identity) = identity {
        let identity = server_name(identity)?;
        base_builder(profile)
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(IdentityVerifier { identity }))
            .with_no_client_auth()
    } else {
        base_builder(profile)
            .with_root_certificates(roots())
            .with_no_client_auth()
    };
    config.alpn_protocols = alpn;
    if profile != TlsClientProfile::Default {
        config.resumption = Resumption::in_memory_sessions(128);
    }
    Ok(Arc::new(config))
}

fn server_name(host: &str) -> io::Result<ServerName<'static>> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(ServerName::IpAddress(ip.into()));
    }
    ServerName::try_from(host.to_owned()).map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
}

/// Run a TLS client handshake over `transport`. The negotiated ALPN protocol
/// is returned beside the stream.
pub async fn start_tls(transport: BoxedIo, options: &TlsOptions) -> io::Result<(BoxedIo, Option<Vec<u8>>)> {
    let host = normalize_dial_host(&options.host);
    let config = client_config(options, host)?;
    let name = server_name(host)?;
    let transport = PrefixedIo::new(transport, options.prefix.clone());
    let stream = TlsConnector::from(config).connect(name, transport).await?;
    let alpn = stream.get_ref().1.alpn_protocol().map(<[u8]>::to_vec);
    Ok((tls_stream(stream), alpn))
}

/// An established TLS connection. A peer that hangs up without a
/// `close_notify` ends the stream like one that sends it, as it does in
/// Node; whether a message was complete is for its own framing to say.
pub fn tls_stream<T: AsyncRead + AsyncWrite + Send + Unpin + 'static>(stream: TlsStream<T>) -> BoxedIo {
    Box::new(HangupEnds(stream))
}

struct HangupEnds<T>(TlsStream<T>);

impl<T: AsyncRead + AsyncWrite + Unpin> AsyncRead for HangupEnds<T> {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        match Pin::new(&mut self.get_mut().0).poll_read(cx, buf) {
            Poll::Ready(Err(error)) if error.kind() == io::ErrorKind::UnexpectedEof => Poll::Ready(Ok(())),
            polled => polled,
        }
    }
}

impl<T: AsyncRead + AsyncWrite + Unpin> AsyncWrite for HangupEnds<T> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().0).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().0).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.0.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_shutdown(cx)
    }
}
