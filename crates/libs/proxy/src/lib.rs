//! Proxy URIs and dialers: `libs/proxy/{shared,runtime}`.

mod bytes;
mod config;
mod dial;
mod encoding;
mod protocols;
mod uri;

pub use bytes::format_host_for_uri;
pub use config::{ProxyConfig, Ss2022Method, SsMethod};
pub use dial::{
    BoxFuture, DialOptions, DialResult, DialTarget, Entropy, NativeSocketDial, ProxyRequestTarget, SocketDial,
    SystemEntropy, WebSocketRequest, dial, run_direct_connect_request, run_direct_connect_web_socket,
    run_proxied_request, run_proxied_web_socket,
};
pub use encoding::{Base64Error, base64_decode, base64url_decode};
pub use uri::{ProxyUriError, parse_proxy_uri};

/// Ceiling on TCP connect + outer TLS + proxy handshake for one dial.
pub const DEFAULT_DIAL_DEADLINE_MS: u64 = 10_000;
