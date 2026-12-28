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
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use crate::boringssl::{self, ClaudeCodeStack, Handshake};
use crate::io::{BoxedIo, PrefixedIo};
use crate::socket::normalize_dial_host;

/// The TLS client a host is reached as. `Default` is rustls. The Claude Code
/// profiles are BoringSSL, the TLS library of Bun, set up as Claude Code's
/// own stacks set it up, so that the ClientHello is the native one in every
/// field and in its order (see `crate::boringssl`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TlsClientProfile {
    #[default]
    Default,
    /// Bun 1.5.0's `fetch`, which Claude Code 2.1.351 reaches
    /// `api.anthropic.com` with, ALPN `http/1.1`: JA4
    /// `t13d1713h1_5b57614c22b0_cede769a2fb3`. The
    /// `t13d1713h1_5b57614c22b0_7f527383e249` of issue 8842 is the same
    /// hello without the ML-DSA signature algorithms of later builds.
    /// <https://github.com/router-for-me/CLIProxyAPI/blob/d7cf8b619c3f817540e4b9ec5761bf1eec1cf7b2/internal/runtime/executor/helps/utls_client.go#L199-L273>
    /// <https://github.com/router-for-me/CLIProxyAPI/issues/8842>
    ClaudeCodeMessages,
    /// The ALPN-less stack of Claude Code, as captured from 2.1.332 (the
    /// newest capture of it): undici's suite order, Bun's groups and key
    /// shares, signature_algorithms without ML-DSA, and neither OCSP nor SCT
    /// requests: JA4 `t13d181000_5d04281c6031_25d8bb11352d`.
    /// <https://github.com/Wei-Shaw/sub2api/blob/02bf0d0/backend/internal/pkg/tlsfingerprint/claude_code_bun_profile.go>
    ClaudeCodeOAuth,
}

impl TlsClientProfile {
    /// The Claude Code profile of a host Claude Code reaches, or `Default`.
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

fn default_builder() -> rustls::ConfigBuilder<ClientConfig, rustls::WantsVerifier> {
    ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .expect("aws-lc-rs supports the default protocol versions")
}

/// The certificate check `options` asks for when it is not the Mozilla roots
/// for `host`: none with `insecure`, else the roots for `verify_host`.
fn custom_verifier(options: &TlsOptions, host: &str) -> io::Result<Option<Arc<dyn ServerCertVerifier>>> {
    if options.insecure {
        return Ok(Some(Arc::new(InsecureVerifier)));
    }
    let identity = options
        .verify_host
        .as_deref()
        .map(normalize_dial_host)
        .filter(|v| *v != host);
    match identity {
        Some(identity) => Ok(Some(Arc::new(IdentityVerifier {
            identity: server_name(identity)?,
        }))),
        None => Ok(None),
    }
}

/// The rustls config of a `Default` host.
fn client_config(options: &TlsOptions, verifier: Option<Arc<dyn ServerCertVerifier>>) -> Arc<ClientConfig> {
    let alpn: Vec<Vec<u8>> = options.alpn.iter().flatten().map(|p| p.as_bytes().to_vec()).collect();
    let Some(verifier) = verifier else {
        if alpn.is_empty() {
            // The common config is shared, and with it the sessions to resume.
            static DEFAULT: OnceLock<Arc<ClientConfig>> = OnceLock::new();
            return DEFAULT
                .get_or_init(|| Arc::new(default_builder().with_root_certificates(roots()).with_no_client_auth()))
                .clone();
        }
        let mut config = default_builder().with_root_certificates(roots()).with_no_client_auth();
        config.alpn_protocols = alpn;
        return Arc::new(config);
    };
    let mut config = default_builder()
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    config.alpn_protocols = alpn;
    Arc::new(config)
}

/// The BoringSSL handshake of a Claude Code profile.
fn claude_code_handshake(
    options: &TlsOptions,
    stack: ClaudeCodeStack,
    host: &str,
    name: ServerName<'static>,
    verifier: Option<Arc<dyn ServerCertVerifier>>,
) -> Handshake {
    let alpn = match stack {
        // Claude Code's ALPN-less stack offers none, whatever was asked.
        ClaudeCodeStack::Undici => Vec::new(),
        ClaudeCodeStack::BunFetch => match &options.alpn {
            Some(list) => list.iter().map(|p| p.as_bytes().to_vec()).collect(),
            None => vec![b"http/1.1".to_vec()],
        },
    };
    // Sessions are resumed only with a host checked the way it was then.
    let check = if options.insecure {
        "insecure".to_owned()
    } else {
        format!(
            "roots {}",
            options.verify_host.as_deref().map_or(host, normalize_dial_host)
        )
    };
    Handshake {
        stack,
        host: host.to_owned(),
        alpn,
        verifier: verifier.unwrap_or_else(|| webpki_verifier()),
        name,
        check,
    }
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
    let name = server_name(host)?;
    let verifier = custom_verifier(options, host)?;
    let transport: BoxedIo = Box::new(PrefixedIo::new(transport, options.prefix.clone()));
    if let Some(stack) = ClaudeCodeStack::of(options.profile) {
        let handshake = claude_code_handshake(options, stack, host, name, verifier);
        let (stream, alpn) = boringssl::connect(transport, handshake).await?;
        return Ok((hangup_ends(stream), alpn));
    }
    let config = client_config(options, verifier);
    let stream = TlsConnector::from(config).connect(name, transport).await?;
    let alpn = stream.get_ref().1.alpn_protocol().map(<[u8]>::to_vec);
    Ok((tls_stream(stream), alpn))
}

/// An established TLS connection. A peer that hangs up without a
/// `close_notify` ends the stream like one that sends it, as it does in
/// Node; whether a message was complete is for its own framing to say.
pub fn tls_stream<T: AsyncRead + AsyncWrite + Send + Unpin + 'static>(stream: TlsStream<T>) -> BoxedIo {
    hangup_ends(stream)
}

/// `stream`, read to its end when its peer hangs up without a `close_notify`.
fn hangup_ends<S: AsyncRead + AsyncWrite + Send + Unpin + 'static>(stream: S) -> BoxedIo {
    Box::new(HangupEnds(stream))
}

struct HangupEnds<S>(S);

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
