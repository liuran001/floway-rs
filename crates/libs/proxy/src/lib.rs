//! Proxy URIs and dialers: `libs/proxy/{shared,runtime}`.

mod config;
mod encoding;
mod uri;

pub use config::{ProxyConfig, Ss2022Method, SsMethod};
pub use encoding::{Base64Error, base64_decode, base64url_decode};
pub use uri::{ProxyUriError, parse_proxy_uri};

/// Ceiling on TCP connect + outer TLS + proxy handshake for one dial.
pub const DEFAULT_DIAL_DEADLINE_MS: u64 = 10_000;
