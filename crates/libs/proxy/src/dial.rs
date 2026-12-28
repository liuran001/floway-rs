//! The dial orchestrator: `libs/proxy/runtime/src/{dialer,dial-target,types}.ts`.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use floway_http::{
    BoxedIo, DialStage, HttpError, HttpRequest, HttpResponse, RandomSource, StreamHead, TlsOptions,
    WebSocketConnection, WsUpgradeOptions, connect_tcp, fetch_on_stream_with, is_bun_fetch_target, start_tls,
    ws_connect_on_stream,
};

use crate::DEFAULT_DIAL_DEADLINE_MS;
use crate::bytes::format_host_for_uri;
use crate::config::ProxyConfig;
use crate::protocols;

/// Where to land after the proxy hop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DialTarget {
    /// ASCII host; IPv6 literals without brackets.
    pub host: String,
    pub port: u16,
}

/// A dial target plus how to speak to it once reached.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProxyRequestTarget {
    pub host: String,
    pub port: u16,
    pub tls: bool,
    /// SNI override; IP literals send none.
    pub sni: Option<String>,
    /// Certificate identity override; defaults to `sni`, then `host`.
    pub verify_host: Option<String>,
    pub alpn: Option<Vec<String>>,
}

impl ProxyRequestTarget {
    pub fn dial_target(&self) -> DialTarget {
        DialTarget {
            host: self.host.clone(),
            port: self.port,
        }
    }
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// `SocketDial`: TCP connections (TLS-wrapped when `tls` is set) and TLS
/// over an established stream.
pub trait SocketDial: Send + Sync {
    fn connect<'a>(&'a self, host: &'a str, port: u16, tls: bool) -> BoxFuture<'a, io::Result<BoxedIo>>;
    fn start_tls<'a>(&'a self, transport: BoxedIo, options: TlsOptions) -> BoxFuture<'a, io::Result<BoxedIo>>;
}

/// The runtime's sockets: [`connect_tcp`], then [`start_tls`] with the dial
/// host as SNI and identity.
#[derive(Debug, Default)]
pub struct NativeSocketDial;

impl SocketDial for NativeSocketDial {
    fn connect<'a>(&'a self, host: &'a str, port: u16, tls: bool) -> BoxFuture<'a, io::Result<BoxedIo>> {
        Box::pin(async move {
            let tcp: BoxedIo = Box::new(connect_tcp(host, port).await?);
            if !tls {
                return Ok(tcp);
            }
            let options = TlsOptions {
                host: host.to_owned(),
                ..TlsOptions::default()
            };
            Ok(start_tls(tcp, &options).await?.0)
        })
    }

    fn start_tls<'a>(&'a self, transport: BoxedIo, options: TlsOptions) -> BoxFuture<'a, io::Result<BoxedIo>> {
        Box::pin(async move { Ok(start_tls(transport, &options).await?.0) })
    }
}

/// Randomness and wall-clock time for the protocol handshakes.
pub trait Entropy: RandomSource {
    fn unix_seconds(&self) -> u64;
}

#[derive(Debug, Default)]
pub struct SystemEntropy;

impl RandomSource for SystemEntropy {
    fn fill(&self, buf: &mut [u8]) {
        rand::fill(buf);
    }
}

impl Entropy for SystemEntropy {
    fn unix_seconds(&self) -> u64 {
        SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
    }
}

#[derive(Clone)]
pub struct DialOptions {
    pub socket_dial: Arc<dyn SocketDial>,
    pub entropy: Arc<dyn Entropy>,
    /// Ceiling on TCP connect, outer TLS and the proxy handshake together.
    pub dial_timeout: Option<Duration>,
}

impl Default for DialOptions {
    fn default() -> Self {
        Self {
            socket_dial: Arc::new(NativeSocketDial),
            entropy: Arc::new(SystemEntropy),
            dial_timeout: None,
        }
    }
}

impl DialOptions {
    fn deadline(&self) -> Duration {
        self.dial_timeout
            .unwrap_or(Duration::from_millis(DEFAULT_DIAL_DEADLINE_MS))
    }

    pub(crate) fn random<const N: usize>(&self) -> [u8; N] {
        let mut out = [0u8; N];
        self.entropy.fill(&mut out);
        out
    }

    pub(crate) fn random_vec(&self, n: usize) -> Vec<u8> {
        let mut out = vec![0u8; n];
        self.entropy.fill(&mut out);
        out
    }
}

/// A transport-only byte stream to the target through the proxy. `prefix`
/// is written ahead of the first payload bytes (the next layer's head or
/// ClientHello).
pub struct DialResult {
    pub stream: BoxedIo,
    pub prefix: Option<Bytes>,
}

