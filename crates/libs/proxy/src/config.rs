//! `ProxyConfig`: `libs/proxy/shared/src/proxy-config.ts`.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SsMethod {
    #[serde(rename = "aes-128-gcm")]
    Aes128Gcm,
    #[serde(rename = "aes-256-gcm")]
    Aes256Gcm,
    #[serde(rename = "chacha20-ietf-poly1305")]
    Chacha20IetfPoly1305,
}

impl SsMethod {
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "aes-128-gcm" => Some(Self::Aes128Gcm),
            "aes-256-gcm" => Some(Self::Aes256Gcm),
            "chacha20-ietf-poly1305" => Some(Self::Chacha20IetfPoly1305),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Ss2022Method {
    #[serde(rename = "2022-blake3-aes-128-gcm")]
    Blake3Aes128Gcm,
    #[serde(rename = "2022-blake3-aes-256-gcm")]
    Blake3Aes256Gcm,
    #[serde(rename = "2022-blake3-chacha20-poly1305")]
    Blake3Chacha20Poly1305,
}

impl Ss2022Method {
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "2022-blake3-aes-128-gcm" => Some(Self::Blake3Aes128Gcm),
            "2022-blake3-aes-256-gcm" => Some(Self::Blake3Aes256Gcm),
            "2022-blake3-chacha20-poly1305" => Some(Self::Blake3Chacha20Poly1305),
            _ => None,
        }
    }
}

/// One proxy. `name` is the URI fragment if present, else `<host>:<port>`;
/// `host` is the URL hostname (IPv6 literals keep their brackets).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all_fields = "camelCase")]
pub enum ProxyConfig {
    #[serde(rename = "http")]
    Http {
        name: String,
        host: String,
        port: u16,
        /// HTTPS CONNECT: the outer leg is TLS.
        tls: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        username: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        password: Option<String>,
    },
    #[serde(rename = "socks5")]
    Socks5 {
        name: String,
        host: String,
        port: u16,
        #[serde(skip_serializing_if = "Option::is_none")]
        username: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        password: Option<String>,
    },
    #[serde(rename = "ss")]
    Shadowsocks {
        name: String,
        host: String,
        port: u16,
        method: SsMethod,
        password: String,
    },
    #[serde(rename = "ss2022")]
    Shadowsocks2022 {
        name: String,
        host: String,
        port: u16,
        method: Ss2022Method,
        /// Base64 PSK, decoded at connect time.
        password_base64: String,
    },
    #[serde(rename = "trojan")]
    Trojan {
        name: String,
        host: String,
        port: u16,
        password: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        sni: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        allow_insecure: Option<bool>,
    },
    #[serde(rename = "vless-tcp")]
    VlessTcp {
        name: String,
        host: String,
        port: u16,
        uuid: String,
    },
    #[serde(rename = "vless-ws")]
    VlessWs {
        name: String,
        host: String,
        port: u16,
        uuid: String,
        /// WebSocket Host header; defaults to `host`.
        #[serde(skip_serializing_if = "Option::is_none")]
        ws_host: Option<String>,
        path: String,
    },
    #[serde(rename = "reality")]
    Reality {
        name: String,
        host: String,
        port: u16,
        uuid: String,
        public_key: String,
        server_name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        short_id: Option<String>,
    },
}

impl ProxyConfig {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Http { .. } => "http",
            Self::Socks5 { .. } => "socks5",
            Self::Shadowsocks { .. } => "ss",
            Self::Shadowsocks2022 { .. } => "ss2022",
            Self::Trojan { .. } => "trojan",
            Self::VlessTcp { .. } => "vless-tcp",
            Self::VlessWs { .. } => "vless-ws",
            Self::Reality { .. } => "reality",
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Http { name, .. }
            | Self::Socks5 { name, .. }
            | Self::Shadowsocks { name, .. }
            | Self::Shadowsocks2022 { name, .. }
            | Self::Trojan { name, .. }
            | Self::VlessTcp { name, .. }
            | Self::VlessWs { name, .. }
            | Self::Reality { name, .. } => name,
        }
    }

    pub fn host(&self) -> &str {
        match self {
            Self::Http { host, .. }
            | Self::Socks5 { host, .. }
            | Self::Shadowsocks { host, .. }
            | Self::Shadowsocks2022 { host, .. }
            | Self::Trojan { host, .. }
            | Self::VlessTcp { host, .. }
            | Self::VlessWs { host, .. }
            | Self::Reality { host, .. } => host,
        }
    }

    pub fn port(&self) -> u16 {
        match self {
            Self::Http { port, .. }
            | Self::Socks5 { port, .. }
            | Self::Shadowsocks { port, .. }
            | Self::Shadowsocks2022 { port, .. }
            | Self::Trojan { port, .. }
            | Self::VlessTcp { port, .. }
            | Self::VlessWs { port, .. }
            | Self::Reality { port, .. } => *port,
        }
    }
}
