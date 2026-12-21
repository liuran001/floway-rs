//! `parseProxyUri`: `libs/proxy/shared/src/url.ts`. URLs are read with the
//! WHATWG URL Standard (the `url` crate), as `new URL()` reads them.

use url::Url;

use crate::config::{ProxyConfig, Ss2022Method, SsMethod};
use crate::encoding::base64url_decode;

/// Every parse failure. Messages are the TS `ProxyUriError` messages.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ProxyUriError(pub String);

fn fail<T>(message: impl Into<String>) -> Result<T, ProxyUriError> {
    Err(ProxyUriError(message.into()))
}

/// `decodeURIComponent`: every `%` must start a two-digit escape and the
/// escapes must spell UTF-8.
fn decode_uri_component(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes.get(i + 1..i + 3)?;
            let text = std::str::from_utf8(hex).ok()?;
            if !text.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            out.push(u8::from_str_radix(text, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn pct_decode(value: &str, field: &str) -> Result<String, ProxyUriError> {
    decode_uri_component(value).ok_or_else(|| ProxyUriError(format!("malformed percent-encoding in {field}")))
}

/// `url.searchParams.get(name)`: the first pair's form-decoded value.
fn search_param(url: &Url, name: &str) -> Option<String> {
    url.query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

pub fn parse_proxy_uri(uri: &str) -> Result<ProxyConfig, ProxyUriError> {
    let Ok(url) = Url::parse(uri) else {
        return fail(format!("malformed proxy URI: {uri}"));
    };
    let host = url.host_str().unwrap_or("").to_owned();
    let port = resolve_port(&url, uri)?;
    let name = match url.fragment() {
        Some(fragment) if !fragment.is_empty() => pct_decode(fragment, "fragment")?,
        _ => format!("{host}:{port}"),
    };

    match url.scheme() {
        "http" => parse_http(&url, host, port, name, false),
        "https" => parse_http(&url, host, port, name, true),
        "socks5" => parse_socks5(&url, host, port, name),
        "ss" => parse_ss(&url, host, port, name),
        "trojan" => parse_trojan(&url, host, port, name),
        "vless" => parse_vless(&url, host, port, name),
        other => fail(format!("unknown scheme: {other}")),
    }
}

fn resolve_port(url: &Url, uri: &str) -> Result<u16, ProxyUriError> {
    let port = read_raw_port(url, uri)?;
    // 0 is the reserved wildcard port (RFC 6335 §6).
    match u16::try_from(port) {
        Ok(port) if port >= 1 => Ok(port),
        _ => fail(format!("port out of range (1..65535): {uri}")),
    }
}

fn read_raw_port(url: &Url, uri: &str) -> Result<u64, ProxyUriError> {
    if let Some(port) = url.port() {
        return Ok(u64::from(port));
    }
    // The URL parser drops a scheme's default port, so `http://host:80`
    // reads as no port; the raw authority tells them apart.
    if let Some(explicit) = explicit_authority_port(uri) {
        return Ok(explicit);
    }
    if url.scheme() == "https" {
        return Ok(443);
    }
    fail(format!("port required: {uri}"))
}

fn explicit_authority_port(uri: &str) -> Option<u64> {
    let scheme_end = uri.find("://")?;
    let mut authority = &uri[scheme_end + 3..];
    for sep in ['/', '?', '#'] {
        if let Some(i) = authority.find(sep) {
            authority = &authority[..i];
        }
    }
    if let Some(at) = authority.rfind('@') {
        authority = &authority[at + 1..];
    }
    // `indexOf(']') + 1` is 0 when there is no `]`, so the scan starts over.
    let host_end = if authority.starts_with('[') {
        authority.find(']').map_or(0, |i| i + 1)
    } else {
        0
    };
    let colon = host_end + authority[host_end..].find(':')?;
    let digits = &authority[colon + 1..];
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // `Number("99999999999999999999")` is a huge float; anything past u64
    // is out of range all the same.
    Some(digits.parse().unwrap_or(u64::MAX))
}

fn userinfo(url: &Url) -> (Option<&str>, Option<&str>) {
    let username = Some(url.username()).filter(|u| !u.is_empty());
    let password = url.password().filter(|p| !p.is_empty());
    (username, password)
}

fn parse_http(url: &Url, host: String, port: u16, name: String, tls: bool) -> Result<ProxyConfig, ProxyUriError> {
    let (username, password) = userinfo(url);
    Ok(ProxyConfig::Http {
        name,
        host,
        port,
        tls,
        username: username.map(|u| pct_decode(u, "http username")).transpose()?,
        password: password.map(|p| pct_decode(p, "http password")).transpose()?,
    })
}

fn parse_socks5(url: &Url, host: String, port: u16, name: String) -> Result<ProxyConfig, ProxyUriError> {
    let (username, password) = userinfo(url);
    Ok(ProxyConfig::Socks5 {
        name,
        host,
        port,
        username: username.map(|u| pct_decode(u, "socks5 username")).transpose()?,
        password: password.map(|p| pct_decode(p, "socks5 password")).transpose()?,
    })
}

fn parse_ss(url: &Url, host: String, port: u16, name: String) -> Result<ProxyConfig, ProxyUriError> {
    // SS-2022 keeps `method:base64key` as plaintext userinfo.
    let username = pct_decode(url.username(), "ss userinfo")?;
    if let Some(method) = Ss2022Method::from_name(&username) {
        return Ok(ProxyConfig::Shadowsocks2022 {
            name,
            host,
            port,
            method,
            password_base64: pct_decode(url.password().unwrap_or(""), "ss-2022 password")?,
        });
    }

    // SIP002: Base64URL-encoded UTF-8 `method:password`; padded standard
    // Base64 is an interoperability extension.
    // https://github.com/shadowsocks/shadowsocks-org/blob/34598d65054dad975d330ff9d7317b0d41cf1efd/docs/doc/sip002.md#L3-L13
    let decoded = base64url_decode(&username)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .ok_or_else(|| ProxyUriError("malformed ss userinfo (invalid base64)".into()))?;
    let Some((method, password)) = decoded.split_once(':') else {
        return fail(format!("malformed ss userinfo: {username}"));
    };
    let Some(method) = SsMethod::from_name(method) else {
        return fail(format!("unknown ss method: {method}"));
    };
    Ok(ProxyConfig::Shadowsocks {
        name,
        host,
        port,
        method,
        password: password.to_owned(),
    })
}

fn parse_trojan(url: &Url, host: String, port: u16, name: String) -> Result<ProxyConfig, ProxyUriError> {
    Ok(ProxyConfig::Trojan {
        password: pct_decode(url.username(), "trojan password")?,
        name,
        host,
        port,
        sni: search_param(url, "sni").filter(|s| !s.is_empty()),
        allow_insecure: search_param(url, "allowInsecure").map(|v| v == "1"),
    })
}

fn parse_vless(url: &Url, host: String, port: u16, name: String) -> Result<ProxyConfig, ProxyUriError> {
    let uuid = pct_decode(url.username(), "vless uuid")?;
    let transport = search_param(url, "type").unwrap_or_else(|| "tcp".into());
    let security = search_param(url, "security").unwrap_or_else(|| "tls".into());

    match (transport.as_str(), security.as_str()) {
        ("tcp", "reality") => {
            let public_key = search_param(url, "pbk").filter(|v| !v.is_empty());
            let Some(public_key) = public_key else {
                return fail("reality requires pbk");
            };
            let server_name = search_param(url, "sni").filter(|v| !v.is_empty());
            let Some(server_name) = server_name else {
                return fail("reality requires sni");
            };
            Ok(ProxyConfig::Reality {
                name,
                host,
                port,
                uuid,
                public_key,
                server_name,
                short_id: search_param(url, "sid").filter(|v| !v.is_empty()),
            })
        }
        // VLESS over TCP and over WS both tie SNI to the URL host, so a
        // `?sni=` is dropped rather than kept as a field the dialer ignores.
        ("tcp", "tls") => Ok(ProxyConfig::VlessTcp { name, host, port, uuid }),
        ("ws", "tls") => Ok(ProxyConfig::VlessWs {
            name,
            host,
            port,
            uuid,
            path: search_param(url, "path").unwrap_or_else(|| "/".into()),
            ws_host: search_param(url, "host").filter(|v| !v.is_empty()),
        }),
        _ => fail(format!(
            "unsupported vless transport: type={transport}, security={security}"
        )),
    }
}