pub(crate) fn dial_error(stage: DialStage, message: impl Into<String>) -> HttpError {
    HttpError::dial(stage, message, None)
}

/// `assertValidTargetPort`.
pub(crate) fn assert_valid_target_port(port: u16, protocol: &str) -> Result<(), HttpError> {
    if port == 0 {
        return Err(dial_error(
            DialStage::Config,
            format!("{protocol}: target port must be 1..65535, got {port}"),
        ));
    }
    Ok(())
}

/// `assertValidTargetHost`: non-empty ASCII without C0 controls, SP or DEL,
/// within `max_bytes` when the protocol length-prefixes it.
pub(crate) fn assert_valid_target_host(host: &str, protocol: &str, max_bytes: Option<usize>) -> Result<(), HttpError> {
    if host.is_empty() {
        return Err(dial_error(
            DialStage::Config,
            format!("{protocol}: target host is empty"),
        ));
    }
    for c in host.chars() {
        if !c.is_ascii() {
            return Err(dial_error(
                DialStage::Config,
                format!("{protocol}: target host must be ASCII (punycode IDN before dial): {host}"),
            ));
        }
        let c = c as u32;
        if c < 0x21 || c == 0x7f {
            return Err(dial_error(
                DialStage::Config,
                format!("{protocol}: target host contains a forbidden byte 0x{c:02x}"),
            ));
        }
    }
    if let Some(max) = max_bytes
        && host.len() > max
    {
        return Err(dial_error(
            DialStage::Config,
            format!(
                "{protocol}: target host too long ({} bytes; ATYP domain is 1-byte length-prefixed, max {max})",
                host.len()
            ),
        ));
    }
    Ok(())
}

/// `connectOrDialError`.
pub(crate) async fn connect_or_dial_error(
    options: &DialOptions,
    host: &str,
    port: u16,
    tls: bool,
) -> Result<BoxedIo, HttpError> {
    options.socket_dial.connect(host, port, tls).await.map_err(|cause| {
        HttpError::dial(
            DialStage::TcpConnect,
            format!("tcp connect to {host}:{port} failed"),
            Some(Box::new(cause)),
        )
    })
}

async fn with_deadline<T>(
    options: &DialOptions,
    timeout_message: impl FnOnce(u128) -> String,
    run: impl Future<Output = Result<T, HttpError>>,
) -> Result<T, HttpError> {
    let deadline = options.deadline();
    match tokio::time::timeout(deadline, run).await {
        Ok(result) => result,
        Err(_) => Err(dial_error(DialStage::TcpConnect, timeout_message(deadline.as_millis()))),
    }
}

/// `dial`: a byte stream to `target` through `config`, within the dial
/// deadline.
pub async fn dial(config: &ProxyConfig, target: &DialTarget, options: &DialOptions) -> Result<DialResult, HttpError> {
    with_deadline(
        options,
        |ms| {
            format!(
                "{}: dial to {}:{} → {}:{} exceeded deadline of {ms}ms",
                config.kind(),
                config.host(),
                config.port(),
                target.host,
                target.port
            )
        },
        protocols::dispatch(config, target, options),
    )
    .await
}

/// `runProxiedRequest`: dial, optional inner TLS, then one HTTP/1.1 request.
pub async fn run_proxied_request(
    config: &ProxyConfig,
    target: &ProxyRequestTarget,
    request: &HttpRequest,
    options: &DialOptions,
) -> Result<HttpResponse, HttpError> {
    let dialed = dial(config, &target.dial_target(), options).await?;
    run_request_on_stream(dialed, target, request, options).await
}

/// `dialDirectConnectSocket`.
async fn dial_direct(target: &ProxyRequestTarget, options: &DialOptions) -> Result<DialResult, HttpError> {
    let stream = with_deadline(
        options,
        |ms| {
            format!(
                "direct-connect: dial to {}:{} exceeded deadline of {ms}ms",
                target.host, target.port
            )
        },
        connect_or_dial_error(options, &target.host, target.port, false),
    )
    .await?;
    Ok(DialResult { stream, prefix: None })
}

/// `runDirectConnectRequest`: the same pipeline over a raw TCP socket.
pub async fn run_direct_connect_request(
    target: &ProxyRequestTarget,
    request: &HttpRequest,
    options: &DialOptions,
) -> Result<HttpResponse, HttpError> {
    let dialed = dial_direct(target, options).await?;
    run_request_on_stream(dialed, target, request, options).await
}

/// `WebSocketConnectRequest`. No upstream offers subprotocols.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebSocketRequest {
    pub path: String,
    /// A `Host` among them replaces that of the target.
    pub headers: Vec<(String, String)>,
}

