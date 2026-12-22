//! Raw TCP dialing: `platforms/node/src/socket-dial.ts` `connect`.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use futures_util::stream::{FuturesUnordered, StreamExt};
use tokio::net::TcpStream;

/// Idle time before the first keepalive probe; the OS settings decide the
/// probe interval and count after that.
const KEEPALIVE_INITIAL_DELAY: Duration = Duration::from_secs(60);

/// Stagger between connection attempts to successive resolved addresses.
/// Node's `autoSelectFamilyAttemptTimeout` default.
/// https://nodejs.org/api/net.html#socketconnectoptions-connectlistener
const ATTEMPT_DELAY: Duration = Duration::from_millis(250);

/// `normalizeDialHost`: `[::1]` → `::1`.
pub fn normalize_dial_host(host: &str) -> &str {
    host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host)
}

/// Open a TCP connection to `host:port`. Resolved addresses alternate
/// between families and each further attempt starts 250 ms after the one
/// before it (RFC 8305); the first to connect wins.
pub async fn connect_tcp(host: &str, port: u16) -> io::Result<TcpStream> {
    let host = normalize_dial_host(host);
    connect_any(host, tokio::net::lookup_host((host, port)).await?.collect()).await
}

pub(crate) const NOT_PUBLIC: &str = "External resource target did not resolve exclusively to public IP addresses";

/// `createPublicAddressLookup`: `connect_tcp`, unless any address of the host
/// is not a public one.
pub(crate) async fn connect_tcp_public(host: &str, port: u16) -> io::Result<TcpStream> {
    let host = normalize_dial_host(host);
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port)).await?.collect();
    if !addrs.iter().all(|addr| is_public(addr.ip())) {
        return Err(io::Error::new(io::ErrorKind::NetworkUnreachable, NOT_PUBLIC));
    }
    connect_any(host, addrs).await
}

/// The URLs come from anyone, so no range that IANA has given a special
/// purpose is reached, whether it is local now or may be some day.
///
/// - <https://www.iana.org/assignments/iana-ipv4-special-registry/iana-ipv4-special-registry.xhtml>
/// - <https://www.iana.org/assignments/iana-ipv6-special-registry/iana-ipv6-special-registry.xhtml>
const BLOCKED_IPV4: [(Ipv4Addr, u32); 15] = [
    (Ipv4Addr::new(0, 0, 0, 0), 8),
    (Ipv4Addr::new(10, 0, 0, 0), 8),
    (Ipv4Addr::new(100, 64, 0, 0), 10),
    (Ipv4Addr::new(127, 0, 0, 0), 8),
    (Ipv4Addr::new(169, 254, 0, 0), 16),
    (Ipv4Addr::new(172, 16, 0, 0), 12),
    (Ipv4Addr::new(192, 0, 0, 0), 24),
    (Ipv4Addr::new(192, 0, 2, 0), 24),
    (Ipv4Addr::new(192, 88, 99, 0), 24),
    (Ipv4Addr::new(192, 168, 0, 0), 16),
    (Ipv4Addr::new(198, 18, 0, 0), 15),
    (Ipv4Addr::new(198, 51, 100, 0), 24),
    (Ipv4Addr::new(203, 0, 113, 0), 24),
    (Ipv4Addr::new(224, 0, 0, 0), 4),
    (Ipv4Addr::new(240, 0, 0, 0), 4),
];

/// Mapped IPv4 addresses are among them, since `BLOCKED_IPV4` would miss
/// them. DNS has no reason to answer with one.
const BLOCKED_IPV6: [(Ipv6Addr, u32); 13] = [
    (Ipv6Addr::UNSPECIFIED, 128),
    (Ipv6Addr::LOCALHOST, 128),
    (Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0, 0), 96),
    (Ipv6Addr::new(0x64, 0xff9b, 0, 0, 0, 0, 0, 0), 96),
    (Ipv6Addr::new(0x64, 0xff9b, 1, 0, 0, 0, 0, 0), 48),
    (Ipv6Addr::new(0x100, 0, 0, 0, 0, 0, 0, 0), 64),
    (Ipv6Addr::new(0x2001, 0, 0, 0, 0, 0, 0, 0), 23),
    (Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0), 32),
    (Ipv6Addr::new(0x2002, 0, 0, 0, 0, 0, 0, 0), 16),
    (Ipv6Addr::new(0x3fff, 0, 0, 0, 0, 0, 0, 0), 20),
    (Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 0), 7),
    (Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0), 10),
    (Ipv6Addr::new(0xff00, 0, 0, 0, 0, 0, 0, 0), 8),
];

