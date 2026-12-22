//! Port of `gateway/control-plane/src/proxies/egress-probe.ts`: services that
//! answer with the address a request came from.

use floway_proxy::ProxyRequestTarget;

/// `6.ident.me` is reached over IPv6 only; the others use IPv4 where there is
/// a route.
pub fn anchor(name: &str) -> Option<ProxyRequestTarget> {
    let host = match name {
        "ipify" => "api.ipify.org",
        "aws" => "checkip.amazonaws.com",
        "ident.me-v6" => "6.ident.me",
        _ => return None,
    };
    Some(ProxyRequestTarget {
        host: host.to_owned(),
        port: 443,
        tls: true,
        ..ProxyRequestTarget::default()
    })
}

/// Four decimal octets without leading zeros.
pub fn is_ip_v4(text: &str) -> bool {
    let is_octet = |octet: &str| {
        (1..=3).contains(&octet.len())
            && octet.bytes().all(|byte| byte.is_ascii_digit())
            && (octet.len() == 1 || !octet.starts_with('0'))
            && octet.parse::<u16>().is_ok_and(|value| value <= 255)
    };
    text.split('.').count() == 4 && text.split('.').all(is_octet)
}

/// RFC 4291, section 2.2: eight groups, or fewer with one `::`. The last two
/// may be an IPv4 address.
pub fn is_ip_v6(text: &str) -> bool {
    let Some(last) = text.rfind(':') else {
        return false;
    };
    let tail = &text[last + 1..];
    let text = match tail.contains('.') {
        true if is_ip_v4(tail) => format!("{}0:0", &text[..=last]),
        true => return false,
        false => text.to_owned(),
    };
    let is_group = |group: &str| (1..=4).contains(&group.len()) && group.bytes().all(|byte| byte.is_ascii_hexdigit());
    let groups = |part: &str| match part {
        "" => Some(0),
        part => part.split(':').all(is_group).then(|| part.split(':').count()),
    };
    match text.split_once("::") {
        Some((left, right)) => matches!((groups(left), groups(right)), (Some(left), Some(right)) if left + right < 8),
        None => groups(&text) == Some(8),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses() {
        for address in ["1.2.3.4", "0.0.0.0", "255.255.255.255"] {
            assert!(is_ip_v4(address), "{address}");
        }
        for other in [
            "",
            "1.2.3",
            "1.2.3.4.5",
            "256.1.1.1",
            "01.2.3.4",
            "1.2.3.",
            "a.b.c.d",
            "1000.1.1.1",
        ] {
            assert!(!is_ip_v4(other), "{other}");
        }
        for address in [
            "::",
            "::1",
            "1::",
            "2001:db8::1",
            "1:2:3:4:5:6:7:8",
            "::ffff:1.2.3.4",
            "1:2:3:4:5:6:1.2.3.4",
        ] {
            assert!(is_ip_v6(address), "{address}");
        }
        for other in [
            "",
            ":",
            ":::",
            "1::2::3",
            "1:2:3:4:5:6:7",
            "1:2:3:4::5:6:7:8",
            "12345::",
            "g::",
            "::1.2.3",
            "1.2.3.4",
            "1:",
            ":1:2:3:4:5:6:7:8",
        ] {
            assert!(!is_ip_v6(other), "{other}");
        }
    }
}