/// `runProxiedWebSocket`: dial, optional inner TLS, then an upgrade.
pub async fn run_proxied_web_socket(
    config: &ProxyConfig,
    target: &ProxyRequestTarget,
    request: &WebSocketRequest,
    options: &DialOptions,
) -> Result<WebSocketConnection, HttpError> {
    let dialed = dial(config, &target.dial_target(), options).await?;
    run_web_socket_on_stream(dialed, target, request, options).await
}

/// `runDirectConnectWebSocket`.
pub async fn run_direct_connect_web_socket(
    target: &ProxyRequestTarget,
    request: &WebSocketRequest,
    options: &DialOptions,
) -> Result<WebSocketConnection, HttpError> {
    let dialed = dial_direct(target, options).await?;
    run_web_socket_on_stream(dialed, target, request, options).await
}

async fn run_web_socket_on_stream(
    dialed: DialResult,
    target: &ProxyRequestTarget,
    request: &WebSocketRequest,
    options: &DialOptions,
) -> Result<WebSocketConnection, HttpError> {
    let alpn = target.alpn.clone().unwrap_or_else(|| vec!["http/1.1".to_owned()]);
    let opened = open_upstream_stream(dialed, target, Some(alpn), options).await?;
    let (hosts, headers): (Vec<_>, Vec<_>) = request
        .headers
        .iter()
        .cloned()
        .partition(|(name, _)| name.eq_ignore_ascii_case("host"));
    let host = hosts.into_iter().next_back().map(|(_, host)| host);
    let upgrade = WsUpgradeOptions {
        host: host.unwrap_or_else(|| default_host_header(target)),
        path: request.path.clone(),
        headers,
        subprotocols: Vec::new(),
    };
    ws_connect_on_stream(opened.stream, &upgrade, opened.prefix, options.entropy.clone()).await
}

/// RFC 9110 §7.2: the port is omitted only when it is the scheme default.
fn default_host_header(target: &ProxyRequestTarget) -> String {
    let host = format_host_for_uri(&target.host);
    let default_port = if target.tls { 443 } else { 80 };
    if target.port == default_port {
        host
    } else {
        format!("{host}:{}", target.port)
    }
}

pub(crate) async fn open_upstream_stream(
    dialed: DialResult,
    target: &ProxyRequestTarget,
    alpn: Option<Vec<String>>,
    options: &DialOptions,
) -> Result<DialResult, HttpError> {
    if !target.tls {
        return Ok(dialed);
    }
    let sni = target.sni.clone().unwrap_or_else(|| target.host.clone());
    let profile = floway_http::TlsClientProfile::for_host(&sni);
    let tls = TlsOptions {
        host: sni,
        verify_host: Some(
            target
                .verify_host
                .clone()
                .or_else(|| target.sni.clone())
                .unwrap_or_else(|| target.host.clone()),
        ),
        alpn: if profile == floway_http::TlsClientProfile::ClaudeCodeOAuth {
            None
        } else {
            alpn.or_else(|| target.alpn.clone())
        },
        insecure: false,
        prefix: dialed.prefix,
        profile,
    };
    match options.socket_dial.start_tls(dialed.stream, tls).await {
        Ok(stream) => Ok(DialResult { stream, prefix: None }),
        // A proxy layer's own failure (CONNECT refused, VLESS bad version)
        // keeps its stage instead of reading as an inner-TLS fault.
        Err(error) => match HttpError::from_io(error) {
            dial @ HttpError::Dial { .. } => Err(dial),
            HttpError::Transport { source, .. } => Err(HttpError::dial(
                DialStage::InnerTls,
                "inner tls handshake to upstream failed",
                source,
            )),
            other => Err(HttpError::dial(
                DialStage::InnerTls,
                "inner tls handshake to upstream failed",
                Some(Box::new(other)),
            )),
        },
    }
}

async fn run_request_on_stream(
    dialed: DialResult,
    target: &ProxyRequestTarget,
    request: &HttpRequest,
    options: &DialOptions,
) -> Result<HttpResponse, HttpError> {
    let opened = open_upstream_stream(dialed, target, None, options).await?;
    let sni = target.sni.as_deref().unwrap_or(&target.host);
    let bun = is_bun_fetch_target(sni, target.tls);
    let has_host = request
        .headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("host"));
    let with_host;
    let request = if bun || has_host {
        request
    } else {
        let mut headers = Vec::with_capacity(request.headers.len() + 1);
        headers.push(("Host".to_owned(), default_host_header(target)));
        headers.extend(request.headers.iter().cloned());
        with_host = HttpRequest {
            headers,
            ..request.clone()
        };
        &with_host
    };
    let head = if bun {
        StreamHead::BunFetch {
            authority: default_host_header(target),
        }
    } else {
        StreamHead::FetchOnStream
    };
    fetch_on_stream_with(opened.stream, request, opened.prefix, &head).await
}
