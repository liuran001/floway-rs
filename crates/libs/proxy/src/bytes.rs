//! Wire helpers shared by the dialers: `libs/proxy/runtime/src/bytes.ts`.

use std::net::{Ipv4Addr, Ipv6Addr};

/// `formatHostForUri`: IPv6 literals regain their brackets.
pub fn format_host_for_uri(host: &str) -> String {
    if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_owned()
    }
}

/// SOCKS-style protocols number their address types differently.
#[derive(Clone, Copy)]
pub(crate) struct AtypBytes {
    pub v4: u8,
    pub domain: u8,
    pub v6: u8,
}

pub(crate) const SOCKS_ATYP: AtypBytes = AtypBytes {
    v4: 0x01,
    domain: 0x03,
    v6: 0x04,
};
pub(crate) const VLESS_ATYP: AtypBytes = AtypBytes {
    v4: 0x01,
    domain: 0x02,
    v6: 0x03,
};

/// Canonical wire-safe IP literals only: four decimal IPv4 parts without
/// leading zeroes, and IPv6 without a zone (a zone names a local interface,
/// meaningless to a remote proxy). Everything else travels as a domain.
enum IpLiteral {
    V4([u8; 4]),
    V6([u8; 16]),
}

fn parse_ip_literal(host: &str) -> Option<IpLiteral> {
    if let Ok(v4) = host.parse::<Ipv4Addr>() {
        return Some(IpLiteral::V4(v4.octets()));
    }
    if host.contains('%') {
        return None;
    }
    host.parse::<Ipv6Addr>().ok().map(|v6| IpLiteral::V6(v6.octets()))
}

/// `encodeAtypAddress`: `[ATYP][addr]`, raw octets for IP literals and a
/// length-prefixed name otherwise. Callers have already checked the host is
/// ASCII and at most 255 bytes.
pub(crate) fn encode_atyp_address(host: &str, atyp: AtypBytes) -> Vec<u8> {
    match parse_ip_literal(host) {
        Some(IpLiteral::V4(octets)) => [&[atyp.v4][..], &octets].concat(),
        Some(IpLiteral::V6(octets)) => [&[atyp.v6][..], &octets].concat(),
        None => {
            let mut out = Vec::with_capacity(2 + host.len());
            out.push(atyp.domain);
            out.push(host.len() as u8);
            out.extend_from_slice(host.as_bytes());
            out
        }
    }
}

/// `findDoubleCrlfFrom`.
pub(crate) fn find_double_crlf_from(buf: &[u8], from: usize) -> Option<usize> {
    buf.get(from..)?
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + from)
}

#[cfg(test)]
mod tests {
    use super::{SOCKS_ATYP, encode_atyp_address};

    /// Recorded from the TS `encodeAtypAddress` (scripts/golden/proxy-dial.mts).
    #[test]
    fn address_frames_match_the_ts_encoder() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../tests/proxy-dial.generated.json")).unwrap();
        let cases = vectors["atyp"].as_array().unwrap();
        assert!(cases.len() > 30);
        for case in cases {
            let host = case["host"].as_str().unwrap();
            let encoded: String = encode_atyp_address(host, SOCKS_ATYP)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            assert_eq!(encoded, case["hex"].as_str().unwrap(), "{host:?}");
        }
    }
}
