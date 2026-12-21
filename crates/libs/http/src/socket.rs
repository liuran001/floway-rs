//! Raw TCP dialing: `platforms/node/src/socket-dial.ts` `connect`.

use std::io;
use std::net::SocketAddr;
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
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port)).await?.collect();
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
