//! TLS to the hosts Claude Code reaches, over BoringSSL, the library Bun
//! links. Each connection is set up the way one of Claude Code's two stacks
//! sets up its own, so the ClientHello on the wire matches theirs field for
//! field and in their order. That includes what only BoringSSL sends:
//! BoringSSL's fixed extension order, renegotiation_info in place of the SCSV,
//! the signed_certificate_timestamp request, the CBC and static-RSA suites,
//! and, because the first group is post-quantum, a key share for both
//! X25519MLKEM768 and X25519.
//!
//! - Bun 1.5.0's `fetch`, which Claude Code 2.1.351 uses to reach
//!   `api.anthropic.com`:
//!   <https://github.com/router-for-me/CLIProxyAPI/blob/d7cf8b619c3f817540e4b9ec5761bf1eec1cf7b2/internal/runtime/executor/helps/utls_client.go#L199-L273>
//! - the ALPN-less stack of the 2.1.332 capture, for Claude's OAuth hosts:
//!   <https://github.com/Wei-Shaw/sub2api/blob/02bf0d0/backend/internal/pkg/tlsfingerprint/claude_code_bun_profile.go>
//!
//! Certificates are checked from BoringSSL's custom verify callback, by the
//! same verifiers every other host goes through (`crate::tls`). BoringSSL
//! then checks the handshake signature against the leaf they accepted.
//! Sessions are resumed through tokio-boring's cache, which keeps up to eight
//! a peer and uses each TLS 1.3 ticket once.

use std::io;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use boring::error::ErrorStack;
use boring::ssl::{
    SslAlert, SslConnector, SslMethod, SslRef, SslSignatureAlgorithm, SslVerifyError, SslVerifyMode, SslVersion,
};
use rustls::client::danger::ServerCertVerifier;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{AlertDescription, CertificateError, OtherError};
use tokio_boring::client::{AsTarget, Connector, Target};

use crate::io::BoxedIo;
use crate::tls::TlsClientProfile;

/// The TLS stacks of Claude Code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeCodeStack {
    /// Bun's `fetch`, for [`TlsClientProfile::ClaudeCodeMessages`].
    BunFetch,
    /// The ALPN-less stack, for [`TlsClientProfile::ClaudeCodeOAuth`].
    Undici,
}

impl ClaudeCodeStack {
    pub(crate) fn of(profile: TlsClientProfile) -> Option<Self> {
        match profile {
            TlsClientProfile::Default => None,
            TlsClientProfile::ClaudeCodeMessages => Some(Self::BunFetch),
            TlsClientProfile::ClaudeCodeOAuth => Some(Self::Undici),
        }
    }

    fn spec(self) -> &'static StackSpec {
        match self {
            Self::BunFetch => &BUN_FETCH,
            Self::Undici => &UNDICI,
        }
    }
}

/// What one stack offers beyond what BoringSSL does by itself.
struct StackSpec {
    /// The TLS 1.2 suites, in order. BoringSSL puts its three TLS 1.3
    /// suites ahead of them, AES first on hardware with AES instructions,
    /// the way Bun's own BoringSSL does.
    ciphers: &'static str,
    signature_algorithms: &'static [u16],
    /// Ask for a stapled OCSP response (status_request) and for SCTs
    /// (signed_certificate_timestamp).
    certificate_status: bool,
}

/// Bun 1.5.0: ECDHE AES-GCM and ChaCha20, ECDHE CBC, then RSA AES-GCM and CBC.
/// <https://github.com/router-for-me/CLIProxyAPI/blob/d7cf8b619c3f817540e4b9ec5761bf1eec1cf7b2/internal/runtime/executor/helps/utls_client.go#L216-L234>
/// signature_algorithms with ML-DSA first.
/// <https://github.com/router-for-me/CLIProxyAPI/blob/d7cf8b619c3f817540e4b9ec5761bf1eec1cf7b2/internal/runtime/executor/helps/utls_client.go#L245-L260>
const BUN_FETCH: StackSpec = StackSpec {
    ciphers: "ECDHE-ECDSA-AES128-GCM-SHA256:ECDHE-RSA-AES128-GCM-SHA256:\
              ECDHE-ECDSA-AES256-GCM-SHA384:ECDHE-RSA-AES256-GCM-SHA384:\
              ECDHE-ECDSA-CHACHA20-POLY1305:ECDHE-RSA-CHACHA20-POLY1305:\
              ECDHE-ECDSA-AES128-SHA:ECDHE-RSA-AES128-SHA:ECDHE-ECDSA-AES256-SHA:ECDHE-RSA-AES256-SHA:\
              AES128-GCM-SHA256:AES256-GCM-SHA384:AES128-SHA:AES256-SHA",
    signature_algorithms: &[
        0x0905, // mldsa65
        0x0906, // mldsa87
        0x0904, // mldsa44
        0x0403, // ecdsa_secp256r1_sha256
        0x0804, // rsa_pss_rsae_sha256
        0x0401, // rsa_pkcs1_sha256
        0x0503, // ecdsa_secp384r1_sha384
        0x0805, // rsa_pss_rsae_sha384
        0x0501, // rsa_pkcs1_sha384
        0x0806, // rsa_pss_rsae_sha512
        0x0601, // rsa_pkcs1_sha512
        0x0807, // ed25519
        0x0603, // ecdsa_secp521r1_sha512
        0x0201, // rsa_pkcs1_sha1
    ],
    certificate_status: true,
};

