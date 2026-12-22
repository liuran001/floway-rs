//! The caller's address. Port of `gateway/runtime/src/client-ip.ts`, on the
//! Node runtime.

use std::net::SocketAddr;

use floway_json::string::{trim, truncated};
use http::HeaderMap;

use crate::headers::header_text;

const MAX_CLIENT_IP_LENGTH: usize = 128;

fn normalize(raw: &str) -> Option<String> {
    const MAPPED: &str = "::ffff:";
    let mut value = trim(raw);
    if value.is_empty() {
        return None;
    }
    // `::ffff:192.0.2.1` is the IPv4 address 192.0.2.1.
    if value
        .get(..MAPPED.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(MAPPED))
    {
        value = &value[MAPPED.len()..];
    }
    Some(truncated(value, MAX_CLIENT_IP_LENGTH).unwrap_or_else(|| value.to_owned()))
}

/// What the reverse proxies in front say (`cf-connecting-ip`, the first of
/// `x-forwarded-for`, `x-real-ip`), else the address of the connection.
pub fn client_ip(headers: &HeaderMap, remote: Option<SocketAddr>) -> Option<String> {
    let header = |name| header_text(headers, name);
    header("cf-connecting-ip")
        .and_then(|value| normalize(&value))
        .or_else(|| header("x-forwarded-for").and_then(|value| normalize(value.split(',').next().unwrap_or_default())))
        .or_else(|| header("x-real-ip").and_then(|value| normalize(&value)))
        .or_else(|| normalize(&remote?.ip().to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(headers: &[(&'static str, &str)], remote: Option<&str>) -> Option<String> {
        let headers = headers
            .iter()
            .map(|(name, value)| (http::HeaderName::from_static(name), value.parse().unwrap()))
            .collect();
        client_ip(&headers, remote.map(|remote| remote.parse().unwrap()))
    }

    #[test]
    fn proxies_come_before_the_connection() {
        let all = [
            ("x-real-ip", "3.3.3.3"),
            ("x-forwarded-for", " 2.2.2.2 , 9.9.9.9"),
            ("cf-connecting-ip", "1.1.1.1"),
        ];
        assert_eq!(resolve(&all, Some("4.4.4.4:5")).as_deref(), Some("1.1.1.1"));
        assert_eq!(resolve(&all[..2], Some("4.4.4.4:5")).as_deref(), Some("2.2.2.2"));
        assert_eq!(resolve(&all[..1], Some("4.4.4.4:5")).as_deref(), Some("3.3.3.3"));
        assert_eq!(resolve(&[], Some("[::ffff:4.4.4.4]:5")).as_deref(), Some("4.4.4.4"));
        assert_eq!(resolve(&[], Some("[2001:db8::1]:5")).as_deref(), Some("2001:db8::1"));
        assert_eq!(resolve(&[], None), None);
    }

    #[test]
    fn empty_values_do_not_count() {
        let empty = [
            ("cf-connecting-ip", " "),
            ("x-forwarded-for", ", 9.9.9.9"),
            ("x-real-ip", "::FFFF:3.3.3.3"),
        ];
        assert_eq!(resolve(&empty, None).as_deref(), Some("3.3.3.3"));
    }

    #[test]
    fn long_values_are_cut() {
        let long = "f".repeat(200);
        assert_eq!(resolve(&[("x-real-ip", &long)], None).unwrap(), "f".repeat(128));
    }
}