/// `isPublicIpAddress`.
pub(crate) fn is_public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => {
            let is_in = |(network, prefix): &(Ipv4Addr, u32)| {
                (address.to_bits() ^ network.to_bits()).leading_zeros() >= *prefix
            };
            !BLOCKED_IPV4.iter().any(is_in)
        }
        IpAddr::V6(address) => {
            let is_in = |(network, prefix): &(Ipv6Addr, u32)| {
                (address.to_bits() ^ network.to_bits()).leading_zeros() >= *prefix
            };
            !BLOCKED_IPV6.iter().any(is_in)
        }
    }
}

async fn connect_any(host: &str, addrs: Vec<SocketAddr>) -> io::Result<TcpStream> {
    let addrs = interleave_families(addrs);
    if addrs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no addresses for {host}"),
        ));
    }

    let mut attempts = FuturesUnordered::new();
    let mut pending = addrs.into_iter();
    let mut last_error: Option<io::Error> = None;
    if let Some(addr) = pending.next() {
        attempts.push(TcpStream::connect(addr));
    }
    loop {
        let stagger = tokio::time::sleep(ATTEMPT_DELAY);
        tokio::pin!(stagger);
        tokio::select! {
            result = attempts.next(), if !attempts.is_empty() => match result {
                Some(Ok(stream)) => {
                    configure(&stream)?;
                    return Ok(stream);
                }
                Some(Err(error)) => {
                    last_error = Some(error);
                    // A failed attempt starts the next one right away.
                    if let Some(addr) = pending.next() {
                        attempts.push(TcpStream::connect(addr));
                    }
                }
                None => {}
            },
            () = &mut stagger, if pending.len() > 0 => {
                if let Some(addr) = pending.next() {
                    attempts.push(TcpStream::connect(addr));
                }
            }
        }
        if attempts.is_empty() && pending.len() == 0 {
            return Err(last_error.unwrap_or_else(|| io::Error::other("connect failed")));
        }
    }
}

fn interleave_families(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let Some(first) = addrs.first().copied() else {
        return addrs;
    };
    let (same, other): (Vec<_>, Vec<_>) = addrs.into_iter().partition(|a| a.is_ipv6() == first.is_ipv6());
    let mut out = Vec::with_capacity(same.len() + other.len());
    let mut same = same.into_iter();
    let mut other = other.into_iter();
    loop {
        match (same.next(), other.next()) {
            (None, None) => return out,
            (a, b) => {
                out.extend(a);
                out.extend(b);
            }
        }
    }
}

fn configure(stream: &TcpStream) -> io::Result<()> {
    // A peer that vanishes without FIN would otherwise pin the socket and
    // everything reading from it; probes only fire on an idle connection, so
    // a slow but live upstream is never disturbed.
    let keepalive = socket2::TcpKeepalive::new().with_time(KEEPALIVE_INITIAL_DELAY);
    socket2::SockRef::from(stream).set_tcp_keepalive(&keepalive)?;
    // Request heads and bodies are written as they are ready; Nagle would
    // hold a short trailing write for the peer's delayed ACK.
    stream.set_nodelay(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_public_addresses() {
        for address in [
            "8.8.8.8",
            "100.63.255.255",
            "172.32.0.1",
            "2606:4700::1111",
            "2001:200::1",
        ] {
            assert!(is_public(address.parse().unwrap()), "{address}");
        }
        for address in [
            "0.1.2.3",
            "10.1.2.3",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.169.254",
            "172.31.0.1",
            "192.168.1.1",
            "255.255.255.255",
            "::",
            "::1",
            "::ffff:8.8.8.8",
            "64:ff9b::808:808",
            "2001:db8::1",
            "fd00::1",
            "fe80::1",
        ] {
            assert!(!is_public(address.parse().unwrap()), "{address}");
        }
    }

    #[tokio::test]
    async fn does_not_connect_to_what_is_not_public() {
        let error = connect_tcp_public("localhost", 1).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NetworkUnreachable);
        assert!(connect_tcp_public("[::1]", 1).await.is_err());
    }
}