/// The 2.1.332 ALPN-less stack: ECDHE-RSA before ECDHE-ECDSA, and
/// ECDHE-RSA-AES128-SHA256 ahead of ChaCha20.
/// <https://github.com/Wei-Shaw/sub2api/blob/02bf0d0/backend/internal/pkg/tlsfingerprint/claude_code_bun_profile.go#L72-L82>
/// signature_algorithms without ML-DSA.
/// <https://github.com/Wei-Shaw/sub2api/blob/02bf0d0/backend/internal/pkg/tlsfingerprint/claude_code_bun_profile.go#L97-L105>
/// No status_request, no signed_certificate_timestamp.
/// <https://github.com/Wei-Shaw/sub2api/blob/02bf0d0/backend/internal/pkg/tlsfingerprint/claude_code_bun_profile.go#L133-L147>
const UNDICI: StackSpec = StackSpec {
    ciphers: "ECDHE-RSA-AES128-GCM-SHA256:ECDHE-ECDSA-AES128-GCM-SHA256:\
              ECDHE-RSA-AES256-GCM-SHA384:ECDHE-ECDSA-AES256-GCM-SHA384:ECDHE-RSA-AES128-SHA256:\
              ECDHE-ECDSA-CHACHA20-POLY1305:ECDHE-RSA-CHACHA20-POLY1305:\
              ECDHE-ECDSA-AES128-SHA:ECDHE-RSA-AES128-SHA:ECDHE-ECDSA-AES256-SHA:ECDHE-RSA-AES256-SHA:\
              AES128-GCM-SHA256:AES256-GCM-SHA384:AES128-SHA:AES256-SHA",
    signature_algorithms: &[
        0x0403, 0x0804, 0x0401, 0x0503, 0x0805, 0x0501, 0x0806, 0x0601, 0x0807, 0x0603, 0x0201,
    ],
    certificate_status: false,
};

/// Both stacks: X25519MLKEM768, X25519, P-256, P-384.
/// <https://github.com/router-for-me/CLIProxyAPI/blob/d7cf8b619c3f817540e4b9ec5761bf1eec1cf7b2/internal/runtime/executor/helps/utls_client.go#L240>
const GROUPS: &str = "X25519MLKEM768:X25519:P-256:P-384";

/// One handshake of a Claude Code stack.
pub(crate) struct Handshake {
    pub(crate) stack: ClaudeCodeStack,
    /// The SNI name, unless an IP literal.
    pub(crate) host: String,
    pub(crate) alpn: Vec<Vec<u8>>,
    pub(crate) verifier: Arc<dyn ServerCertVerifier>,
    /// The name the certificate is checked for.
    pub(crate) name: ServerName<'static>,
    /// How the certificate is checked: a session is resumed only with a peer
    /// checked the same way.
    pub(crate) check: String,
}

/// One connection's peer, as the shared connector's callbacks see it.
struct Peer {
    host: String,
    /// ALPN protocols in their wire form, if any.
    alpn: Vec<u8>,
    verifier: Arc<dyn ServerCertVerifier>,
    name: ServerName<'static>,
    /// The verifier's error, if it refused the chain.
    refusal: Arc<Mutex<Option<rustls::Error>>>,
}

impl AsTarget for Peer {
    fn as_target(&self) -> Target<'_> {
        // Sessions are kept by host, as rustls keeps them: the port is not
        // known here.
        Target::new(&self.host, 0)
    }
}

/// Run `handshake` over `transport`; the negotiated ALPN protocol is
/// returned beside the stream.
pub(crate) async fn connect(transport: BoxedIo, handshake: Handshake) -> io::Result<(BoxedIo, Option<Vec<u8>>)> {
    let refusal: Arc<Mutex<Option<rustls::Error>>> = Arc::default();
    let peer = Peer {
        host: handshake.host,
        alpn: handshake
            .alpn
            .iter()
            .flat_map(|protocol| std::iter::once(protocol.len() as u8).chain(protocol.iter().copied()))
            .collect(),
        verifier: handshake.verifier,
        name: handshake.name,
        refusal: refusal.clone(),
    };
    let connector = connector(handshake.stack)?;
    let stream = match connector.connect_partitioned(&peer, handshake.check, transport).await {
        Ok(stream) => stream,
        Err(error) => {
            if let Some(refusal) = refusal.lock().unwrap_or_else(PoisonError::into_inner).take() {
                // The verifier's own error, as a rustls handshake gives it.
                return Err(io::Error::new(io::ErrorKind::InvalidData, refusal));
            }
            // tokio-boring's error owns the stream and gives up neither it
            // nor its I/O error: its text goes with that error's kind.
            let kind = error.as_io_error().map_or(io::ErrorKind::Other, io::Error::kind);
            return Err(io::Error::new(kind, error.to_string()));
        }
    };
    let alpn = stream.ssl().selected_alpn_protocol().map(<[u8]>::to_vec);
    Ok((Box::new(stream), alpn))
}

/// The shared connector of `stack`: its context, and the sessions BoringSSL
/// hands back on it.
fn connector(stack: ClaudeCodeStack) -> io::Result<&'static Connector<Peer, String>> {
    static BUN_FETCH: OnceLock<Connector<Peer, String>> = OnceLock::new();
    static UNDICI: OnceLock<Connector<Peer, String>> = OnceLock::new();
    let cell = match stack {
        ClaudeCodeStack::BunFetch => &BUN_FETCH,
        ClaudeCodeStack::Undici => &UNDICI,
    };
    if let Some(connector) = cell.get() {
        return Ok(connector);
    }
    let built = build_connector(stack.spec()).map_err(io::Error::other)?;
    Ok(cell.get_or_init(|| built))
}

fn build_connector(spec: &StackSpec) -> Result<Connector<Peer, String>, ErrorStack> {
    let mut builder = SslConnector::builder(SslMethod::tls())?;
    builder.set_min_proto_version(Some(SslVersion::TLS1_2))?;
    builder.set_max_proto_version(Some(SslVersion::TLS1_3))?;
    builder.set_strict_cipher_list(spec.ciphers)?;
    builder.set_curves_list(GROUPS)?;
    let algorithms: Vec<SslSignatureAlgorithm> = spec
        .signature_algorithms
        .iter()
        .map(|&algorithm| SslSignatureAlgorithm::from(algorithm))
        .collect();
    builder.set_verify_algorithm_prefs(&algorithms)?;
    if spec.certificate_status {
        builder.enable_ocsp_stapling();
        builder.enable_signed_cert_timestamps();
    }
    let mut connector = Connector::new(builder)?;
    connector.on_config(|config, peer: &Peer| {
        // The verifier checks the name with the chain.
        config.set_verify_hostname(false);
        if !peer.alpn.is_empty() {
            config.set_alpn_protos(&peer.alpn)?;
        }
        let (verifier, name, refused) = (peer.verifier.clone(), peer.name.clone(), peer.refusal.clone());
        config.set_custom_verify_callback(SslVerifyMode::PEER, move |ssl| {
            verify_peer(ssl, verifier.as_ref(), &name).map_err(|error| {
                let alert = alert_for(&error);
                *refused.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
                SslVerifyError::Invalid(alert)
            })
        });
        Ok(())
    });
    Ok(connector)
}

/// Checks the peer's chain with `verifier`, as rustls would hand it over.
fn verify_peer(ssl: &SslRef, verifier: &dyn ServerCertVerifier, name: &ServerName<'_>) -> Result<(), rustls::Error> {
    let chain = ssl.peer_cert_chain().ok_or(rustls::Error::NoCertificatesPresented)?;
    let mut certs = Vec::with_capacity(chain.len());
    for cert in chain {
        let der = cert
            .to_der()
            .map_err(|error| rustls::Error::InvalidCertificate(CertificateError::Other(OtherError(Arc::new(error)))))?;
        certs.push(CertificateDer::from(der));
    }
    let (end_entity, intermediates) = certs.split_first().ok_or(rustls::Error::NoCertificatesPresented)?;
    let ocsp = ssl.ocsp_status().unwrap_or_default();
    verifier.verify_server_cert(end_entity, intermediates, name, ocsp, UnixTime::now())?;
    Ok(())
}

/// The alert rustls would send for `error`.
fn alert_for(error: &rustls::Error) -> SslAlert {
    let description = match error {
        rustls::Error::InvalidCertificate(error) => AlertDescription::from(error.clone()),
        _ => AlertDescription::BadCertificate,
    };
    match description {
        AlertDescription::UnknownCA => SslAlert::UNKNOWN_CA,
        AlertDescription::CertificateExpired => SslAlert::CERTIFICATE_EXPIRED,
        AlertDescription::CertificateRevoked => SslAlert::CERTIFICATE_REVOKED,
        AlertDescription::CertificateUnknown => SslAlert::CERTIFICATE_UNKNOWN,
        AlertDescription::DecryptError => SslAlert::DECRYPT_ERROR,
        AlertDescription::BadCertificateStatusResponse => SslAlert::BAD_CERTIFICATE_STATUS_RESPONSE,
        AlertDescription::HandshakeFailure => SslAlert::HANDSHAKE_FAILURE,
        _ => SslAlert::BAD_CERTIFICATE,
    }
}
